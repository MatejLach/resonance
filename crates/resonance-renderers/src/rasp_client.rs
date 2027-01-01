//! Server-side RASP (Resonance Audio Synchronization Protocol) UDP clock sync client
//! and persistent binary TCP audio/control client for `resonance-bridge` endpoints.

use resonance_core::{AudioMeterSnapshot, PlaybackStatus, ResonanceError, Result, SignalPath};
use resonance_protocol::rasp::{
    RASP_CLOCK_PACKET_LEN, RASP_PROTOCOL_VERSION, RaspAuthHello, RaspAudioChunk, RaspClockAnchor,
    RaspClockDiscipline, RaspClockKind, RaspClockPacket, RaspControlCmd, RaspEndpointTelemetry,
    RaspFrame, RaspStartAt, RaspStreamReady, RaspStreamSetup, configure_rasp_tcp,
    configure_rasp_udp, rasp_auth_digest, raw_monotonic_ns, read_rasp_frame, write_rasp_frame,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{BufReader, BufWriter};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tracing::{debug, warn};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// Binary UDP clock discipline client speaking `RCLK` against a `resonance-bridge` UDP port.
#[derive(Clone)]
pub struct RaspUdpClockClient {
    target_addr: SocketAddr,
    auth_token: Option<String>,
    discipline: Arc<StdMutex<RaspClockDiscipline>>,
    seq: Arc<AtomicU32>,
}

impl RaspUdpClockClient {
    pub fn new(target_addr: SocketAddr, auth_token: Option<String>) -> Self {
        Self {
            target_addr,
            auth_token,
            discipline: Arc::new(StdMutex::new(RaspClockDiscipline::new())),
            seq: Arc::new(AtomicU32::new(1)),
        }
    }

    pub fn target_addr(&self) -> SocketAddr {
        self.target_addr
    }

    /// Execute a burst of 4-timestamp binary UDP clock exchanges to lock offset & crystal skew.
    pub async fn sync_burst(&self, probes: usize) -> Result<()> {
        let bind_addr: SocketAddr = match self.target_addr {
            SocketAddr::V4(_) => "0.0.0.0:0".parse().unwrap(),
            SocketAddr::V6(_) => "[::]:0".parse().unwrap(),
        };
        let sock = UdpSocket::bind(bind_addr).await.map_err(|e| {
            ResonanceError::Network(format!("RASP UDP clock socket bind failed: {e}"))
        })?;
        configure_rasp_udp(&sock);
        sock.connect(self.target_addr).await.map_err(|e| {
            ResonanceError::Network(format!(
                "RASP UDP clock connect {} failed: {e}",
                self.target_addr
            ))
        })?;

        let count = probes.clamp(1, 24);
        let mut received = 0usize;
        let mut recv_buf = [0u8; 128];

        for i in 0..count {
            let seq = self.seq.fetch_add(1, Ordering::Relaxed);
            let t1 = raw_monotonic_ns();
            let req = RaspClockPacket::request(seq, t1).encode(self.auth_token.as_deref());
            if sock.send(&req).await.is_err() {
                continue;
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
            loop {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                match tokio::time::timeout(rem, sock.recv(&mut recv_buf)).await {
                    Ok(Ok(n)) if n >= RASP_CLOCK_PACKET_LEN => {
                        let t4 = raw_monotonic_ns();
                        if let Ok(resp) =
                            RaspClockPacket::decode(&recv_buf[..n], self.auth_token.as_deref())
                            && resp.kind == RaspClockKind::Response
                            && resp.seq == seq
                        {
                            if let Ok(mut d) = self.discipline.lock() {
                                d.observe_exchange(
                                    t1,
                                    resp.t2_endpoint_rx_ns,
                                    resp.t3_endpoint_tx_ns,
                                    t4,
                                );
                            }
                            received += 1;
                            break;
                        }
                    }
                    _ => break,
                }
            }
            if i + 1 < count {
                tokio::time::sleep(Duration::from_millis(4)).await;
            }
        }

        if received == 0 {
            return Err(ResonanceError::Network(format!(
                "RASP UDP clock responder at {} did not reply",
                self.target_addr
            )));
        }
        Ok(())
    }

    pub fn is_locked(&self) -> bool {
        self.discipline
            .lock()
            .map(|d| d.is_locked())
            .unwrap_or(false)
    }

    pub fn is_initialized(&self) -> bool {
        self.discipline
            .lock()
            .map(|d| d.is_initialized())
            .unwrap_or(false)
    }

    pub fn needs_refresh(&self, interval: Duration) -> bool {
        self.discipline
            .lock()
            .map(|d| d.needs_refresh(interval, raw_monotonic_ns()))
            .unwrap_or(true)
    }

    pub fn server_ns_to_endpoint_ns(&self, server_ns: u64) -> Option<u64> {
        self.discipline
            .lock()
            .ok()
            .and_then(|d| d.server_ns_to_endpoint_ns(server_ns))
    }

    pub fn endpoint_ns_to_server_ns(&self, endpoint_ns: u64) -> Option<u64> {
        self.discipline
            .lock()
            .ok()
            .and_then(|d| d.endpoint_ns_to_server_ns(endpoint_ns))
    }

    pub fn skew_ppm(&self) -> f64 {
        self.discipline
            .lock()
            .map(|d| d.skew_ppm())
            .unwrap_or(0.0)
    }

    pub fn min_rtt_us(&self) -> Option<u64> {
        self.discipline.lock().ok().and_then(|d| d.min_rtt_us())
    }
}

/// Server-side connection info needed to open a RASP session against a `resonance-bridge` DAC.
#[derive(Debug, Clone)]
pub struct RaspEndpointInfo {
    pub host: String,
    pub clock_port: u16,
    pub audio_port: u16,
    pub remote_device_id: String,
    pub auth_token: Option<String>,
}

enum OutboundCmd {
    Setup {
        setup: RaspStreamSetup,
        reply: oneshot::Sender<Result<RaspStreamReady>>,
    },
    Frame(RaspFrame),
    Close,
}

/// Persistent binary TCP RASP stream connection to a single remote `resonance-bridge` DAC.
pub struct RaspRemoteConnection {
    tx: mpsc::Sender<OutboundCmd>,
    telemetry_rx: watch::Receiver<RaspEndpointTelemetry>,
    signal_path: Arc<StdMutex<Option<SignalPath>>>,
    clock: RaspUdpClockClient,
    active_stream_id: AtomicU32,
}

impl RaspRemoteConnection {
    /// Resolve `info`, establish UDP clock discipline + authenticated RASP TCP audio session.
    pub async fn connect(info: &RaspEndpointInfo) -> Result<Self> {
        let clock_addrs: Vec<SocketAddr> =
            tokio::net::lookup_host((info.host.as_str(), info.clock_port))
                .await
                .map_err(|e| {
                    ResonanceError::Network(format!(
                        "resolve RASP clock host {}:{}: {e}",
                        info.host, info.clock_port
                    ))
                })?
                .collect();
        let clock_addr = clock_addrs.into_iter().next().ok_or_else(|| {
            ResonanceError::Network(format!(
                "no addresses for RASP clock host {}:{}",
                info.host, info.clock_port
            ))
        })?;
        let audio_addr = SocketAddr::new(clock_addr.ip(), info.audio_port);

        let clock = RaspUdpClockClient::new(clock_addr, info.auth_token.clone());
        clock.sync_burst(10).await?;

        let tcp = tokio::time::timeout(Duration::from_secs(4), TcpStream::connect(audio_addr))
            .await
            .map_err(|_| {
                ResonanceError::Network(format!("RASP TCP connect timeout to {audio_addr}"))
            })?
            .map_err(|e| {
                ResonanceError::Network(format!("RASP TCP connect to {audio_addr} failed: {e}"))
            })?;
        configure_rasp_tcp(&tcp);

        let (read_half, write_half) = tcp.into_split();
        let mut reader = BufReader::new(read_half);
        let mut writer = BufWriter::new(write_half);

        let auth_digest = info
            .auth_token
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .map(rasp_auth_digest)
            .unwrap_or([0u8; 32]);
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        write_rasp_frame(
            &mut writer,
            &RaspFrame::AuthHello(RaspAuthHello {
                protocol_version: RASP_PROTOCOL_VERSION,
                device_id: info.remote_device_id.clone(),
                session_id,
                auth_digest,
            }),
        )
        .await?;

        let ack = tokio::time::timeout(Duration::from_secs(4), read_rasp_frame(&mut reader))
            .await
            .map_err(|_| ResonanceError::Network("RASP AuthAck timeout".into()))??;
        match ack {
            Some(RaspFrame::AuthAck(a)) if a.ok => {}
            Some(RaspFrame::AuthAck(a)) => {
                return Err(ResonanceError::Protocol {
                    protocol: "RASP".into(),
                    message: a
                        .error
                        .unwrap_or_else(|| "endpoint rejected RASP handshake".into()),
                });
            }
            _ => {
                return Err(ResonanceError::Protocol {
                    protocol: "RASP".into(),
                    message: "unexpected RASP handshake response".into(),
                });
            }
        }

        let initial_tel = RaspEndpointTelemetry {
            stream_id: 0,
            endpoint_raw_ns: raw_monotonic_ns(),
            played_sample_index: 0,
            written_sample_index: 0,
            hw_delay_ns: 0,
            buffered_frames: 0,
            drift_ms: 0.0,
            active_ppm: 0.0,
            status: PlaybackStatus::Stopped,
            flags: 0,
            meters: AudioMeterSnapshot::default(),
        };
        let (tel_tx, tel_rx) = watch::channel(initial_tel);
        let signal_path = Arc::new(StdMutex::new(None));
        let sp_for_reader = Arc::clone(&signal_path);
        let pending_setup: Arc<Mutex<Option<oneshot::Sender<Result<RaspStreamReady>>>>> =
            Arc::new(Mutex::new(None));
        let pending_for_reader = Arc::clone(&pending_setup);
        let (tx, mut rx) = mpsc::channel::<OutboundCmd>(256);

        // Writer task
        let pending_for_writer = Arc::clone(&pending_setup);
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    OutboundCmd::Setup { setup, reply } => {
                        *pending_for_writer.lock().await = Some(reply);
                        if let Err(e) =
                            write_rasp_frame(&mut writer, &RaspFrame::StreamSetup(setup)).await
                        {
                            if let Some(r) = pending_for_writer.lock().await.take() {
                                let _ = r.send(Err(e));
                            }
                            break;
                        }
                    }
                    OutboundCmd::Frame(frame) => {
                        let flush_needed = !matches!(frame, RaspFrame::AudioChunk(_));
                        if let Err(e) = write_rasp_frame(&mut writer, &frame).await {
                            debug!(error = %e, "RASP client writer closed");
                            break;
                        }
                        if flush_needed {
                            let _ = tokio::io::AsyncWriteExt::flush(&mut writer).await;
                        }
                    }
                    OutboundCmd::Close => {
                        let _ = tokio::io::AsyncWriteExt::flush(&mut writer).await;
                        break;
                    }
                }
            }
            if let Some(r) = pending_for_writer.lock().await.take() {
                let _ = r.send(Err(ResonanceError::Network(
                    "RASP connection closed before StreamReady".into(),
                )));
            }
        });

        // Reader task (receives StreamReady + continuous EndpointTelemetry)
        tokio::spawn(async move {
            loop {
                match read_rasp_frame(&mut reader).await {
                    Ok(Some(RaspFrame::StreamReady(ready))) => {
                        if let Some(ref sp) = ready.signal_path
                            && let Ok(mut g) = sp_for_reader.lock()
                        {
                            *g = Some(sp.clone());
                        }
                        if let Some(reply) = pending_for_reader.lock().await.take() {
                            let _ = reply.send(Ok(ready));
                        }
                    }
                    Ok(Some(RaspFrame::Telemetry(tel))) => {
                        if tel.status == PlaybackStatus::Stopped
                            && let Ok(mut g) = sp_for_reader.lock()
                        {
                            *g = None;
                        }
                        let _ = tel_tx.send(tel);
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        warn!(error = %e, "RASP client reader error");
                        break;
                    }
                }
            }
            if let Some(reply) = pending_for_reader.lock().await.take() {
                let _ = reply.send(Err(ResonanceError::Network(
                    "RASP endpoint disconnected before StreamReady".into(),
                )));
            }
        });

        Ok(Self {
            tx,
            telemetry_rx: tel_rx,
            signal_path,
            clock,
            active_stream_id: AtomicU32::new(0),
        })
    }

    pub fn clock(&self) -> &RaspUdpClockClient {
        &self.clock
    }

    pub async fn setup_stream(&self, setup: RaspStreamSetup) -> Result<RaspStreamReady> {
        let sid = setup.stream_id;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(OutboundCmd::Setup {
                setup,
                reply: reply_tx,
            })
            .await
            .map_err(|_| ResonanceError::Network("RASP connection closed".into()))?;
        let ready = tokio::time::timeout(Duration::from_secs(6), reply_rx)
            .await
            .map_err(|_| ResonanceError::Network("RASP StreamReady timed out".into()))?
            .map_err(|_| ResonanceError::Network("RASP setup channel dropped".into()))??;
        if ready.ok {
            self.active_stream_id.store(sid, Ordering::Relaxed);
        }
        Ok(ready)
    }

    pub async fn push_chunk(&self, chunk: RaspAudioChunk) -> Result<()> {
        self.tx
            .send(OutboundCmd::Frame(RaspFrame::AudioChunk(chunk)))
            .await
            .map_err(|_| ResonanceError::Network("RASP connection closed".into()))
    }

    pub async fn start_at(&self, start: RaspStartAt) -> Result<()> {
        self.tx
            .send(OutboundCmd::Frame(RaspFrame::StartAt(start)))
            .await
            .map_err(|_| ResonanceError::Network("RASP connection closed".into()))
    }

    pub async fn update_anchor(&self, anchor: RaspClockAnchor) -> Result<()> {
        self.tx
            .send(OutboundCmd::Frame(RaspFrame::ClockAnchor(anchor)))
            .await
            .map_err(|_| ResonanceError::Network("RASP connection closed".into()))
    }

    pub async fn send_control(&self, cmd: RaspControlCmd) -> Result<()> {
        self.tx
            .send(OutboundCmd::Frame(RaspFrame::Control(cmd)))
            .await
            .map_err(|_| ResonanceError::Network("RASP connection closed".into()))
    }

    pub async fn stop_and_release(&self) {
        let sid = self.active_stream_id.load(Ordering::Relaxed);
        let _ = self
            .send_control(RaspControlCmd::StopAndRelease { stream_id: sid })
            .await;
    }

    pub fn latest_telemetry(&self) -> RaspEndpointTelemetry {
        self.telemetry_rx.borrow().clone()
    }

    pub fn current_signal_path(&self) -> Option<SignalPath> {
        self.signal_path.lock().ok().and_then(|g| g.clone())
    }

    pub fn close(&self) {
        let _ = self.tx.try_send(OutboundCmd::Close);
    }
}

impl Drop for RaspRemoteConnection {
    fn drop(&mut self) {
        let sid = self.active_stream_id.load(Ordering::Relaxed);
        if sid != 0 {
            let _ = self
                .tx
                .try_send(OutboundCmd::Frame(RaspFrame::Control(
                    RaspControlCmd::StopAndRelease { stream_id: sid },
                )));
        }
        let _ = self.tx.try_send(OutboundCmd::Close);
    }
}
