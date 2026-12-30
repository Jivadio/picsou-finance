//! XTB: the member signs in to xStation in the sidecar's remote browser, then a queued import reads
//! the PEA and the trading accounts with their share positions. Read-only.

mod sync;

use axum::Json as AxumJson;
use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

pub use sync::{
    close_logins, evict_expired_pending_logins, forget_member, reconcile_remote_profiles,
    recover_interrupted_syncs, resync_reporting, write_lock_owned,
};

use super::sidecar::keypad::no_store;
use super::sidecar::remote_view;
use super::sidecar::web::{SessionStatusResponse, consume};
use crate::AppState;
use crate::auth::Auth;
use crate::error::{AppError, AppResult};
use crate::http::client_ip::{ClientIp, RequestOrigin};
use crate::http::rate_limit::policies;
use crate::routes::Routes;

pub fn register(routes: &mut Routes) {
    routes
        .post("/api/xtb/webview/start", webview_start)
        .get("/api/xtb/webview/status/{processId}", webview_status)
        .post("/api/xtb/webview/cancel/{processId}", webview_cancel)
        .get("/api/xtb/webview/view/{processId}", webview_view)
        .post("/api/xtb/sync", sync_now)
        .get("/api/xtb/status", status)
        .delete("/api/xtb/session", clear);
}

const AUTH_RATE_LIMITED: &str =
    "Too many XTB authentication attempts. Please wait before retrying.";
const SYNC_RATE_LIMITED: &str =
    "Too many XTB synchronization requests. Please wait before retrying.";

fn validate_process_id(process_id: &str) -> AppResult<()> {
    if process_id.is_empty()
        || process_id.len() > 128
        || !process_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(AppError::BadRequest(
            "The XTB request is not valid".to_owned(),
        ));
    }
    Ok(())
}

/// The body is optional: `{"viewport": {"width", "height"}}`.
async fn webview_start(
    State(state): State<AppState>,
    auth: Auth,
    ip: ClientIp,
    body: Bytes,
) -> AppResult<Response> {
    consume(&state, &policies::XTB_WEBVIEW, &ip, AUTH_RATE_LIMITED)?;
    let request: sync::WebviewStartRequest = if body.iter().all(u8::is_ascii_whitespace) {
        sync::WebviewStartRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| AppError::BadRequest("Failed to read request".to_owned()))?
    };
    Ok(no_store(
        sync::start_webview(&state, auth.member_id, request.viewport).await?,
    ))
}

async fn webview_status(
    State(state): State<AppState>,
    auth: Auth,
    Path(process_id): Path<String>,
) -> AppResult<Response> {
    validate_process_id(&process_id)?;
    Ok(no_store(
        sync::poll_webview_status(&state, &process_id, auth.member_id).await?,
    ))
}

async fn webview_cancel(
    State(state): State<AppState>,
    auth: Auth,
    Path(process_id): Path<String>,
) -> AppResult<Response> {
    validate_process_id(&process_id)?;
    Ok(no_store(
        sync::cancel_webview(&state, &process_id, auth.member_id).await,
    ))
}

/// The remote browser's screen, relayed byte for byte (the viewer never sees the sidecar's key).
async fn webview_view(
    State(state): State<AppState>,
    auth: Auth,
    ip: ClientIp,
    origin: RequestOrigin,
    headers: HeaderMap,
    Path(process_id): Path<String>,
    ws: WebSocketUpgrade,
) -> AppResult<Response> {
    consume(&state, &policies::XTB_WEBVIEW_VIEW, &ip, AUTH_RATE_LIMITED)?;
    validate_process_id(&process_id)?;
    sync::authorize_remote_view(&state, &process_id, auth.member_id)?;
    if !remote_view::same_origin(&origin, &headers) {
        return Err(AppError::Forbidden("Cross-origin request".to_owned()));
    }
    let (url, key) = sync::remote_view_target(&state, &process_id);
    let upstream = remote_view::connect(&url, key.as_deref()).await?;
    Ok(ws
        .protocols([remote_view::SUBPROTOCOL])
        .max_message_size(remote_view::MAX_CLIENT_MESSAGE_BYTES)
        .max_frame_size(remote_view::MAX_CLIENT_MESSAGE_BYTES)
        .on_upgrade(move |socket| remote_view::relay(socket, upstream)))
}

async fn sync_now(State(state): State<AppState>, auth: Auth, ip: ClientIp) -> AppResult<Response> {
    consume(&state, &policies::SYNC, &ip, SYNC_RATE_LIMITED)?;
    let status = sync::queue_sync(&state, auth.member_id).await?;
    Ok((StatusCode::ACCEPTED, AxumJson(status)).into_response())
}

async fn status(
    State(state): State<AppState>,
    auth: Auth,
) -> AppResult<AxumJson<SessionStatusResponse>> {
    Ok(AxumJson(sync::get_status(&state, auth.member_id).await?))
}

async fn clear(State(state): State<AppState>, auth: Auth) -> AppResult<StatusCode> {
    sync::clear_session(&state, auth.member_id).await?;
    Ok(StatusCode::NO_CONTENT)
}
