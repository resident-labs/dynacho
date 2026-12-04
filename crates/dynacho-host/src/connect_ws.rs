use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{StatusCode, Uri, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use dyna_connect::DynaConnectNativePlugin;
use rpc_acp::RpcAcpPlugin;
use serde_json::json;
use tokio::sync::{broadcast, watch};

use crate::boot::DynachoHost;
use crate::connect_http::{
    ConnectAuthorizer, ConnectPrincipal, connect_auth_middleware, extract_query_param,
};

const TICKET_TTL: Duration = Duration::from_secs(30);
const MAX_TICKETS: usize = 256;
const MAX_MESSAGE_BYTES: usize = 16 * 1024;
const UI_FRAME: &str =
    r#"{"jsonrpc":"2.0","method":"session/update","params":{"topic":"ui.updated"}}"#;
const ROUTES_FRAME: &str =
    r#"{"jsonrpc":"2.0","method":"session/update","params":{"topic":"connect.routes_updated"}}"#;

struct ConnectSockets {
    tickets: Mutex<HashMap<String, Ticket>>,
    rpc: Arc<RpcAcpPlugin>,
    connect: Arc<DynaConnectNativePlugin>,
}

struct Ticket {
    principal: ConnectPrincipal,
    expiry: Instant,
}

struct SessionWatch {
    id: String,
    updates: watch::Receiver<()>,
}

pub(crate) fn routes(host: &DynachoHost, authorizer: Arc<ConnectAuthorizer>) -> Router {
    let sockets = Arc::new(ConnectSockets {
        tickets: Mutex::new(HashMap::new()),
        rpc: Arc::clone(&host.rpc),
        connect: Arc::clone(&host.connect),
    });
    Router::new()
        .route("/auth/ws-ticket", post(issue_ticket))
        .route_layer(middleware::from_fn_with_state(
            authorizer,
            connect_auth_middleware,
        ))
        .route("/ws", get(upgrade))
        .with_state(sockets)
}

async fn issue_ticket(
    State(state): State<Arc<ConnectSockets>>,
    Extension(principal): Extension<ConnectPrincipal>,
) -> Response {
    let now = Instant::now();
    let mut tickets = state.tickets.lock().unwrap_or_else(|err| err.into_inner());
    tickets.retain(|_, ticket| ticket.expiry > now);
    if tickets.len() >= MAX_TICKETS {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "too_many_tickets" })),
        )
            .into_response();
    }
    let Ok(ticket) = dyna_connect::crypto::random_b64url(32) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "ticket_generation_failed" })),
        )
            .into_response();
    };
    tickets.insert(
        ticket.clone(),
        Ticket {
            principal,
            expiry: now + TICKET_TTL,
        },
    );
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "ticket": ticket, "expires_in": TICKET_TTL.as_secs() })),
    )
        .into_response()
}

async fn upgrade(
    State(state): State<Arc<ConnectSockets>>,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let ticket = extract_query_param(&uri, "ticket").and_then(|ticket| {
        state
            .tickets
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(ticket)
    });
    let Some(ticket) = ticket.filter(|ticket| ticket.expiry > Instant::now()) else {
        return unauthorized();
    };
    let session = match ticket.principal {
        ConnectPrincipal::StaticToken => None,
        ConnectPrincipal::OwnerSession(id) => {
            let updates = state.connect.subscribe_session_state();
            if !state.connect.is_session_valid(&id).await {
                return unauthorized();
            }
            Some(SessionWatch { id, updates })
        }
    };
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| session_socket(socket, state, session))
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response()
}

async fn wait_for_invalidation(connect: &DynaConnectNativePlugin, session: Option<SessionWatch>) {
    let Some(mut session) = session else {
        return std::future::pending().await;
    };
    while session.updates.changed().await.is_ok() && connect.is_session_valid(&session.id).await {}
}

async fn session_socket(
    socket: WebSocket,
    state: Arc<ConnectSockets>,
    session: Option<SessionWatch>,
) {
    tokio::select! {
        biased;
        () = wait_for_invalidation(&state.connect, session) => {},
        () = notifications(socket, &state) => {},
    }
}

async fn notifications(mut socket: WebSocket, state: &ConnectSockets) {
    let mut ui = state.rpc.subscribe_notifications();
    let mut routes = state.connect.subscribe_route_updates();
    loop {
        let (result, frame) = tokio::select! {
            event = ui.recv() => (event.map(drop), UI_FRAME),
            event = routes.recv() => (event, ROUTES_FRAME),
            incoming = socket.recv() => match incoming {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => continue,
            },
        };
        if matches!(result, Err(broadcast::error::RecvError::Closed))
            || socket.send(Message::Text(frame.into())).await.is_err()
        {
            break;
        }
    }
}
