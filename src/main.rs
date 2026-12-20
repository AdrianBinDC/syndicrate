use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use rmcp::ServiceExt;
use tracing::{debug, info, warn};

use syndicrate::clients::apple::ApplePodcastsClient;
use syndicrate::clients::feed::ReqwestFeedFetcher;
use syndicrate::clients::podcastindex::PodcastIndexClient;
use syndicrate::clients::{FallbackPodcastDirectory, PodcastDirectory};
use syndicrate::config::Config;
use syndicrate::http::run_http;
use syndicrate::ner::HttpGlinerEnricher;
use syndicrate::server::SyndicrateServer;
use syndicrate::service::SyndicrateService;
use syndicrate::skills::SkillRegistry;
use syndicrate::store::Store;
use syndicrate::telemetry::{init_logging, Telemetry};

/// syndicrate — privacy-preserving Rust MCP RSS & podcast reader.
#[derive(Parser, Debug)]
#[command(name = "syndicrate", version, about)]
struct Cli {
    /// Run over Streamable HTTP transport instead of stdio.
    #[arg(long)]
    http: bool,

    /// Run over stdio transport (default).
    #[arg(long)]
    stdio: bool,

    /// Bind address for Streamable HTTP mode.
    #[arg(long, env = "SYNDICRATE_BIND", default_value = "127.0.0.1:8088")]
    bind: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Load `.env` if present (does not override already-set environment variables).
    let _ = dotenvy::dotenv();

    let config = Config::try_from_env()?;
    init_logging(&config.log_format);

    let cli = Cli::parse();
    let use_http = if cli.http {
        true
    } else if cli.stdio {
        false
    } else {
        std::env::var("SYNDICRATE_TRANSPORT")
            .map(|v| v.eq_ignore_ascii_case("http"))
            .unwrap_or(false)
    };
    info!(
        transport = if use_http { "http" } else { "stdio" },
        log_format = %config.log_format,
        http_timeout_secs = config.http_timeout_secs,
        max_response_bytes = config.max_response_bytes,
        freshness_ttl_secs = config.freshness_ttl_secs,
        retention_days = config.retention_days,
        sweep_interval_secs = config.sweep_interval_secs,
        enforce_ssrf_guard = config.enforce_ssrf_guard,
        ner_enabled = config.ner_url.is_some(),
        otlp_enabled = config.otlp_endpoint.is_some(),
        "configuration loaded"
    );

    let telemetry = Arc::new(Telemetry::new(config.otlp_endpoint.is_some()));
    let store = Store::open(&config.db_path)?;

    let fetcher = Arc::new(ReqwestFeedFetcher::new(
        config.user_agent.clone(),
        config.http_timeout_secs,
        config.max_response_bytes,
        config.enforce_ssrf_guard,
    )?);

    let primary: Option<Arc<dyn PodcastDirectory>> = match (
        config.podcastindex_api_key.clone(),
        config.podcastindex_api_secret.clone(),
    ) {
        (Some(key), Some(secret)) => {
            info!(
                "PodcastIndex API configured as primary podcast directory (Apple fallback enabled)"
            );
            Some(Arc::new(PodcastIndexClient::new(
                config.podcastindex_base_url.clone(),
                key,
                secret,
                config.user_agent.clone(),
                config.http_timeout_secs,
            )?))
        }
        _ => {
            info!("PodcastIndex credentials not set; using Apple iTunes Search API for podcast discovery");
            None
        }
    };

    let fallback: Arc<dyn PodcastDirectory> = Arc::new(ApplePodcastsClient::new(
        config.apple_base_url.clone(),
        config.user_agent.clone(),
        config.http_timeout_secs,
    )?);

    let directory = Arc::new(FallbackPodcastDirectory::new(
        primary,
        fallback,
        Arc::clone(&telemetry),
    ));

    let service = SyndicrateService::new(
        config.clone(),
        store,
        fetcher,
        directory,
        Arc::clone(&telemetry),
    );

    // Wire NER sidecar enricher when configured.
    let service = if let Some(ref ner_url) = config.ner_url {
        let enricher = HttpGlinerEnricher::new(
            ner_url.clone(),
            config.ner_auth_token.clone(),
            config.ner_timeout_secs,
        )?;
        telemetry.set_ner_enabled(true);
        info!(ner_enabled = true, "NER sidecar integration enabled");
        service.with_enricher(Arc::new(enricher))
    } else {
        service
    };

    // Background periodic cache retention sweeper.
    {
        let sweep_service = service.clone();
        let interval = Duration::from_secs(config.sweep_interval_secs);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await; // skip immediate tick
            loop {
                ticker.tick().await;
                if let Err(err) = sweep_service.evict_expired_internal().await {
                    warn!(error = %err, "scheduled cache retention sweep failed");
                }
            }
        });
    }

    // Optional privacy-scrubbed OTLP exporter (strictly opt-in; never runs unless configured).
    if let Some(otlp_endpoint) = config.otlp_endpoint.clone() {
        let export_telemetry = Arc::clone(&telemetry);
        let export_interval = Duration::from_secs(config.otlp_export_interval_secs);
        let export_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        info!(
            interval_secs = config.otlp_export_interval_secs,
            "opt-in OTLP metrics exporter enabled"
        );
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(export_interval);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let export_start = Instant::now();
                let exported = export_telemetry
                    .export_otlp(&export_client, &otlp_endpoint)
                    .await;
                debug!(
                    duration_ms = export_start.elapsed().as_millis() as u64,
                    exported, "otlp export completed"
                );
            }
        });
    }

    let skills = Arc::new(SkillRegistry::from_optional_dir(
        config.skills_dir.as_deref(),
    )?);
    info!(
        skill_count = skills.len(),
        custom_dir = config.skills_dir.is_some(),
        "loaded MCP skills catalog"
    );

    let server = SyndicrateServer::with_skills(service, skills);

    if use_http {
        run_http(&cli.bind, server, config.http_auth_token.clone()).await?;
    } else {
        info!("syndicrate stdio MCP transport starting");
        let running = server.serve(rmcp::transport::stdio()).await?;
        running.waiting().await?;
    }

    Ok(())
}
