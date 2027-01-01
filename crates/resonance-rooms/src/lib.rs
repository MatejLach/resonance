//! Standalone P2P collaborative playlist rooms companion daemon for Resonance.
//!
//! Uses `iroh` QUIC peer-to-peer transport (direct NAT hole punching with automatic
//! encrypted relay fallback and optional self-hosted `iroh-relay` support) to sync
//! metadata-only collaborative playlist CRDTs between any number of Resonance servers
//! worldwide, keeping `resonance-server` core lean and free of P2P dependencies.

pub mod api;
pub mod crdt;
pub mod crypto;
pub mod engine;
pub mod matcher;
pub mod store;

pub use api::{
    AddRoomTrackPayload, CreateRoomPayload, JoinRoomPayload, MoveRoomEntryPayload,
    SyncRoomResponse, UpdateRoomPayload, build_rooms_router,
};
pub use crdt::{
    KnownRoomPeer, MAX_ORDER_KEY_LEN, OpClock, PortableTrackDescriptor, RoomOp, RoomOpKind,
    RoomState, RoomTrackEntry, is_valid_order_key, order_key_between,
};
pub use crypto::{INVITE_PREFIX, ROOMS_ALPN, RoomInvite, RoomSecret};
pub use engine::{
    DaemonStatus, PeerRuntimeStatus, RoomDetail, RoomEntryView, RoomSummary, RoomsConfig,
    RoomsEngine,
};
pub use matcher::{LibraryIndex, MatchConfidence, TrackMatch};
pub use store::{RoomStore, SignedRoomOp, StoredPeer, StoredRoom};

use std::net::SocketAddr;
use tokio::sync::oneshot;

/// Handle to a running `resonance-rooms` daemon (P2P engine + local HTTP control server).
pub struct RunningRoomsDaemon {
    pub bound_addr: SocketAddr,
    pub api_url: String,
    pub engine: RoomsEngine,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl RunningRoomsDaemon {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.engine.shutdown().await;
    }
}

impl Drop for RunningRoomsDaemon {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.engine.shutdown_nonblocking();
    }
}

/// Boot both the `iroh` P2P engine and the local Axum HTTP control server.
pub async fn start_rooms_daemon(
    bind_address: &str,
    port: u16,
    config: RoomsConfig,
) -> Result<RunningRoomsDaemon, String> {
    let has_api_token = config
        .api_auth_token
        .as_deref()
        .map(str::trim)
        .is_some_and(|t| !t.is_empty());
    let engine = RoomsEngine::start(config).await?;
    let router = build_rooms_router(engine.clone());

    let bind_str = format!("{bind_address}:{port}");
    let listener = tokio::net::TcpListener::bind(&bind_str)
        .await
        .map_err(|e| format!("failed binding resonance-rooms HTTP API on {bind_str}: {e}"))?;
    let bound_addr = listener
        .local_addr()
        .map_err(|e| format!("failed reading local addr: {e}"))?;
    if !bound_addr.ip().is_loopback() && !has_api_token {
        tracing::warn!(
            bind = %bound_addr,
            "resonance-rooms HTTP control API is bound to a non-loopback address without an api_auth_token"
        );
    }
    let api_url = format!("http://127.0.0.1:{}", bound_addr.port());
    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
        let _ = server.await;
    });

    Ok(RunningRoomsDaemon {
        bound_addr,
        api_url,
        engine,
        shutdown_tx: Some(shutdown_tx),
    })
}
