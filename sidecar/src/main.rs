use std::sync::Arc;

use clap::Parser;
use tracing::info;
use tracing_subscriber::EnvFilter;

use syndicrate_ner::engine::{BatchAnalyzer, GlinerEngine};
use syndicrate_ner::http::run_http;

/// GLiNER2.5 NER sidecar service for syndicrate.
#[derive(Parser, Debug)]
#[command(name = "syndicrate-ner", version, about)]
struct Cli {
    /// Bind address for the HTTP server.
    #[arg(long, env = "SYNDICRATE_NER_BIND", default_value = "127.0.0.1:8090")]
    bind: String,

    /// Path to a local GLiNER2.5 model directory (overrides variant).
    #[arg(long, env = "SYNDICRATE_NER_MODEL")]
    model: Option<String>,

    /// Model variant to use (multi, base, small).
    #[arg(long, env = "SYNDICRATE_NER_MODEL_VARIANT", default_value = "multi")]
    model_variant: Option<String>,

    /// Use CUDA for inference.
    #[arg(long, env = "SYNDICRATE_NER_CUDA")]
    cuda: bool,

    /// Use FP16 precision (defaults to true with CUDA, false otherwise).
    #[arg(long, env = "SYNDICRATE_NER_FP16")]
    fp16: Option<bool>,

    /// Batch size for inference.
    #[arg(long, env = "SYNDICRATE_NER_BATCH_SIZE", default_value = "16")]
    batch_size: usize,

    /// Maximum words per text for inference.
    #[arg(long, env = "SYNDICRATE_NER_MAX_WORDS", default_value = "256")]
    max_words: usize,

    /// Maximum queued requests (0 = no queuing beyond the current request).
    #[arg(long, env = "SYNDICRATE_NER_MAX_QUEUED", default_value = "8")]
    max_queued: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();

    init_logging();

    let cli = Cli::parse();

    let use_fp16 = cli.fp16.unwrap_or(cli.cuda);

    let analyzer: Arc<dyn BatchAnalyzer> = Arc::new(GlinerEngine::new(
        cli.model.as_deref(),
        cli.model_variant.as_deref(),
        cli.cuda,
        use_fp16,
        cli.batch_size,
        cli.max_words,
    )?);

    let auth_token = load_token()?;

    info!(
        bind = %cli.bind,
        auth_enabled = auth_token.is_some(),
        "starting syndicrate-ner sidecar"
    );

    run_http(&cli.bind, analyzer, auth_token, cli.max_queued).await
}

fn init_logging() {
    let log_format = std::env::var("SYNDICRATE_LOG_FORMAT").unwrap_or_default();
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("syndicrate_ner=info,warn"));

    if log_format.eq_ignore_ascii_case("json") {
        let _ = tracing_subscriber::fmt()
            .json()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .with_env_filter(filter)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .compact()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .with_env_filter(filter)
            .try_init();
    }
}

fn load_token() -> anyhow::Result<Option<String>> {
    if let Ok(path) = std::env::var("SYNDICRATE_NER_TOKEN_FILE") {
        let token = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("failed to read token file '{path}': {e}"))?;
        let token = token.trim().to_string();
        if !token.is_empty() {
            return Ok(Some(token));
        }
    }

    if let Ok(token) = std::env::var("SYNDICRATE_NER_TOKEN") {
        let token = token.trim().to_string();
        if !token.is_empty() {
            return Ok(Some(token));
        }
    }

    Ok(None)
}
