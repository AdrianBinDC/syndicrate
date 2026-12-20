use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use axum::{
    extract::{Request, State},
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE},
        StatusCode,
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use tracing::{debug, error, info};

use crate::security::constant_time_eq;
use crate::server::SyndicrateServer;

/// Build Streamable HTTP router exposing `GET /health` and MCP at `/mcp` without auth.
pub fn build_router(server: SyndicrateServer) -> Router {
    build_router_with_auth(server, None)
}

/// Build Streamable HTTP router exposing `GET /health` (always unauthenticated) and MCP at `/mcp`
/// (protected by bearer authentication when `auth_token` is `Some`).
pub fn build_router_with_auth(server: SyndicrateServer, auth_token: Option<String>) -> Router {
    let server = Arc::new(server);
    let factory = move || Ok(server.as_ref().clone());
    let mcp_service = StreamableHttpService::new(
        factory,
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let mcp_router = Router::new().nest_service("/mcp", mcp_service);
    let mcp_router = if let Some(token) = auth_token {
        mcp_router.route_layer(middleware::from_fn_with_state(
            Arc::new(token),
            bearer_auth_middleware,
        ))
    } else {
        mcp_router
    };
    Router::new()
        .route("/health", get(health))
        .merge(mcp_router)
}

/// Serve the Streamable HTTP transport on a pre-bound listener until `shutdown` resolves.
pub async fn serve_http_with_shutdown<F>(
    listener: tokio::net::TcpListener,
    server: SyndicrateServer,
    shutdown: F,
) -> std::result::Result<(), Box<dyn std::error::Error>>
where
    F: Future<Output = ()> + Send + 'static,
{
    serve_http_with_shutdown_and_auth(listener, server, shutdown, None).await
}

/// Serve the Streamable HTTP transport with optional bearer token auth until `shutdown` resolves.
pub async fn serve_http_with_shutdown_and_auth<F>(
    listener: tokio::net::TcpListener,
    server: SyndicrateServer,
    shutdown: F,
    auth_token: Option<String>,
) -> std::result::Result<(), Box<dyn std::error::Error>>
where
    F: Future<Output = ()> + Send + 'static,
{
    let app = build_router_with_auth(server, auth_token);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

/// Run the Streamable HTTP transport until a SIGINT/SIGTERM shutdown signal is received.
pub async fn run_http(
    bind: &str,
    server: SyndicrateServer,
    auth_token: Option<String>,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let addr: std::net::SocketAddr = bind
        .parse()
        .map_err(|e| format!("invalid bind address '{bind}': {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let listen_addr = listener.local_addr().unwrap_or(addr);
    info!(
        addr = %listen_addr,
        auth_enabled = auth_token.is_some(),
        "syndicrate Streamable HTTP transport listening"
    );
    serve_http_with_shutdown_and_auth(listener, server, shutdown_signal(), auth_token).await
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            error!(error = %err, "failed to install Ctrl+C signal handler");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(err) => {
                error!(error = %err, "failed to install SIGTERM signal handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {
            info!("received SIGINT (Ctrl+C), shutting down Streamable HTTP server gracefully");
        }
        () = terminate => {
            info!("received SIGTERM, shutting down Streamable HTTP server gracefully");
        }
    }
}

async fn bearer_auth_middleware(
    State(expected_token): State<Arc<String>>,
    request: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let authorized = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| {
            let trimmed = raw.trim();
            let mut parts = trimmed.splitn(2, |c: char| c.is_ascii_whitespace());
            let scheme = parts.next()?;
            let token = parts.next()?.trim();
            if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
                Some(constant_time_eq(
                    token.as_bytes(),
                    expected_token.as_bytes(),
                ))
            } else {
                None
            }
        })
        .unwrap_or(false);
    debug!(
        authorized,
        duration_ms = start.elapsed().as_millis() as u64,
        "mcp auth check"
    );

    if authorized {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [
                (WWW_AUTHENTICATE, "Bearer"),
                (CONTENT_TYPE, "application/json"),
            ],
            r#"{"error":"unauthorized"}"#,
        )
            .into_response()
    }
}

async fn health() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        r#"{"ok":true,"service":"syndicrate"}"#,
    )
}
