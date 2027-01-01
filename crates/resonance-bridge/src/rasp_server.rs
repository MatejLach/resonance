//! RASP (Resonance Audio Synchronization Protocol) UDP clock responder and TCP binary
//! audio/control server mounted inside `resonance-bridge`.

use crate::BridgeOutputBackend;
use resonance_core::{PlaybackStatus, ResonanceError, Result};
use resonance_protocol::rasp::{
    RASP_CLOCK_PACKET_LEN, RASP_PROTOCOL_VERSION, RaspAuthAck, RaspClockKind, RaspClockPacket,
    RaspFrame, TELEMETRY_FLAG_GAPLESS_ADVANCED, TELEMETRY_FLAG_TRACK_FINISHED, configure_rasp_tcp,
    configure_rasp_udp, raw_monotonic_ns, read_rasp_frame, verify_rasp_auth_digest,
    write_rasp_frame,
};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{RwLock, broadcast, mpsc};
use tracing::{debug, info, warn};

/// Spawn the binary UDP RASP clock responder (`RCLK`), returning the actual bound UDP port.
pub async fn spawn_rasp_udp_clock_server(
    bind_ip: IpAddr,
    requested_port: u16,
    auth_token: Option<String>,
    mut shutdown_rx: broadcast::Receiver<()>,
) -> Result<u16> {
    let bind_addr = SocketAddr::new(bind_ip, requested_port);
    let sock = match UdpSocket::bind(bind_addr).await {
        Ok(s) => s,
        Err(_) if requested_port != 0 => {
            // If the exact HTTP port number is already bound on UDP by another service, fall back
            // to an ephemeral UDP port and advertise it in `/api/v1/info`.
            UdpSocket::bind(SocketAddr::new(bind_ip, 0))
                .await
                .map_err(|e| {
                    ResonanceError::Network(format!("failed to bind RASP UDP clock socket: {e}"))
                })?
        }
        Err(e) => {
            return Err(ResonanceError::Network(format!(
                "failed to bind RASP UDP clock socket on {bind_addr}: {e}"
            )));
        }
    };
    configure_rasp_udp(&sock);
    let bound_port = sock.local_addr()?.port();

    tokio::spawn(async move {
        let mut buf = [0u8; 128];
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                res = sock.recv_from(&mut buf) => {
                    let Ok((n, peer)) = res else {
                        continue;
                    };
                    let t2_rx_ns = raw_monotonic_ns();
                    if n < RASP_CLOCK_PACKET_LEN {
                        continue;
                    }
                    let Ok(req) = RaspClockPacket::decode(&buf[..n], auth_token.as_deref()) else {
                        continue;
                    };
                    if req.kind != RaspClockKind::Request {
                        continue;
                    }
                    let t3_tx_ns = raw_monotonic_ns();
                    let resp = RaspClockPacket {
                        kind: RaspClockKind::Response,
                        seq: req.seq,
                        flags: req.flags,
                        t1_client_tx_ns: req.t1_client_tx_ns,
                        t2_endpoint_rx_ns: t2_rx_ns,
                        t3_endpoint_tx_ns: t3_tx_ns,
                    };
                    let wire = resp.encode(auth_token.as_deref());
                    let _ = sock.send_to(&wire, peer).await;
                }
            }
        }
    });

    Ok(bound_port)
}

/// Spawn the binary TCP RASP audio & control server, returning the actual bound TCP port.
pub async fn spawn_rasp_tcp_audio_server(
    bind_ip: IpAddr,
    requested_port: u16,
    auth_token: Option<String>,
    outputs: Arc<RwLock<HashMap<String, Arc<dyn BridgeOutputBackend>>>>,
    mut shutdown_rx: broadcast::Receiver<()>,
    shutdown_tx: broadcast::Sender<()>,
) -> Result<u16> {
    let bind_addr = SocketAddr::new(bind_ip, requested_port);
    let listener = match TcpListener::bind(bind_addr).await {
        Ok(l) => l,
        Err(_) if requested_port != 0 => TcpListener::bind(SocketAddr::new(bind_ip, 0))
            .await
            .map_err(|e| {
                ResonanceError::Network(format!("failed to bind RASP TCP audio socket: {e}"))
            })?,
        Err(e) => {
            return Err(ResonanceError::Network(format!(
                "failed to bind RASP TCP audio socket on {bind_addr}: {e}"
            )));
        }
    };
    let bound_port = listener.local_addr()?.port();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                res = listener.accept() => {
                    let Ok((stream, peer)) = res else {
                        continue;
                    };
                    configure_rasp_tcp(&stream);
                    let outputs_clone = Arc::clone(&outputs);
                    let auth_clone = auth_token.clone();
                    let conn_shutdown = shutdown_tx.subscribe();
                    tokio::spawn(async move {
                        if let Err(e) = handle_rasp_connection(
                            stream,
                            peer,
                            auth_clone,
                            outputs_clone,
                            conn_shutdown,
                        )
                        .await
                        {
                            debug!(peer = %peer, error = %e, "RASP TCP session ended");
                        }
                    });
                }
            }
        }
    });

    Ok(bound_port)
}

async fn handle_rasp_connection(
    stream: TcpStream,
    peer: SocketAddr,
    auth_token: Option<String>,
    outputs: Arc<RwLock<HashMap<String, Arc<dyn BridgeOutputBackend>>>>,
    mut shutdown_rx: broadcast::Receiver<()>,
) -> Result<()> {
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut writer = BufWriter::new(write_half);

    let hello = match tokio::time::timeout(Duration::from_secs(4), read_rasp_frame(&mut reader))
        .await
    {
        Ok(Ok(Some(RaspFrame::AuthHello(h)))) => h,
        Ok(Ok(_)) => {
            let _ = write_rasp_frame(
                &mut writer,
                &RaspFrame::AuthAck(RaspAuthAck {
                    ok: false,
                    error: Some("expected AuthHello frame".into()),
                    endpoint_raw_ns: raw_monotonic_ns(),
                }),
            )
            .await;
            return Ok(());
        }
        _ => return Ok(()),
    };

    if hello.protocol_version != RASP_PROTOCOL_VERSION {
        let _ = write_rasp_frame(
            &mut writer,
            &RaspFrame::AuthAck(RaspAuthAck {
                ok: false,
                error: Some(format!(
                    "unsupported RASP protocol version {}",
                    hello.protocol_version
                )),
                endpoint_raw_ns: raw_monotonic_ns(),
            }),
        )
        .await;
        return Ok(());
    }

    if !verify_rasp_auth_digest(auth_token.as_deref(), &hello.auth_digest) {
        let _ = write_rasp_frame(
            &mut writer,
            &RaspFrame::AuthAck(RaspAuthAck {
                ok: false,
                error: Some("invalid RASP bearer authentication digest".into()),
                endpoint_raw_ns: raw_monotonic_ns(),
            }),
        )
        .await;
        return Ok(());
    }

    let backend = outputs.read().await.get(&hello.device_id).cloned();
    let Some(backend) = backend else {
        let _ = write_rasp_frame(
            &mut writer,
            &RaspFrame::AuthAck(RaspAuthAck {
                ok: false,
                error: Some(format!("unknown bridge device '{}'", hello.device_id)),
                endpoint_raw_ns: raw_monotonic_ns(),
            }),
        )
        .await;
        return Ok(());
    };

    let rasp = backend.rasp_endpoint();
    backend.prepare_for_rasp_acquire();

    write_rasp_frame(
        &mut writer,
        &RaspFrame::AuthAck(RaspAuthAck {
            ok: true,
            error: None,
            endpoint_raw_ns: raw_monotonic_ns(),
        }),
    )
    .await?;

    info!(
        peer = %peer,
        device = %hello.device_id,
        session = hello.session_id,
        "RASP audio session established"
    );

    let (out_tx, mut out_rx) = mpsc::channel::<RaspFrame>(64);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if write_rasp_frame(&mut writer, &frame).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    // Forward live endpoint telemetry (played sample, hardware delay, VU/spectrum meters)
    // back to resonance-server at ~12 Hz and immediately on state/EOF/gapless transitions.
    let tel_tx = out_tx.clone();
    let mut tel_rx = rasp.subscribe_telemetry();
    let tel_task = tokio::spawn(async move {
        let mut last_status = PlaybackStatus::Stopped;
        let mut interval = tokio::time::interval(Duration::from_millis(80));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let tel = tel_rx.borrow().clone();
                    if tel.status != PlaybackStatus::Stopped || last_status != PlaybackStatus::Stopped {
                        last_status = tel.status;
                        if tel_tx.try_send(RaspFrame::Telemetry(tel)).is_err() {
                            // Drop stale telemetry frame under backpressure; never stall audio.
                        }
                    }
                }
                changed = tel_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let tel = tel_rx.borrow().clone();
                    let urgent = tel.status != last_status
                        || (tel.flags & (TELEMETRY_FLAG_TRACK_FINISHED | TELEMETRY_FLAG_GAPLESS_ADVANCED)) != 0;
                    if urgent {
                        last_status = tel.status;
                        let _ = tel_tx.send(RaspFrame::Telemetry(tel)).await;
                    }
                }
            }
        }
    });

    let mut active_stream_id: u32 = 0;
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => break,
            frame_res = read_rasp_frame(&mut reader) => {
                match frame_res {
                    Ok(Some(RaspFrame::StreamSetup(setup))) => {
                        let sid = setup.stream_id;
                        backend.prepare_for_rasp_acquire();
                        match rasp.setup_stream(setup).await {
                            Ok(ready) => {
                                if ready.ok {
                                    active_stream_id = sid;
                                }
                                let _ = out_tx.send(RaspFrame::StreamReady(ready)).await;
                            }
                            Err(e) => {
                                warn!(device = %hello.device_id, error = %e, "RASP StreamSetup failed");
                                let _ = out_tx.send(RaspFrame::StreamReady(
                                    resonance_protocol::rasp::RaspStreamReady {
                                        stream_id: sid,
                                        ok: false,
                                        bit_perfect_blocked: matches!(e, ResonanceError::BitPerfectBlocked(_)),
                                        error: Some(e.to_string()),
                                        negotiated_format: None,
                                        exclusive: false,
                                        unity_volume: false,
                                        hw_delay_ns: 0,
                                        endpoint_raw_ns: raw_monotonic_ns(),
                                        signal_path: None,
                                    }
                                )).await;
                            }
                        }
                    }
                    Ok(Some(RaspFrame::AudioChunk(chunk))) => {
                        let _ = rasp.push_chunk(chunk);
                    }
                    Ok(Some(RaspFrame::StartAt(start))) => {
                        let _ = rasp.start_at(start);
                    }
                    Ok(Some(RaspFrame::ClockAnchor(anchor))) => {
                        rasp.update_anchor(anchor);
                    }
                    Ok(Some(RaspFrame::Control(cmd))) => {
                        let _ = rasp.send_control(cmd);
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        debug!(peer = %peer, error = %e, "RASP connection closed");
                        break;
                    }
                }
            }
        }
    }

    // Always release hardware immediately when the RASP control connection drops.
    if active_stream_id != 0 {
        rasp.stop_and_release(active_stream_id);
    }
    tel_task.abort();
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}
