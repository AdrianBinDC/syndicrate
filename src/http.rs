use std::future::Future;
use std::sync::Arc;

use axum::{http::StatusCode, response::IntoResponse, routing::get, Router};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use tracing::{error, info};

use crate::server::SyndicrateServer;

/// Build Streamable HTTP router exposing `GET /health` and MCP at `/mcp`.
pub fn build_router(server: SyndicrateServer) -> Router {
    let server = Arc::new(server);
    let factory = move || Ok(server.as_ref().clone());
    let mcp_service = StreamableHttpService::new(
        factory,
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    Router::new()
        .route("/health", get(health))
        .nest_service("/mcp", mcp_service)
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
    let app = build_router(server);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

/// Run the Streamable HTTP transport until a SIGINT/SIGTERM shutdown signal is received.
pub async fn run_http(
    bind: &str,
    server: SyndicrateServer,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let addr: std::net::SocketAddr = bind
        .parse()
        .map_err(|e| format!("invalid bind address '{bind}': {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let listen_addr = listener.local_addr().unwrap_or(addr);
    info!(addr = %listen_addr, "syndicrate Streamable HTTP transport listening");
    serve_http_with_shutdown(listener, server, shutdown_signal()).await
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

async fn health() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        r#"{"ok":true,"service":"syndicrate"}"#,
    )
}
