use std::sync::Arc;
use std::time::Instant;

use axum::{
    extract::{Request, State},
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER, WWW_AUTHENTICATE},
        StatusCode,
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use tracing::{error, info, warn};

use crate::engine::{AnalyzeRequest, AnalyzeResponse, BatchAnalyzer};

/// Shared application state for the HTTP server.
struct AppState {
    analyzer: Arc<dyn BatchAnalyzer>,
    semaphore: Arc<tokio::sync::Semaphore>,
    inference_lock: Arc<tokio::sync::Mutex<()>>,
}

/// Build the router exposing `GET /health` (unauthenticated) and `POST /v1/analyze`
/// (optional bearer auth, queue-limited, serialized inference).
pub fn build_router(
    analyzer: Arc<dyn BatchAnalyzer>,
    auth_token: Option<String>,
    max_queued: usize,
) -> Router {
    let state = Arc::new(AppState {
        analyzer,
        semaphore: Arc::new(tokio::sync::Semaphore::new(max_queued + 1)),
        inference_lock: Arc::new(tokio::sync::Mutex::new(())),
    });

    let mut analyze_route = Router::new().route("/v1/analyze", post(analyze_handler));

    if let Some(token) = auth_token {
        analyze_route = analyze_route.layer(middleware::from_fn_with_state(
            Arc::new(token),
            bearer_auth_middleware,
        ));
    }

    Router::new()
        .route("/health", axum::routing::get(health_handler))
        .merge(analyze_route)
        .with_state(state)
}

/// Run the HTTP server until a SIGINT/SIGTERM shutdown signal is received.
pub async fn run_http(
    bind: &str,
    analyzer: Arc<dyn BatchAnalyzer>,
    auth_token: Option<String>,
    max_queued: usize,
) -> anyhow::Result<()> {
    let addr: std::net::SocketAddr = bind
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid bind address '{bind}': {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let listen_addr = listener.local_addr().unwrap_or(addr);
    let auth_enabled = auth_token.is_some();
    let app = build_router(analyzer, auth_token, max_queued);

    info!(
        addr = %listen_addr,
        auth_enabled = auth_enabled,
        "syndicrate-ner HTTP server listening"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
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
            info!("received SIGINT (Ctrl+C), shutting down gracefully");
        }
        () = terminate => {
            info!("received SIGTERM, shutting down gracefully");
        }
    }
}

async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let info = state.analyzer.model_info();
    Json(serde_json::json!({
        "ok": true,
        "service": "syndicrate-ner",
        "model": info.model,
        "device": info.device,
        "dtype": info.dtype,
        "batch_size": info.batch_size,
    }))
}

async fn analyze_handler(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let start = Instant::now();
    // Parse request body.
    let body = match axum::body::to_bytes(request.into_body(), 10 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(err) => {
            error!(
                error = %err,
                duration_ms = start.elapsed().as_millis() as u64,
                "failed to read request body"
            );
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "error": "failed to read request body" })),
            )
                .into_response();
        }
    };

    let req: AnalyzeRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(err) => {
            warn!(
                duration_ms = start.elapsed().as_millis() as u64,
                request_bytes = body.len(),
                error_kind = "invalid_request",
                "analyze request invalid"
            );
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "error": format!("invalid request: {err}") })),
            )
                .into_response();
        }
    };

    // Validate request.
    if let Err(msg) = validate_request(&req) {
        warn!(
            duration_ms = start.elapsed().as_millis() as u64,
            text_count = req.texts.len(),
            category_count = req.categories.len(),
            entity_type_count = req.entity_types.len(),
            error_kind = "invalid_request",
            reason = msg,
            "analyze request invalid"
        );
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response();
    }

    // Acquire semaphore permit without blocking (queue management).
    let _permit = match state.semaphore.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            warn!(
                duration_ms = start.elapsed().as_millis() as u64,
                text_count = req.texts.len(),
                error_kind = "queue_full",
                "analyze queue full"
            );
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(RETRY_AFTER, "1"), (CONTENT_TYPE, "application/json")],
                r#"{"error":"queue full, retry later"}"#,
            )
                .into_response();
        }
    };

    // Acquire inference lock (serialize inference).
    let _guard = state.inference_lock.lock().await;

    // Run inference in a blocking task.
    let analyzer = Arc::clone(&state.analyzer);
    let req_clone = req.clone();
    let inference_start = Instant::now();

    let result = tokio::task::spawn_blocking(move || analyzer.analyze_batch(&req_clone)).await;

    let duration_ms = inference_start.elapsed().as_millis() as u64;
    let total_ms = start.elapsed().as_millis() as u64;

    let results = match result {
        Ok(Ok(results)) => results,
        Ok(Err(err)) => {
            error!(
                error = %err,
                duration_ms,
                total_ms,
                text_count = req.texts.len(),
                "inference failed"
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(CONTENT_TYPE, "application/json")],
                r#"{"error":"inference failed"}"#,
            )
                .into_response();
        }
        Err(err) => {
            error!(
                error = %err,
                duration_ms,
                total_ms,
                text_count = req.texts.len(),
                "inference task panicked"
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(CONTENT_TYPE, "application/json")],
                r#"{"error":"inference task failed"}"#,
            )
                .into_response();
        }
    };

    // Zero-PII logging: only aggregate counts and duration.
    info!(
        text_count = req.texts.len(),
        result_count = results.len(),
        duration_ms = duration_ms,
        total_ms,
        request_bytes = body.len(),
        category_count = req.categories.len(),
        entity_type_count = req.entity_types.len(),
        "analyze completed"
    );

    let model_info = state.analyzer.model_info();
    let response = AnalyzeResponse {
        model: model_info.model,
        device: model_info.device,
        duration_ms,
        results,
    };

    Json(response).into_response()
}

fn validate_request(req: &AnalyzeRequest) -> Result<(), &'static str> {
    if req.texts.is_empty() || req.texts.len() > 200 {
        return Err("texts must have 1-200 items");
    }
    if req.categories.is_empty() && req.entity_types.is_empty() {
        return Err("at least one of categories or entity_types must be non-empty");
    }
    // 33 = 32 user categories (main-crate cap) + 1 reserved reject label appended by the service.
    if req.categories.len() > 33 {
        return Err("categories must have at most 33 items");
    }
    if req.entity_types.len() > 16 {
        return Err("entity_types must have at most 16 items");
    }
    if !(req.threshold > 0.0 && req.threshold <= 1.0) {
        return Err("threshold must be in (0.0, 1.0]");
    }
    if !(0.0..=1.0).contains(&req.classification_threshold) {
        return Err("classification_threshold must be in [0.0, 1.0]");
    }
    Ok(())
}

async fn bearer_auth_middleware(
    State(expected_token): State<Arc<String>>,
    request: Request,
    next: Next,
) -> Response {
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

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http::{Request as HttpRequest, StatusCode};
    use tower::ServiceExt;

    use crate::engine::{ExtractedEntity, ItemAnalysisResult, ModelInfo, ScoredCategory};

    struct MockAnalyzer {
        info: ModelInfo,
    }

    impl BatchAnalyzer for MockAnalyzer {
        fn model_info(&self) -> ModelInfo {
            self.info.clone()
        }

        fn analyze_batch(&self, req: &AnalyzeRequest) -> anyhow::Result<Vec<ItemAnalysisResult>> {
            Ok(req
                .texts
                .iter()
                .map(|_| ItemAnalysisResult {
                    categories: vec![ScoredCategory {
                        label: "test".to_string(),
                        confidence: 0.9,
                    }],
                    entities: vec![ExtractedEntity {
                        text: "test-entity".to_string(),
                        label: "test".to_string(),
                        confidence: 0.95,
                    }],
                })
                .collect())
        }
    }

    struct BlockingMockAnalyzer {
        info: ModelInfo,
        delay: std::time::Duration,
    }

    impl BatchAnalyzer for BlockingMockAnalyzer {
        fn model_info(&self) -> ModelInfo {
            self.info.clone()
        }

        fn analyze_batch(&self, req: &AnalyzeRequest) -> anyhow::Result<Vec<ItemAnalysisResult>> {
            std::thread::sleep(self.delay);
            Ok(req
                .texts
                .iter()
                .map(|_| ItemAnalysisResult {
                    categories: vec![],
                    entities: vec![],
                })
                .collect())
        }
    }

    fn test_model_info() -> ModelInfo {
        ModelInfo {
            model: "test-model".to_string(),
            device: "cpu".to_string(),
            dtype: "f32".to_string(),
            batch_size: 16,
        }
    }

    fn valid_request_body() -> serde_json::Value {
        serde_json::json!({
            "texts": ["test text"],
            "categories": ["AI"],
            "entity_types": ["organization"],
            "threshold": 0.5,
            "classification_threshold": 0.3
        })
    }

    async fn read_body(resp: axum::response::Response) -> Vec<u8> {
        let bytes = axum::body::to_bytes(resp.into_body(), 10 * 1024 * 1024)
            .await
            .unwrap();
        bytes.to_vec()
    }

    #[tokio::test]
    async fn health_returns_model_info() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, None, 8);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = read_body(resp).await;
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["service"], "syndicrate-ner");
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["device"], "cpu");
        assert_eq!(body["dtype"], "f32");
        assert_eq!(body["batch_size"], 16);
    }

    #[tokio::test]
    async fn analyze_success() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, None, 8);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/analyze")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&valid_request_body()).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = read_body(resp).await;
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["device"], "cpu");
        assert!(body["duration_ms"].is_number());
        assert_eq!(body["results"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn analyze_unauthorized_without_token() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, Some("secret-token".to_string()), 8);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/analyze")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&valid_request_body()).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers().get(WWW_AUTHENTICATE).unwrap(), "Bearer");
    }

    #[tokio::test]
    async fn analyze_authorized_with_correct_token() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, Some("secret-token".to_string()), 8);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/analyze")
                    .header(CONTENT_TYPE, "application/json")
                    .header(AUTHORIZATION, "Bearer secret-token")
                    .body(Body::from(
                        serde_json::to_vec(&valid_request_body()).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn analyze_wrong_token_returns_401() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, Some("secret-token".to_string()), 8);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/analyze")
                    .header(CONTENT_TYPE, "application/json")
                    .header(AUTHORIZATION, "Bearer wrong-token")
                    .body(Body::from(
                        serde_json::to_vec(&valid_request_body()).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn analyze_empty_texts_returns_422() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, None, 8);

        let body = serde_json::json!({
            "texts": [],
            "categories": ["AI"],
            "entity_types": [],
            "threshold": 0.5,
            "classification_threshold": 0.3
        });

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/analyze")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn analyze_no_categories_or_entity_types_returns_422() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, None, 8);

        let body = serde_json::json!({
            "texts": ["test"],
            "categories": [],
            "entity_types": [],
            "threshold": 0.5,
            "classification_threshold": 0.3
        });

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/analyze")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn analyze_invalid_threshold_returns_422() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, None, 8);

        let body = serde_json::json!({
            "texts": ["test"],
            "categories": ["AI"],
            "entity_types": [],
            "threshold": 0.0,
            "classification_threshold": 0.3
        });

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/analyze")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn analyze_malformed_json_returns_422() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, None, 8);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/analyze")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from("not json"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn analyze_queue_saturation_returns_429() {
        let analyzer = Arc::new(BlockingMockAnalyzer {
            info: test_model_info(),
            delay: std::time::Duration::from_millis(200),
        });
        // max_queued = 0 means 1 permit total.
        let app = build_router(analyzer, None, 0);

        let app1 = app.clone();
        let app2 = app.clone();

        let body1 = Body::from(serde_json::to_vec(&valid_request_body()).unwrap());
        let body2 = Body::from(serde_json::to_vec(&valid_request_body()).unwrap());

        let req1 = HttpRequest::builder()
            .method("POST")
            .uri("/v1/analyze")
            .header(CONTENT_TYPE, "application/json")
            .body(body1)
            .unwrap();
        let req2 = HttpRequest::builder()
            .method("POST")
            .uri("/v1/analyze")
            .header(CONTENT_TYPE, "application/json")
            .body(body2)
            .unwrap();

        // Send first request in background (it will block for 200ms).
        let handle1 = tokio::spawn(async move { app1.oneshot(req1).await.unwrap() });

        // Wait for the first request to acquire the semaphore.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Second request should get 429.
        let resp2 = app2.oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp2.headers().get(RETRY_AFTER).unwrap(), "1");

        // First request should complete successfully.
        let resp1 = handle1.await.unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn health_is_unauthenticated_even_with_token() {
        let analyzer = Arc::new(MockAnalyzer {
            info: test_model_info(),
        });
        let app = build_router(analyzer, Some("secret-token".to_string()), 8);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }
}
