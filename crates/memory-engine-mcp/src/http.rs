//! The HTTP surface: rmcp's stateless streamable-HTTP service on `/mcp`, behind one
//! Bearer layer that covers every route (ADR-0020 §3, §4).
//!
//! The layer answers 401 before rmcp runs, so an unauthenticated caller learns nothing
//! about the Host check (403) or the method check (405), and an unknown path is a 401 too.
//! The nightly job's operator routes are another listener's, on loopback ([`crate::nightly`]).

use std::future::{Future, IntoFuture};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use memory_engine::traits::EmbeddingProvider;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;

use crate::auth::TokenTable;
use crate::nightly::Scheduled;
use crate::server::MemoryMcpServer;

/// How long a stop waits for open connections before it stops waiting for them.
const CONNECTION_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a stop that gave up on connections still lets finished calls send their reply.
const RESPONSE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

// A 1 MiB remember payload can grow to 6 MiB when JSON-escaped. Leave room for the RPC envelope.
const MCP_REQUEST_BODY_LIMIT_BYTES: usize = 8 * 1024 * 1024;

/// Serve MCP on `listener` until `shutdown` resolves, then flush the sidecar snapshot.
///
/// With an embedder, the embedding drain ([`crate::drain`]) runs beside the server and stops
/// with it, before the flush. The idle-segment sweep ([`crate::lifecycle::sweep`]) runs beside it
/// with or without an embedder. With `nightly`, the job's schedule and operator listener run
/// beside it and stop with it.
///
/// `allowed_hosts` are added to rmcp's loopback default, never in place of it, so the
/// Host list can never be empty (rmcp reads an empty list as "admit every host").
///
/// # Errors
///
/// Returns the I/O error that stops the server.
pub async fn serve(
    listener: TcpListener,
    server: MemoryMcpServer,
    tokens: TokenTable,
    allowed_hosts: Vec<String>,
    nightly: Option<Scheduled>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let engine = Arc::clone(&server.engine);
    let in_flight = Arc::clone(&server.in_flight);
    // A set, so the drain is aborted even when this future is dropped instead of finishing.
    let mut drain = tokio::task::JoinSet::new();
    if let Some(embedder) = &server.embedder {
        drain.spawn(crate::drain::run(
            Arc::clone(&engine),
            Arc::clone(embedder.provider()) as Arc<dyn EmbeddingProvider>,
            Arc::clone(&in_flight),
            server.embed_backoff,
        ));
    }
    drain.spawn(crate::lifecycle::sweep(
        Arc::clone(&engine),
        Arc::clone(&in_flight),
    ));
    // No fence: it writes nothing, and a stop aborts it with the rest of the set.
    drain.spawn(crate::context::warm::run(server.clone()));
    if let Some(nightly) = nightly {
        nightly.spawn(&mut drain);
    }
    let (stopping, stopped) = tokio::sync::oneshot::channel();
    let serving = axum::serve(listener, router(server, tokens, allowed_hosts))
        .with_graceful_shutdown(async move {
            shutdown.await;
            let _ = stopping.send(());
        })
        .into_future();
    tokio::pin!(serving);
    // hyper has no read timeout here, so a peer that sends half a request would hold the
    // graceful shutdown open for good. Connections get a grace period; calls already
    // started are still waited for below, whatever their connection does.
    let all_closed = tokio::select! {
        result = &mut serving => { result?; true }
        () = async {
            if stopped.await.is_ok() {
                tokio::time::sleep(CONNECTION_GRACE).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            tracing::warn!("connections still open {CONNECTION_GRACE:?} after shutdown; no longer waiting for them");
            false
        }
    };
    // axum returns once connections close, but rmcp runs each call in its own task, so a
    // call whose client hung up may still be writing: wait for every call to finish. A
    // flush beside a write could pair the new DB fingerprint with old projections. The
    // fence is never released, so a call queued behind it cannot commit after the flush;
    // the process exits once `serve` returns.
    std::mem::forget(in_flight.write_owned().await);
    // A settle and a nightly write hold the fence too, so one in progress has committed and none
    // can start: a night's run that goes on finds the fence closed at its next step. An
    // embed call still in flight is abandoned, its item retried at the next start. Awaiting
    // the abort drops the drain's engine before the flush.
    drain.shutdown().await;
    // Best effort: the DB is the source of truth, so a failed flush only means the next
    // open rebuilds the projections from it.
    if let Err(e) = engine.flush_snapshot().await {
        tracing::warn!("failed to flush sidecar snapshot on shutdown: {e}");
    }
    // A call that outlasted the grace has committed by now; let its response reach the
    // client before the process exits, or the client sees a reset and may retry it.
    if !all_closed {
        let _ = tokio::time::timeout(RESPONSE_GRACE, &mut serving).await;
    }
    Ok(())
}

/// Validate one allowed `Host` value: a host name or `host:port`, never a wildcard.
///
/// rmcp compares entries literally, so `*` would admit nothing while its author believes
/// it admits everything; userinfo would silently reduce to the bare host.
///
/// # Errors
///
/// Returns the reason the value is refused.
pub fn parse_allowed_host(value: &str) -> Result<String, String> {
    let refused = || {
        format!(
            "an allowed host is a host name or host:port (a port from 0 to 65535), without '*', '@' or spaces: {value:?}"
        )
    };
    if value.is_empty() || value.trim() != value || value.contains(['*', '@']) {
        return Err(refused());
    }
    let authority = axum::http::uri::Authority::try_from(value).map_err(|_| refused())?;
    // rmcp reads an entry whose port does not parse as "any port", so a typo would widen it.
    let after_host = value.rsplit_once(']').map_or(value, |(_, rest)| rest);
    if after_host.contains(':') && authority.port_u16().is_none() {
        return Err(refused());
    }
    Ok(value.to_owned())
}

fn router(server: MemoryMcpServer, tokens: TokenTable, allowed_hosts: Vec<String>) -> Router {
    let state = server.clone();
    let mut config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(MCP_REQUEST_BODY_LIMIT_BYTES);
    config.allowed_hosts.extend(allowed_hosts);
    let mcp = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    Router::new()
        .route_service("/mcp", mcp)
        .route("/lifecycle/events", post(crate::lifecycle::events))
        .route("/lifecycle/context", post(crate::context::context))
        .route(
            "/lifecycle/memory-files",
            post(crate::memory_files::memory_files),
        )
        .route("/backfill/uploads", post(crate::backfill::uploads))
        .with_state(state)
        // Last on purpose: a route added after this layer would be served unauthenticated.
        .layer(from_fn_with_state(Arc::new(tokens), require_machine))
}

async fn require_machine(
    State(tokens): State<Arc<TokenTable>>,
    mut request: Request,
    next: Next,
) -> Response {
    let machine = {
        let mut values = request.headers().get_all(AUTHORIZATION).iter();
        match (values.next(), values.next()) {
            (Some(value), None) => tokens.authenticate(value.as_bytes()).cloned(),
            _ => None,
        }
    };
    let Some(machine) = machine else {
        return (StatusCode::UNAUTHORIZED, [(WWW_AUTHENTICATE, "Bearer")]).into_response();
    };
    // Nothing behind this layer needs the token, so nothing behind it can leak it.
    request.headers_mut().remove(AUTHORIZATION);
    request.extensions_mut().insert(machine);
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_allowed_host_accepts_authorities() {
        for host in ["memory.example", "memory.example:8443", "[::1]"] {
            assert_eq!(parse_allowed_host(host).unwrap(), host);
        }
    }

    #[test]
    fn parse_allowed_host_refuses_wildcards_userinfo_and_whitespace() {
        for host in [
            "",
            "*",
            "*.example",
            "user@memory.example",
            " memory.example",
            "memory.example ",
            "memory.example:",
            "memory.example:99999",
            "memory.example:https",
        ] {
            assert!(parse_allowed_host(host).is_err(), "{host:?}");
        }
    }
}
