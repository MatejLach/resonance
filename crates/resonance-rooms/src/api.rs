//! Local HTTP control API for `resonance-rooms` (default `127.0.0.1:8767`).
//!
//! Consumed by `resonance-rooms` CLI commands and optionally by the Resonance Desktop GUI
//! without introducing any P2P dependencies into `resonance-server` or `resonance-gui`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::crdt::PortableTrackDescriptor;
use crate::engine::{DaemonStatus, RoomDetail, RoomSummary, RoomsEngine};

pub struct RoomsApiError(pub String);

impl From<String> for RoomsApiError {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl IntoResponse for RoomsApiError {
    fn into_response(self) -> Response {
        let (status, code) = if self.0.contains("not found") {
            (StatusCode::NOT_FOUND, "not_found")
        } else {
            (StatusCode::BAD_REQUEST, "invalid_argument")
        };
        (
            status,
            Json(resonance_core::ErrorResponse::new(code, self.0)),
        )
            .into_response()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRoomPayload {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinRoomPayload {
    pub invite_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateRoomPayload {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddRoomTrackPayload {
    #[serde(default)]
    pub track_id: Option<String>,
    #[serde(default)]
    pub track: Option<PortableTrackDescriptor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveRoomEntryPayload {
    pub position: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRoomResponse {
    pub synced_peers: usize,
    pub room: RoomDetail,
}

pub fn build_rooms_router(engine: RoomsEngine) -> Router {
    Router::new()
        .route("/api/v1/status", get(get_status))
        .route("/api/v1/rooms", get(list_rooms).post(create_room))
        .route("/api/v1/rooms/join", post(join_room))
        .route(
            "/api/v1/rooms/{id}",
            get(get_room).put(update_room).delete(leave_room),
        )
        .route("/api/v1/rooms/{id}/sync", post(sync_room))
        .route("/api/v1/rooms/{id}/tracks", post(add_room_track))
        .route(
            "/api/v1/rooms/{id}/tracks/{entry_id}",
            delete(remove_room_entry),
        )
        .route(
            "/api/v1/rooms/{id}/tracks/{entry_id}/move",
            post(move_room_entry),
        )
        .layer(axum::middleware::from_fn_with_state(
            engine.clone(),
            require_bearer_auth,
        ))
        .layer(axum::middleware::from_fn(reject_cross_origin_requests))
        .with_state(engine)
}

async fn require_bearer_auth(
    State(engine): State<RoomsEngine>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(expected) = engine.api_auth_token() {
        let provided = extract_bearer_token(&req);
        let authorized = provided
            .as_deref()
            .is_some_and(|p| verify_bearer_token(p, expected));
        if !authorized {
            return (
                StatusCode::UNAUTHORIZED,
                [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
                Json(resonance_core::ErrorResponse::new(
                    "unauthorized",
                    "missing or invalid bearer token",
                )),
            )
                .into_response();
        }
    }
    next.run(req).await
}

fn extract_bearer_token(req: &axum::extract::Request) -> Option<String> {
    let auth = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())?;
    let token = auth.strip_prefix("Bearer ").map(str::trim)?;
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn verify_bearer_token(provided: &str, expected: &str) -> bool {
    blake3::hash(provided.as_bytes()) == blake3::hash(expected.as_bytes())
}

async fn reject_cross_origin_requests(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(raw_origin) = req.headers().get(axum::http::header::ORIGIN) {
        let host_hdr = req
            .headers()
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok());
        let allowed = raw_origin.to_str().ok().is_some_and(|origin| {
            is_same_host_origin(origin, host_hdr)
                || (is_loopback_origin(origin) && host_hdr.is_none_or(is_loopback_host))
        });
        if !allowed {
            return (
                StatusCode::FORBIDDEN,
                Json(resonance_core::ErrorResponse::new(
                    "forbidden_origin",
                    "cross-origin requests are not permitted",
                )),
            )
                .into_response();
        }
    }
    next.run(req).await
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.split(':').next().unwrap_or(trimmed)
    };
    matches!(
        host_only.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn is_loopback_origin(origin: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(origin.trim()) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(is_loopback_host)
}

fn is_same_host_origin(origin: &str, host_header: Option<&str>) -> bool {
    let Some(host_hdr) = host_header.map(str::trim).filter(|h| !h.is_empty()) else {
        return false;
    };
    let Ok(url) = reqwest::Url::parse(origin.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(origin_host) = url.host_str() else {
        return false;
    };
    let origin_port = url.port_or_known_default();
    let default_port = if url.scheme() == "https" { 443 } else { 80 };
    let (hdr_host, hdr_port) = if let Some(rest) = host_hdr.strip_prefix('[') {
        let Some((h, tail)) = rest.split_once(']') else {
            return false;
        };
        let p = if tail.is_empty() {
            Some(default_port)
        } else {
            tail.strip_prefix(':').and_then(|s| s.parse::<u16>().ok())
        };
        (format!("[{h}]"), p)
    } else if let Some((h, p_str)) = host_hdr.rsplit_once(':') {
        let Ok(p) = p_str.parse::<u16>() else {
            return false;
        };
        (h.to_string(), Some(p))
    } else {
        (host_hdr.to_string(), Some(default_port))
    };
    origin_host.eq_ignore_ascii_case(&hdr_host) && origin_port == hdr_port
}

async fn get_status(State(engine): State<RoomsEngine>) -> Json<DaemonStatus> {
    Json(engine.status().await)
}

async fn list_rooms(
    State(engine): State<RoomsEngine>,
) -> Result<Json<Vec<RoomSummary>>, RoomsApiError> {
    Ok(Json(engine.list_rooms().await?))
}

async fn create_room(
    State(engine): State<RoomsEngine>,
    Json(payload): Json<CreateRoomPayload>,
) -> Result<(StatusCode, Json<RoomDetail>), RoomsApiError> {
    let detail = engine
        .create_room(&payload.name, payload.description.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(detail)))
}

async fn join_room(
    State(engine): State<RoomsEngine>,
    Json(payload): Json<JoinRoomPayload>,
) -> Result<(StatusCode, Json<RoomDetail>), RoomsApiError> {
    let detail = engine.join_room(&payload.invite_uri).await?;
    Ok((StatusCode::CREATED, Json(detail)))
}

async fn get_room(
    State(engine): State<RoomsEngine>,
    Path(id): Path<String>,
) -> Result<Json<RoomDetail>, RoomsApiError> {
    Ok(Json(engine.get_room_detail(&id).await?))
}

async fn update_room(
    State(engine): State<RoomsEngine>,
    Path(id): Path<String>,
    Json(payload): Json<UpdateRoomPayload>,
) -> Result<Json<RoomDetail>, RoomsApiError> {
    let detail = engine
        .update_room_metadata(&id, payload.name, payload.description)
        .await?;
    Ok(Json(detail))
}

async fn leave_room(
    State(engine): State<RoomsEngine>,
    Path(id): Path<String>,
) -> Result<StatusCode, RoomsApiError> {
    engine.leave_room(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn sync_room(
    State(engine): State<RoomsEngine>,
    Path(id): Path<String>,
) -> Result<Json<SyncRoomResponse>, RoomsApiError> {
    let synced_peers = engine.sync_room_with_all_peers(&id).await?;
    let _ = engine.refresh_library_index().await;
    let _ = engine.reconcile_local_playlist(&id).await;
    let room = engine.get_room_detail(&id).await?;
    Ok(Json(SyncRoomResponse { synced_peers, room }))
}

async fn add_room_track(
    State(engine): State<RoomsEngine>,
    Path(id): Path<String>,
    Json(payload): Json<AddRoomTrackPayload>,
) -> Result<Json<RoomDetail>, RoomsApiError> {
    let detail = if let Some(tid) = payload.track_id.filter(|s| !s.trim().is_empty()) {
        engine.add_local_track_to_room(&id, tid.trim()).await?
    } else if let Some(desc) = payload.track {
        engine.add_descriptor_to_room(&id, desc).await?
    } else {
        return Err(RoomsApiError(
            "provide either 'track_id' or 'track' descriptor".into(),
        ));
    };
    Ok(Json(detail))
}

async fn remove_room_entry(
    State(engine): State<RoomsEngine>,
    Path((id, entry_id)): Path<(String, String)>,
) -> Result<Json<RoomDetail>, RoomsApiError> {
    Ok(Json(engine.remove_entry_from_room(&id, &entry_id).await?))
}

async fn move_room_entry(
    State(engine): State<RoomsEngine>,
    Path((id, entry_id)): Path<(String, String)>,
    Json(payload): Json<MoveRoomEntryPayload>,
) -> Result<Json<RoomDetail>, RoomsApiError> {
    Ok(Json(
        engine
            .move_entry_in_room(&id, &entry_id, payload.position)
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_loopback_origin_filtering() {
        assert!(is_loopback_origin("http://127.0.0.1:8765"));
        assert!(is_loopback_origin("http://localhost:3000"));
        assert!(is_loopback_origin("http://[::1]:8767"));
        assert!(!is_loopback_origin("https://evil.example"));
        assert!(!is_loopback_origin("http://192.168.1.50:8765"));
        assert!(!is_loopback_origin("null"));
    }

    #[test]
    fn test_bearer_token_extraction_and_verification() {
        let req_valid = axum::extract::Request::builder()
            .header(axum::http::header::AUTHORIZATION, "Bearer secret-123")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            extract_bearer_token(&req_valid).as_deref(),
            Some("secret-123")
        );

        let req_empty = axum::extract::Request::builder()
            .header(axum::http::header::AUTHORIZATION, "Bearer   ")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(extract_bearer_token(&req_empty), None);

        let req_wrong_scheme = axum::extract::Request::builder()
            .header(axum::http::header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(extract_bearer_token(&req_wrong_scheme), None);

        assert!(verify_bearer_token("secret-123", "secret-123"));
        assert!(!verify_bearer_token("secret-124", "secret-123"));
    }

    #[test]
    fn test_same_host_origin_and_lan_host_cors_policy() {
        assert!(is_same_host_origin("http://192.168.1.20:8767", Some("192.168.1.20:8767")));
        assert!(is_same_host_origin("http://[::1]", Some("[::1]")));
        assert!(!is_same_host_origin("http://[::1]:8767", Some("[::1]")));
        assert!(!is_same_host_origin("http://localhost:3000", Some("192.168.1.20:8767")));

        // Loopback Origin against a non-loopback LAN Host must be rejected
        let origin = "http://localhost:3000";
        let lan_host = Some("192.168.1.20:8767");
        let allowed = is_same_host_origin(origin, lan_host)
            || (is_loopback_origin(origin) && lan_host.is_none_or(is_loopback_host));
        assert!(!allowed);

        // Loopback Origin against a loopback Host is allowed
        let local_host = Some("127.0.0.1:8767");
        let allowed_local = is_same_host_origin(origin, local_host)
            || (is_loopback_origin(origin) && local_host.is_none_or(is_loopback_host));
        assert!(allowed_local);
    }
}


