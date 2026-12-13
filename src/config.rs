use std::env;
use std::path::PathBuf;

/// Runtime configuration loaded from environment variables (and `.env` via `dotenvy`).
#[derive(Debug, Clone)]
pub struct Config {
    /// Path to the SQLite database file.
    pub db_path: PathBuf,
    /// Default freshness TTL in seconds before re-checking a feed with conditional GET.
    pub freshness_ttl_secs: u64,
    /// Number of days to retain cached items and search results before eviction.
    pub retention_days: u64,
    /// Interval in seconds for background cache eviction sweeps.
    pub sweep_interval_secs: u64,
    /// PodcastIndex API key (optional; falls back to Apple if missing).
    pub podcastindex_api_key: Option<String>,
    /// PodcastIndex API secret (optional; falls back to Apple if missing).
    pub podcastindex_api_secret: Option<String>,
    /// PodcastIndex API base URL (overridable for testing).
    pub podcastindex_base_url: String,
    /// Apple iTunes Search API base URL (overridable for testing).
    pub apple_base_url: String,
    /// HTTP User-Agent sent to podcast indexes and feed hosts.
    pub user_agent: String,
    /// HTTP request timeout in seconds.
    pub http_timeout_secs: u64,
    /// Maximum allowed response payload in bytes when fetching feeds.
    pub max_response_bytes: usize,
    /// Block private/loopback/link-local IP addresses to prevent SSRF (true in production).
    pub enforce_ssrf_guard: bool,
    /// Optional OTLP HTTP/JSON metrics endpoint (None = local metrics only, zero phoning home).
    pub otlp_endpoint: Option<String>,
    /// OTLP export interval in seconds when `otlp_endpoint` is configured.
    pub otlp_export_interval_secs: u64,
    /// Log format: "compact" or "json".
    pub log_format: String,
    /// Optional directory path from which to load skills instead of the built-in defaults.
    pub skills_dir: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            db_path: PathBuf::from("./syndicrate.db"),
            freshness_ttl_secs: 1800,
            retention_days: 30,
            sweep_interval_secs: 3600,
            podcastindex_api_key: None,
            podcastindex_api_secret: None,
            podcastindex_base_url: "https://api.podcastindex.org/api/1.0".to_string(),
            apple_base_url: "https://itunes.apple.com".to_string(),
            user_agent: format!(
                "syndicrate/{} (+https://github.com/AdrianBinDC/syndicrate)",
                env!("CARGO_PKG_VERSION")
            ),
            http_timeout_secs: 20,
            max_response_bytes: 10 * 1024 * 1024, // 10 MiB
            enforce_ssrf_guard: true,
            otlp_endpoint: None,
            otlp_export_interval_secs: 60,
            log_format: "compact".to_string(),
            skills_dir: None,
        }
    }
}

impl Config {
    /// Load configuration from environment variables with sensible defaults.
    pub fn from_env() -> Self {
        let defaults = Self::default();
        Self {
            db_path: env::var_os("SYNDICRATE_DB_PATH")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or(defaults.db_path),
            freshness_ttl_secs: parse_env_u64(
                "SYNDICRATE_FRESHNESS_TTL_SECS",
                defaults.freshness_ttl_secs,
            ),
            retention_days: parse_env_u64("SYNDICRATE_RETENTION_DAYS", defaults.retention_days)
                .max(1),
            sweep_interval_secs: parse_env_u64(
                "SYNDICRATE_SWEEP_INTERVAL_SECS",
                defaults.sweep_interval_secs,
            )
            .max(60),
            podcastindex_api_key: non_empty_env("PODCASTINDEX_API_KEY"),
            podcastindex_api_secret: non_empty_env("PODCASTINDEX_API_SECRET"),
            podcastindex_base_url: non_empty_env("SYNDICRATE_PODCASTINDEX_BASE_URL")
                .unwrap_or(defaults.podcastindex_base_url),
            apple_base_url: non_empty_env("SYNDICRATE_APPLE_BASE_URL")
                .unwrap_or(defaults.apple_base_url),
            user_agent: non_empty_env("SYNDICRATE_USER_AGENT").unwrap_or(defaults.user_agent),
            http_timeout_secs: parse_env_u64(
                "SYNDICRATE_HTTP_TIMEOUT_SECS",
                defaults.http_timeout_secs,
            )
            .max(1),
            max_response_bytes: parse_env_u64(
                "SYNDICRATE_MAX_RESPONSE_BYTES",
                defaults.max_response_bytes as u64,
            )
            .max(1024) as usize,
            enforce_ssrf_guard: env::var("SYNDICRATE_ALLOW_PRIVATE_NETWORKS")
                .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(defaults.enforce_ssrf_guard),
            otlp_endpoint: non_empty_env("SYNDICRATE_OTLP_ENDPOINT"),
            otlp_export_interval_secs: parse_env_u64(
                "SYNDICRATE_OTLP_EXPORT_INTERVAL_SECS",
                defaults.otlp_export_interval_secs,
            )
            .max(10),
            log_format: non_empty_env("SYNDICRATE_LOG_FORMAT").unwrap_or(defaults.log_format),
            skills_dir: env::var_os("SYNDICRATE_SKILLS_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
        }
    }

    pub fn retention_secs(&self) -> i64 {
        (self.retention_days.saturating_mul(86_400)) as i64
    }

    pub fn has_podcastindex_creds(&self) -> bool {
        self.podcastindex_api_key.is_some() && self.podcastindex_api_secret.is_some()
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_env_u64(name: &str, default: u64) -> u64 {
    non_empty_env(name)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_values_are_safe() {
        let cfg = Config::default();
        assert_eq!(cfg.freshness_ttl_secs, 1800);
        assert_eq!(cfg.retention_days, 30);
        assert_eq!(cfg.retention_secs(), 30 * 86_400);
        assert!(cfg.enforce_ssrf_guard);
        assert!(cfg.otlp_endpoint.is_none());
        assert!(!cfg.has_podcastindex_creds());
        assert!(cfg.skills_dir.is_none());
    }
}
