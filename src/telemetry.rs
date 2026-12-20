use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::warn;
use tracing_subscriber::EnvFilter;

use crate::store::StoreCounts;

/// Duration at or above which a per-operation log is emitted at `warn!` instead of `debug!`/`info!`.
pub(crate) const SLOW_OP_WARN_MS: u64 = 1_500;

/// Initialize structured logging strictly on `stderr` so MCP `stdio` frames on `stdout` are never corrupted.
pub fn init_logging(log_format: &str) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("syndicrate=info,warn"));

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

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct ToolMetrics {
    pub calls: u64,
    pub errors: u64,
    pub avg_duration_ms: u64,
    pub max_duration_ms: u64,
}

#[derive(Debug, Default)]
struct ToolAccumulator {
    calls: u64,
    errors: u64,
    total_duration_ms: u64,
    max_duration_ms: u64,
}

/// Privacy-preserving telemetry snapshot.
/// Contains strictly aggregate operational metrics — never URLs, feed titles, queries, or credentials.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TelemetrySnapshot {
    pub service: String,
    pub version: String,
    pub privacy_mode: String,
    pub otlp_export_enabled: bool,
    pub uptime_secs: u64,
    pub cache: CacheMetrics,
    pub network: NetworkMetrics,
    pub security: SecurityMetrics,
    pub ner: NerMetrics,
    pub providers: BTreeMap<String, u64>,
    pub tools: BTreeMap<String, ToolMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreCounts>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CacheMetrics {
    pub hits: u64,
    pub misses: u64,
    pub conditional_304: u64,
    pub evictions: u64,
    pub hit_ratio: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NetworkMetrics {
    pub fetches: u64,
    pub errors: u64,
    pub provider_fallbacks: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SecurityMetrics {
    pub ssrf_blocks: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct NerMetrics {
    pub enabled: bool,
    pub batches: u64,
    pub items_analyzed: u64,
    pub cache_hits: u64,
    pub errors: u64,
    pub avg_batch_ms: u64,
}

/// Thread-safe, zero-PII in-process telemetry collector with optional OTLP/HTTP JSON export.
pub struct Telemetry {
    started_at_unix: u64,
    otlp_export_enabled: bool,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    conditional_304: AtomicU64,
    cache_evictions: AtomicU64,
    network_fetches: AtomicU64,
    network_errors: AtomicU64,
    provider_fallbacks: AtomicU64,
    ssrf_blocks: AtomicU64,
    ner_enabled: AtomicBool,
    ner_batches: AtomicU64,
    ner_items_analyzed: AtomicU64,
    ner_cache_hits: AtomicU64,
    ner_errors: AtomicU64,
    ner_total_batch_ms: AtomicU64,
    providers: Mutex<BTreeMap<String, u64>>,
    tools: Mutex<BTreeMap<String, ToolAccumulator>>,
}

impl Telemetry {
    pub fn new(otlp_export_enabled: bool) -> Self {
        let now = unix_now_secs();
        Self {
            started_at_unix: now,
            otlp_export_enabled,
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            conditional_304: AtomicU64::new(0),
            cache_evictions: AtomicU64::new(0),
            network_fetches: AtomicU64::new(0),
            network_errors: AtomicU64::new(0),
            provider_fallbacks: AtomicU64::new(0),
            ssrf_blocks: AtomicU64::new(0),
            ner_enabled: AtomicBool::new(false),
            ner_batches: AtomicU64::new(0),
            ner_items_analyzed: AtomicU64::new(0),
            ner_cache_hits: AtomicU64::new(0),
            ner_errors: AtomicU64::new(0),
            ner_total_batch_ms: AtomicU64::new(0),
            providers: Mutex::new(BTreeMap::new()),
            tools: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn record_cache_hit(&self) {
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_cache_miss(&self) {
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_conditional_304(&self) {
        self.conditional_304.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_evictions(&self, count: u64) {
        if count > 0 {
            self.cache_evictions.fetch_add(count, Ordering::Relaxed);
        }
    }

    pub fn record_network_fetch(&self) {
        self.network_fetches.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_network_error(&self) {
        self.network_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_provider_fallback(&self) {
        self.provider_fallbacks.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_ssrf_block(&self) {
        self.ssrf_blocks.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_ner_enabled(&self, enabled: bool) {
        self.ner_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Record a single NER batch analysis. Only aggregate counts and durations are stored — never entity text or URLs.
    pub fn record_ner_batch(
        &self,
        items_analyzed: u64,
        cache_hits: u64,
        duration_ms: u64,
        is_error: bool,
    ) {
        if items_analyzed > 0 || is_error {
            self.ner_batches.fetch_add(1, Ordering::Relaxed);
            self.ner_total_batch_ms
                .fetch_add(duration_ms, Ordering::Relaxed);
        }
        self.ner_items_analyzed
            .fetch_add(items_analyzed, Ordering::Relaxed);
        self.ner_cache_hits.fetch_add(cache_hits, Ordering::Relaxed);
        if is_error {
            self.ner_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record a call to a known static provider name (`"podcastindex"`, `"apple"`, `"direct"`).
    pub fn record_provider_call(&self, provider: &str) {
        let safe_provider = match provider {
            "podcastindex" | "apple" | "direct" => provider,
            _ => "other",
        };
        if let Ok(mut map) = self.providers.lock() {
            *map.entry(safe_provider.to_string()).or_insert(0) += 1;
        }
    }

    /// Record aggregate latency and error status for a named MCP operation.
    pub fn record_tool_call(&self, tool_name: &'static str, duration_ms: u64, is_error: bool) {
        if let Ok(mut map) = self.tools.lock() {
            let entry = map.entry(tool_name.to_string()).or_default();
            entry.calls += 1;
            if is_error {
                entry.errors += 1;
            }
            entry.total_duration_ms = entry.total_duration_ms.saturating_add(duration_ms);
            if duration_ms > entry.max_duration_ms {
                entry.max_duration_ms = duration_ms;
            }
        }
    }

    pub fn snapshot(&self, store: Option<StoreCounts>) -> TelemetrySnapshot {
        let hits = self.cache_hits.load(Ordering::Relaxed);
        let misses = self.cache_misses.load(Ordering::Relaxed);
        let total = hits + misses;
        let hit_ratio = if total > 0 {
            ((hits as f64 / total as f64) * 10_000.0).round() / 10_000.0
        } else {
            0.0
        };

        let providers = self.providers.lock().map(|m| m.clone()).unwrap_or_default();

        let tools = self
            .tools
            .lock()
            .map(|m| {
                m.iter()
                    .map(|(k, acc)| {
                        let avg = acc.total_duration_ms.checked_div(acc.calls).unwrap_or(0);
                        (
                            k.clone(),
                            ToolMetrics {
                                calls: acc.calls,
                                errors: acc.errors,
                                avg_duration_ms: avg,
                                max_duration_ms: acc.max_duration_ms,
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        TelemetrySnapshot {
            service: "syndicrate".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            privacy_mode: "strict-aggregate-no-pii".to_string(),
            otlp_export_enabled: self.otlp_export_enabled,
            uptime_secs: unix_now_secs().saturating_sub(self.started_at_unix),
            cache: CacheMetrics {
                hits,
                misses,
                conditional_304: self.conditional_304.load(Ordering::Relaxed),
                evictions: self.cache_evictions.load(Ordering::Relaxed),
                hit_ratio,
            },
            network: NetworkMetrics {
                fetches: self.network_fetches.load(Ordering::Relaxed),
                errors: self.network_errors.load(Ordering::Relaxed),
                provider_fallbacks: self.provider_fallbacks.load(Ordering::Relaxed),
            },
            security: SecurityMetrics {
                ssrf_blocks: self.ssrf_blocks.load(Ordering::Relaxed),
            },
            ner: {
                let batches = self.ner_batches.load(Ordering::Relaxed);
                let total_ms = self.ner_total_batch_ms.load(Ordering::Relaxed);
                NerMetrics {
                    enabled: self.ner_enabled.load(Ordering::Relaxed),
                    batches,
                    items_analyzed: self.ner_items_analyzed.load(Ordering::Relaxed),
                    cache_hits: self.ner_cache_hits.load(Ordering::Relaxed),
                    errors: self.ner_errors.load(Ordering::Relaxed),
                    avg_batch_ms: total_ms.checked_div(batches).unwrap_or(0),
                }
            },
            providers,
            tools,
            store,
        }
    }

    /// Build a standards-compliant OTLP/HTTP JSON metrics payload containing strictly aggregate counters.
    pub fn build_otlp_payload(&self) -> Value {
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_string();
        let start_nanos = (self.started_at_unix as u128 * 1_000_000_000).to_string();
        let snap = self.snapshot(None);

        let counter_metric = |name: &str, desc: &str, value: u64| {
            json!({
                "name": name,
                "description": desc,
                "sum": {
                    "aggregationTemporality": 2,
                    "isMonotonic": true,
                    "dataPoints": [{
                        "startTimeUnixNano": start_nanos,
                        "timeUnixNano": now_nanos,
                        "asInt": value.to_string()
                    }]
                }
            })
        };

        json!({
            "resourceMetrics": [{
                "resource": {
                    "attributes": [
                        { "key": "service.name", "value": { "stringValue": "syndicrate" } },
                        { "key": "service.version", "value": { "stringValue": env!("CARGO_PKG_VERSION") } },
                        { "key": "telemetry.privacy_mode", "value": { "stringValue": "strict-aggregate-no-pii" } }
                    ]
                },
                "scopeMetrics": [{
                    "scope": { "name": "syndicrate.telemetry", "version": env!("CARGO_PKG_VERSION") },
                    "metrics": [
                        counter_metric("syndicrate.cache.hits", "Cache hits", snap.cache.hits),
                        counter_metric("syndicrate.cache.misses", "Cache misses", snap.cache.misses),
                        counter_metric("syndicrate.cache.conditional_304", "HTTP 304 Not Modified responses", snap.cache.conditional_304),
                        counter_metric("syndicrate.cache.evictions", "Evicted expired cache rows", snap.cache.evictions),
                        counter_metric("syndicrate.network.fetches", "Upstream feed fetches", snap.network.fetches),
                        counter_metric("syndicrate.network.errors", "Upstream network errors", snap.network.errors),
                        counter_metric("syndicrate.provider.fallbacks", "PodcastIndex-to-Apple fallbacks", snap.network.provider_fallbacks),
                        counter_metric("syndicrate.security.ssrf_blocks", "Blocked SSRF attempts", snap.security.ssrf_blocks),
                        counter_metric("syndicrate.ner.batches", "NER sidecar batch requests", snap.ner.batches),
                        counter_metric("syndicrate.ner.items_analyzed", "Items sent to NER sidecar", snap.ner.items_analyzed),
                        counter_metric("syndicrate.ner.cache_hits", "NER results served from cache", snap.ner.cache_hits),
                        counter_metric("syndicrate.ner.errors", "NER sidecar errors", snap.ner.errors)
                    ]
                }]
            }]
        })
    }

    /// Push one privacy-scrubbed OTLP/HTTP JSON metrics snapshot to a user-configured collector.
    pub async fn export_otlp(&self, client: &reqwest::Client, endpoint: &str) -> bool {
        let payload = self.build_otlp_payload();
        match client.post(endpoint).json(&payload).send().await {
            Ok(resp) if resp.status().is_success() => true,
            Ok(resp) => {
                warn!(
                    status = resp.status().as_u16(),
                    "otlp metrics export returned non-success status"
                );
                false
            }
            Err(err) => {
                warn!(error = %err, "otlp metrics export failed");
                false
            }
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_records_aggregates_without_pii() {
        let t = Telemetry::new(false);
        t.record_cache_hit();
        t.record_cache_hit();
        t.record_cache_miss();
        t.record_conditional_304();
        t.record_provider_call("podcastindex");
        t.record_provider_call("https://secret.example.com/feed?token=abc");
        t.record_tool_call("read_feed", 25, false);
        t.record_tool_call("read_feed", 75, true);
        t.record_ssrf_block();

        let snap = t.snapshot(None);
        assert_eq!(snap.cache.hits, 2);
        assert_eq!(snap.cache.misses, 1);
        assert_eq!(snap.cache.conditional_304, 1);
        assert_eq!(snap.security.ssrf_blocks, 1);
        assert_eq!(snap.providers.get("podcastindex"), Some(&1));
        assert_eq!(snap.providers.get("other"), Some(&1));

        // Ensure arbitrary strings passed to provider recorder never leak into snapshot or OTLP JSON
        let serialized = serde_json::to_string(&snap).unwrap();
        assert!(!serialized.contains("secret.example.com"));
        assert!(!serialized.contains("token=abc"));

        let otlp = t.build_otlp_payload().to_string();
        assert!(otlp.contains("syndicrate.cache.hits"));
        assert!(!otlp.contains("secret.example.com"));
    }

    #[test]
    fn ner_metrics_track_counters_without_pii() {
        let t = Telemetry::new(false);
        t.set_ner_enabled(true);

        // Record a successful batch: 5 items analyzed, 2 cache hits, 120ms, no error
        t.record_ner_batch(5, 2, 120, false);
        // Record a failed batch: 3 items analyzed, 0 cache hits, 80ms, error
        t.record_ner_batch(3, 0, 80, true);

        let snap = t.snapshot(None);
        assert!(snap.ner.enabled);
        assert_eq!(snap.ner.batches, 2);
        assert_eq!(snap.ner.items_analyzed, 8);
        assert_eq!(snap.ner.cache_hits, 2);
        assert_eq!(snap.ner.errors, 1);
        // avg_batch_ms = (120 + 80) / 2 = 100
        assert_eq!(snap.ner.avg_batch_ms, 100);

        // Zero-PII: serialized snapshot must not contain any entity text or URLs
        let serialized = serde_json::to_string(&snap).unwrap();
        assert!(!serialized.contains("entity"));
        assert!(!serialized.contains("http"));

        // OTLP payload must include NER counters
        let otlp = t.build_otlp_payload().to_string();
        assert!(otlp.contains("syndicrate.ner.batches"));
        assert!(otlp.contains("syndicrate.ner.items_analyzed"));
        assert!(otlp.contains("syndicrate.ner.cache_hits"));
        assert!(otlp.contains("syndicrate.ner.errors"));
    }

    #[test]
    fn ner_metrics_disabled_by_default() {
        let t = Telemetry::new(false);
        let snap = t.snapshot(None);
        assert!(!snap.ner.enabled);
        assert_eq!(snap.ner.batches, 0);
        assert_eq!(snap.ner.items_analyzed, 0);
        assert_eq!(snap.ner.cache_hits, 0);
        assert_eq!(snap.ner.errors, 0);
        assert_eq!(snap.ner.avg_batch_ms, 0);
    }

    #[test]
    fn ner_cache_only_hits_do_not_dilute_avg_batch_ms() {
        let t = Telemetry::new(false);
        t.set_ner_enabled(true);
        t.record_ner_batch(10, 0, 200, false);
        t.record_ner_batch(0, 10, 0, false);
        t.record_ner_batch(0, 10, 0, false);
        t.record_ner_batch(0, 10, 0, false);

        let snap = t.snapshot(None);
        assert_eq!(snap.ner.batches, 1);
        assert_eq!(snap.ner.items_analyzed, 10);
        assert_eq!(snap.ner.cache_hits, 30);
        assert_eq!(snap.ner.avg_batch_ms, 200);
    }
}
