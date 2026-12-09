use std::sync::Arc;

use axum::{http::StatusCode, response::IntoResponse, routing::get, Router};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use tracing::info;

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

/// Run the Streamable HTTP transport until shutdown.
pub async fn run_http(
    bind: &str,
    server: SyndicrateServer,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let addr: std::net::SocketAddr = bind
        .parse()
        .map_err(|e| format!("invalid bind address '{bind}': {e}"))?;
    let app = build_router(server);
    info!(%addr, "syndicrate Streamable HTTP transport listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn health() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        r#"{"ok":true,"service":"syndicrate"}"#,
    )
}
