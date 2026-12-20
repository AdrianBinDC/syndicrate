use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

use crate::error::{Result, SyndicrateError};
use crate::store::ItemRecord;

/// A category label with its classification confidence (Section 1.1 wire contract).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ScoredCategory {
    pub label: String,
    pub confidence: f32,
}

/// An extracted entity with its label and confidence (Section 1.1 wire contract).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExtractedEntity {
    pub text: String,
    pub label: String,
    pub confidence: f32,
}

/// Per-item analysis result returned by the sidecar for one input text.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ItemAnalysis {
    #[serde(default)]
    pub categories: Vec<ScoredCategory>,
    #[serde(default)]
    pub entities: Vec<ExtractedEntity>,
}

/// Request body for `POST /v1/analyze` (Section 1.1 wire contract).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AnalyzeRequest {
    pub texts: Vec<String>,
    pub categories: Vec<String>,
    pub multi_label: bool,
    pub entity_types: Vec<String>,
    pub threshold: f32,
    pub classification_threshold: f32,
}

/// Response body for `POST /v1/analyze` (Section 1.1 wire contract).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AnalyzeResponse {
    pub model: String,
    pub device: String,
    pub duration_ms: u64,
    pub results: Vec<ItemAnalysis>,
}

/// Response body for `GET /health` (Section 1.1 wire contract).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NerHealth {
    pub ok: bool,
    pub service: String,
    pub model: String,
    pub device: String,
    pub dtype: String,
    pub batch_size: usize,
}

/// Aggregated entity occurrence count within a digest group.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EntityCount {
    pub text: String,
    pub label: String,
    pub count: usize,
}

/// A digest item enriched with sidecar analysis results.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GroupedDigestItem {
    pub feed_id: i64,
    pub feed_title: String,
    pub feed_tags: Vec<String>,
    pub item: ItemRecord,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<ScoredCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<ExtractedEntity>,
}

/// A deterministic group of digest items sharing a category or entity anchor.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DigestGroup {
    pub label: String,
    pub grouping_basis: String,
    pub item_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_entities: Vec<EntityCount>,
    pub items: Vec<GroupedDigestItem>,
}

/// Full response payload for the `group_digest` MCP tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GroupedDigestResponse {
    pub grouping_mode: String,
    pub model: String,
    pub feeds_checked: usize,
    pub feeds_refreshed: usize,
    #[serde(default)]
    pub stale_feeds_queued: usize,
    pub cache_hits: usize,
    pub refresh_errors: usize,
    pub total_in_window: usize,
    pub items_analyzed: usize,
    pub analysis_cache_hits: usize,
    pub has_more: bool,
    pub groups: Vec<DigestGroup>,
}

/// Abstraction over the NER sidecar so the service layer can be tested with mocks.
#[async_trait]
pub trait ItemEnricher: Send + Sync {
    async fn health(&self) -> Result<NerHealth>;
    async fn analyze(&self, req: &AnalyzeRequest) -> Result<AnalyzeResponse>;
}

/// HTTP client for the `syndicrate-ner` sidecar (`/health` + `/v1/analyze`).
pub struct HttpGlinerEnricher {
    client: reqwest::Client,
    base_url: String,
    token: Option<String>,
}

impl HttpGlinerEnricher {
    pub fn new(base_url: String, token: Option<String>, timeout_secs: u64) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .map_err(|e| SyndicrateError::Network(format!("build NER client: {e}")))?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
        })
    }

    /// Attach the optional bearer token, send the request, and map transport /
    /// HTTP-status failures to `ProviderUnavailable`. Never includes the request
    /// body (article text) in error messages.
    async fn send(&self, builder: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let builder = match &self.token {
            Some(token) => {
                builder.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            }
            None => builder,
        };
        let resp = builder.send().await.map_err(|e| {
            SyndicrateError::ProviderUnavailable(format!(
                "NER sidecar request failed: {}",
                e.without_url()
            ))
        })?;
        if !resp.status().is_success() {
            return Err(SyndicrateError::ProviderUnavailable(format!(
                "NER sidecar returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        Ok(resp)
    }
}

#[async_trait]
impl ItemEnricher for HttpGlinerEnricher {
    async fn health(&self) -> Result<NerHealth> {
        let start = Instant::now();
        let url = format!("{}/health", self.base_url);
        let result: Result<NerHealth> = async {
            let resp = self.send(self.client.get(&url)).await?;
            resp.json()
                .await
                .map_err(|e| SyndicrateError::Parse(format!("NER health JSON parse failed: {e}")))
        }
        .await;
        match result {
            Ok(body) => {
                debug!(
                    duration_ms = start.elapsed().as_millis() as u64,
                    "ner health completed"
                );
                Ok(body)
            }
            Err(err) => {
                warn!(
                    duration_ms = start.elapsed().as_millis() as u64,
                    error_kind = err.error_kind(),
                    "ner health failed"
                );
                Err(err)
            }
        }
    }

    async fn analyze(&self, req: &AnalyzeRequest) -> Result<AnalyzeResponse> {
        let start = Instant::now();
        let text_count = req.texts.len();
        let category_count = req.categories.len();
        let entity_type_count = req.entity_types.len();
        let url = format!("{}/v1/analyze", self.base_url);
        let result: Result<AnalyzeResponse> = async {
            let resp = self.send(self.client.post(&url).json(req)).await?;
            resp.json()
                .await
                .map_err(|e| SyndicrateError::Parse(format!("NER analyze JSON parse failed: {e}")))
        }
        .await;
        match result {
            Ok(body) => {
                debug!(
                    text_count,
                    category_count,
                    entity_type_count,
                    result_count = body.results.len(),
                    duration_ms = start.elapsed().as_millis() as u64,
                    sidecar_duration_ms = body.duration_ms,
                    "ner analyze completed"
                );
                Ok(body)
            }
            Err(err) => {
                warn!(
                    text_count,
                    duration_ms = start.elapsed().as_millis() as u64,
                    error_kind = err.error_kind(),
                    "ner analyze failed"
                );
                Err(err)
            }
        }
    }
}

/// Default zero-shot entity types used when the caller omits `entity_types`.
pub const DEFAULT_ENTITY_TYPES: &[&str] = &["organization", "product", "technology", "person"];
/// Reserved reject category appended to user categories in category mode so off-topic items
/// fall into "Uncategorized" instead of being absorbed by the nearest topic at high confidence.
/// Never surfaced as a group label.
pub const REJECT_CATEGORY: &str = "General News / Not Relevant";

/// Maximum characters of title + summary sent to the sidecar for analysis.
const MAX_ANALYSIS_CHARS: usize = 1_200;

/// Normalize an entity surface text to a stable grouping key.
fn normalize_key(text: &str) -> String {
    text.trim().to_lowercase()
}

/// Build the text sent to the sidecar for one digest item: trimmed title,
/// optionally followed by a distinct non-empty summary, truncated to 1,200 chars.
pub fn build_analysis_text(item: &ItemRecord) -> String {
    let title = item.title.trim();
    let mut text = title.to_string();
    if let Some(summary) = item
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !summary.eq_ignore_ascii_case(title) {
            text.push_str(". ");
            text.push_str(summary);
        }
    }
    if text.chars().count() > MAX_ANALYSIS_CHARS {
        text = text.chars().take(MAX_ANALYSIS_CHARS).collect();
    }
    text
}

/// Lowercase hex SHA-256 of `text`, used as the per-item cache content key.
pub fn compute_content_hash(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lowercase hex SHA-256 over canonical JSON of the analysis schema, used as the
/// per-item cache schema key. Thresholds are quantized to milli-precision so that
/// float noise cannot fragment the cache.
pub fn compute_schema_hash(
    categories: &[String],
    entity_types: &[String],
    multi_label: bool,
    threshold: f32,
    classification_threshold: f32,
) -> String {
    let payload = serde_json::json!({
        "categories": categories,
        "entity_types": entity_types,
        "multi_label": multi_label,
        "threshold_milli": (threshold * 1000.0).round() as i32,
        "cls_threshold_milli": (classification_threshold * 1000.0).round() as i32,
    });
    compute_content_hash(&payload.to_string())
}

/// Most frequent entities across a bucket of items, deduplicated per item so a
/// single item mentioning an entity N times still counts once. Sorted by count
/// DESC then display text ASC, truncated to `max_entities`.
pub fn compute_top_entities(items: &[GroupedDigestItem], max_entities: usize) -> Vec<EntityCount> {
    // (normalized_key, label_lower) -> (distinct item count, surface casing -> frequency)
    let mut stats: HashMap<(String, String), (usize, HashMap<String, usize>)> = HashMap::new();

    for item in items {
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for entity in &item.entities {
            let key = (normalize_key(&entity.text), entity.label.to_lowercase());
            if seen.insert(key.clone()) {
                let entry = stats.entry(key).or_insert_with(|| (0, HashMap::new()));
                entry.0 += 1;
                *entry.1.entry(entity.text.clone()).or_insert(0) += 1;
            }
        }
    }

    let mut result: Vec<EntityCount> = stats
        .into_iter()
        .map(|((_, label), (count, surfaces))| {
            // Most frequent surface casing; ties broken alphabetically.
            let text = surfaces
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(s, _)| s)
                .unwrap_or_default();
            EntityCount { text, label, count }
        })
        .collect();

    result.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.text.cmp(&b.text)));
    result.truncate(max_entities);
    result
}

/// Group items into category buckets. Categories at or above
/// `classification_threshold` are considered; in multi-label mode an item lands
/// in every matching bucket, otherwise only the highest-confidence one. Items
/// with no matching category fall into `"Uncategorized"`. Groups are sorted by
/// item count DESC then label ASC, with `"Uncategorized"` always last.
pub fn group_by_categories(
    items: Vec<GroupedDigestItem>,
    multi_label: bool,
    classification_threshold: f32,
) -> Vec<DigestGroup> {
    let mut buckets: HashMap<String, Vec<GroupedDigestItem>> = HashMap::new();

    for item in items {
        let mut matching: Vec<&ScoredCategory> = item
            .categories
            .iter()
            .filter(|c| c.confidence >= classification_threshold)
            .collect();
        matching.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.label.cmp(&b.label))
        });

        if matching.is_empty() {
            buckets
                .entry("Uncategorized".to_string())
                .or_default()
                .push(item);
        } else if multi_label {
            for cat in &matching {
                buckets
                    .entry(cat.label.clone())
                    .or_default()
                    .push(item.clone());
            }
        } else {
            buckets
                .entry(matching[0].label.clone())
                .or_default()
                .push(item);
        }
    }

    let mut groups: Vec<DigestGroup> = buckets
        .into_iter()
        .map(|(label, items)| DigestGroup {
            item_count: items.len(),
            top_entities: compute_top_entities(&items, 8),
            grouping_basis: "category".to_string(),
            label,
            items,
        })
        .collect();

    groups.sort_by(|a, b| {
        (a.label == "Uncategorized")
            .cmp(&(b.label == "Uncategorized"))
            .then_with(|| b.item_count.cmp(&a.item_count))
            .then_with(|| a.label.cmp(&b.label))
    });

    groups
}

/// Group items by shared entity anchors using a fully deterministic algorithm:
///
/// 1. Empty input yields no groups.
/// 2. Entity keys are `text.trim().to_lowercase()`; keys shorter than 2 chars are ignored.
/// 3. Each item keeps a unique entity map `key -> (best_confidence, label, surface_text)`.
/// 4. `df[key]` counts distinct items containing the key; `display[key]` is the most
///    frequent surface casing (ties broken lexicographically).
/// 5. Eligible anchors: `df >= 2` and `df <= max(n * 0.8, 2.0)`.
/// 6. Label weight is 1.2 for organization/company/product/technology/topic, else 1.0.
/// 7. Each item picks its best eligible anchor maximizing
///    `confidence * weight * (1 + ln(df))`, ties broken by `df DESC, key ASC`;
///    items with no eligible anchor go to `"Other"`.
/// 8. Initial clusters map `anchor_key -> Vec<item_idx>`.
/// 9. Merge pass: clusters are sorted by size DESC then key ASC; a smaller cluster whose
///    item set has Jaccard overlap >= 0.6 with an accepted larger cluster's entity item-set
///    is merged into it, appending its display name (up to 3 names joined by `" / "`).
/// 10. Groups are sorted by item count DESC then label ASC, with `"Other"` always last.
pub fn group_by_entities(items: Vec<GroupedDigestItem>) -> Vec<DigestGroup> {
    let n = items.len();
    if n == 0 {
        return vec![];
    }

    // Steps 2-4: per-item unique entity maps, document frequency, surface casing counts.
    let mut per_item: Vec<HashMap<String, (f32, String, String)>> = Vec::with_capacity(n);
    let mut df: HashMap<String, usize> = HashMap::new();
    let mut surface_counts: HashMap<String, HashMap<String, usize>> = HashMap::new();

    for item in &items {
        let mut item_map: HashMap<String, (f32, String, String)> = HashMap::new();
        for entity in &item.entities {
            let key = normalize_key(&entity.text);
            if key.chars().count() < 2 {
                continue;
            }
            let entry = item_map.entry(key.clone()).or_insert((
                entity.confidence,
                entity.label.clone(),
                entity.text.clone(),
            ));
            if entity.confidence > entry.0 {
                *entry = (entity.confidence, entity.label.clone(), entity.text.clone());
            }
        }

        for (key, (_, _, surface)) in &item_map {
            *df.entry(key.clone()).or_insert(0) += 1;
            *surface_counts
                .entry(key.clone())
                .or_default()
                .entry(surface.clone())
                .or_insert(0) += 1;
        }

        per_item.push(item_map);
    }

    // display[key]: most frequent surface casing, ties broken lexicographically.
    let display: HashMap<String, String> = surface_counts
        .iter()
        .map(|(key, surfaces)| {
            let best = surfaces
                .iter()
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                .map(|(s, _)| s.clone())
                .unwrap_or_default();
            (key.clone(), best)
        })
        .collect();

    // Step 5: eligible anchors.
    let max_df = (n as f64 * 0.8).max(2.0);
    let eligible: HashSet<String> = df
        .iter()
        .filter(|(_, &count)| count >= 2 && (count as f64) <= max_df)
        .map(|(key, _)| key.clone())
        .collect();

    // Steps 6-7: assign each item to its best eligible anchor.
    let mut clusters: HashMap<String, Vec<usize>> = HashMap::new();
    let mut other_items: Vec<usize> = Vec::new();

    for (idx, item_map) in per_item.iter().enumerate() {
        let mut candidates: Vec<(f64, usize, String)> = Vec::new();
        for (key, (confidence, label, _)) in item_map {
            if !eligible.contains(key) {
                continue;
            }
            let df_val = df[key];
            let weight = if matches!(
                label.to_lowercase().as_str(),
                "organization" | "company" | "product" | "technology" | "topic"
            ) {
                1.2
            } else {
                1.0
            };
            let score = *confidence as f64 * weight * (1.0 + (df_val as f64).ln());
            candidates.push((score, df_val, key.clone()));
        }

        // Score DESC, then df DESC, then key ASC.
        candidates.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        match candidates.first() {
            Some((_, _, key)) => {
                clusters.entry(key.clone()).or_default().push(idx);
            }
            None => other_items.push(idx),
        }
    }

    // Step 9: merge pass over clusters sorted by size DESC, key ASC.
    let mut sorted_keys: Vec<String> = clusters.keys().cloned().collect();
    sorted_keys.sort_by(|a, b| {
        clusters[b]
            .len()
            .cmp(&clusters[a].len())
            .then_with(|| a.cmp(b))
    });

    // Precompute each eligible anchor's entity item-set (items containing the anchor).
    let entity_sets: HashMap<String, HashSet<usize>> = eligible
        .iter()
        .map(|key| {
            let set: HashSet<usize> = (0..n).filter(|&i| per_item[i].contains_key(key)).collect();
            (key.clone(), set)
        })
        .collect();

    // Accepted clusters: (anchor_key, display-name parts, item indices).
    let mut accepted: Vec<(String, Vec<String>, Vec<usize>)> = Vec::new();

    for key in &sorted_keys {
        let cluster_items = &clusters[key];
        let display_name = display.get(key).cloned().unwrap_or_else(|| key.clone());
        let Some(candidate_entity_set) = entity_sets.get(key) else {
            continue;
        };

        let mut merged = false;
        for (accepted_key, label_parts, accepted_items) in &mut accepted {
            let Some(accepted_entity_set) = entity_sets.get(accepted_key) else {
                continue;
            };
            let intersection = candidate_entity_set
                .intersection(accepted_entity_set)
                .count();
            let union = candidate_entity_set.union(accepted_entity_set).count();
            let jaccard = if union == 0 {
                0.0
            } else {
                intersection as f64 / union as f64
            };

            if jaccard >= 0.6 {
                accepted_items.extend(cluster_items.iter().copied());
                if label_parts.len() < 3 && !label_parts.contains(&display_name) {
                    label_parts.push(display_name.clone());
                }
                merged = true;
                break;
            }
        }

        if !merged {
            accepted.push((key.clone(), vec![display_name], cluster_items.clone()));
        }
    }

    // Step 10: build groups, folding any post-merge singleton clusters into "Other".
    let mut groups: Vec<DigestGroup> = Vec::new();

    for (_anchor_key, label_parts, mut item_indices) in accepted {
        if item_indices.len() < 2 {
            other_items.extend(item_indices);
            continue;
        }
        item_indices.sort_unstable();
        let bucket: Vec<GroupedDigestItem> =
            item_indices.iter().map(|&i| items[i].clone()).collect();
        groups.push(DigestGroup {
            item_count: bucket.len(),
            top_entities: compute_top_entities(&bucket, 8),
            grouping_basis: "entity".to_string(),
            label: label_parts.join(" / "),
            items: bucket,
        });
    }

    if !other_items.is_empty() {
        other_items.sort_unstable();
        let bucket: Vec<GroupedDigestItem> =
            other_items.iter().map(|&i| items[i].clone()).collect();
        groups.push(DigestGroup {
            item_count: bucket.len(),
            top_entities: compute_top_entities(&bucket, 8),
            grouping_basis: "entity".to_string(),
            label: "Other".to_string(),
            items: bucket,
        });
    }

    groups.sort_by(|a, b| {
        (a.label == "Other")
            .cmp(&(b.label == "Other"))
            .then_with(|| b.item_count.cmp(&a.item_count))
            .then_with(|| a.label.cmp(&b.label))
    });

    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn make_item(id: i64, title: &str, summary: Option<&str>) -> ItemRecord {
        ItemRecord {
            id,
            feed_id: 1,
            guid: format!("guid-{id}"),
            title: title.to_string(),
            link: None,
            author: None,
            summary: summary.map(str::to_string),
            content_text: None,
            published_at: None,
            published_at_iso: None,
            audio_url: None,
            audio_mime: None,
            duration_secs: None,
            chapters_url: None,
            transcripts: vec![],
            persons: vec![],
            season: None,
            episode_number: None,
            cached_at: 0,
        }
    }

    fn make_grouped_item(
        id: i64,
        title: &str,
        categories: &[(&str, f32)],
        entities: &[(&str, &str, f32)],
    ) -> GroupedDigestItem {
        GroupedDigestItem {
            feed_id: 1,
            feed_title: "Test Feed".to_string(),
            feed_tags: vec![],
            item: make_item(id, title, None),
            categories: categories
                .iter()
                .map(|(label, confidence)| ScoredCategory {
                    label: (*label).to_string(),
                    confidence: *confidence,
                })
                .collect(),
            entities: entities
                .iter()
                .map(|(text, label, confidence)| ExtractedEntity {
                    text: (*text).to_string(),
                    label: (*label).to_string(),
                    confidence: *confidence,
                })
                .collect(),
        }
    }

    #[test]
    fn schema_hash_is_stable_for_identical_inputs() {
        let categories = vec!["AI & Hardware".to_string(), "Security".to_string()];
        let entity_types = vec!["organization".to_string(), "product".to_string()];
        let h1 = compute_schema_hash(&categories, &entity_types, false, 0.45, 0.35);
        let h2 = compute_schema_hash(&categories, &entity_types, false, 0.45, 0.35);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
        assert!(h1
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn schema_hash_changes_with_categories_and_thresholds() {
        let entity_types = vec!["organization".to_string()];
        let base = compute_schema_hash(&["AI".to_string()], &entity_types, false, 0.45, 0.35);

        let different_label =
            compute_schema_hash(&["Security".to_string()], &entity_types, false, 0.45, 0.35);
        assert_ne!(
            base, different_label,
            "category label change must change hash"
        );

        let different_threshold =
            compute_schema_hash(&["AI".to_string()], &entity_types, false, 0.46, 0.35);
        assert_ne!(
            base, different_threshold,
            "threshold change must change hash"
        );

        let different_cls_threshold =
            compute_schema_hash(&["AI".to_string()], &entity_types, false, 0.45, 0.36);
        assert_ne!(
            base, different_cls_threshold,
            "classification threshold change must change hash"
        );

        let different_multi_label =
            compute_schema_hash(&["AI".to_string()], &entity_types, true, 0.45, 0.35);
        assert_ne!(
            base, different_multi_label,
            "multi_label change must change hash"
        );

        let different_entity_types = compute_schema_hash(
            &["AI".to_string()],
            &["person".to_string()],
            false,
            0.45,
            0.35,
        );
        assert_ne!(
            base, different_entity_types,
            "entity_types change must change hash"
        );
    }

    #[test]
    fn schema_hash_quantizes_sub_milli_threshold_noise() {
        // 0.45 and 0.4500001 both quantize to 450 milli, so hashes must match.
        let categories = vec!["AI".to_string()];
        let entity_types = vec!["organization".to_string()];
        let h1 = compute_schema_hash(&categories, &entity_types, false, 0.45, 0.35);
        let h2 = compute_schema_hash(&categories, &entity_types, false, 0.4500001, 0.35);
        assert_eq!(h1, h2);
    }

    #[test]
    fn build_analysis_text_uses_title_only_when_no_summary() {
        let item = make_item(1, "  Rust 1.100 released  ", None);
        assert_eq!(build_analysis_text(&item), "Rust 1.100 released");
    }

    #[test]
    fn build_analysis_text_appends_distinct_summary() {
        let item = make_item(1, "Title here", Some("Summary text"));
        assert_eq!(build_analysis_text(&item), "Title here. Summary text");
    }

    #[test]
    fn build_analysis_text_skips_summary_equal_to_title() {
        let item = make_item(1, "Hello World", Some("  hello world  "));
        assert_eq!(build_analysis_text(&item), "Hello World");
    }

    #[test]
    fn build_analysis_text_truncates_to_1200_chars() {
        let long_title = "a".repeat(2_000);
        let item = make_item(1, &long_title, None);
        let text = build_analysis_text(&item);
        assert_eq!(text.chars().count(), 1_200);
    }

    #[test]
    fn content_hash_is_lowercase_hex_sha256() {
        // Known SHA-256 of the empty string.
        assert_eq!(
            compute_content_hash(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            compute_content_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn top_entities_dedups_within_a_single_item() {
        // One item mentions "NVIDIA" three times: it must count once.
        let item = make_grouped_item(
            1,
            "NVIDIA news",
            &[],
            &[
                ("NVIDIA", "organization", 0.9),
                ("NVIDIA", "organization", 0.8),
                ("nvidia", "organization", 0.7),
            ],
        );
        let top = compute_top_entities(&[item], 8);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].count, 1);
        assert_eq!(top[0].label, "organization");
    }

    #[test]
    fn top_entities_aggregates_across_items_and_sorts() {
        let items = vec![
            make_grouped_item(1, "a", &[], &[("NVIDIA", "organization", 0.9)]),
            make_grouped_item(2, "b", &[], &[("NVIDIA", "organization", 0.9)]),
            make_grouped_item(
                3,
                "c",
                &[],
                &[("NVIDIA", "organization", 0.9), ("Rust", "technology", 0.8)],
            ),
            make_grouped_item(4, "d", &[], &[("Rust", "technology", 0.8)]),
        ];
        let top = compute_top_entities(&items, 8);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].text, "NVIDIA");
        assert_eq!(top[0].count, 3);
        assert_eq!(top[1].text, "Rust");
        assert_eq!(top[1].count, 2);
    }

    #[test]
    fn top_entities_respects_max_entities() {
        let items: Vec<GroupedDigestItem> = (0..10)
            .map(|i| {
                make_grouped_item(
                    i,
                    "x",
                    &[],
                    &[(&format!("ent{i}"), "organization", 0.9 - i as f32 * 0.01)],
                )
            })
            .collect();
        let top = compute_top_entities(&items, 3);
        assert_eq!(top.len(), 3);
    }

    #[test]
    fn group_by_categories_single_label_picks_highest_confidence() {
        let items = vec![make_grouped_item(
            1,
            "title",
            &[("AI", 0.9), ("Security", 0.5)],
            &[],
        )];
        let groups = group_by_categories(items, false, 0.35);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "AI");
        assert_eq!(groups[0].grouping_basis, "category");
        assert_eq!(groups[0].item_count, 1);
    }

    #[test]
    fn group_by_categories_multi_label_places_item_in_every_bucket() {
        let items = vec![make_grouped_item(
            1,
            "title",
            &[("AI", 0.9), ("Security", 0.5)],
            &[],
        )];
        let groups = group_by_categories(items, true, 0.35);
        assert_eq!(groups.len(), 2);
        let labels: Vec<&str> = groups.iter().map(|g| g.label.as_str()).collect();
        assert!(labels.contains(&"AI"));
        assert!(labels.contains(&"Security"));
    }

    #[test]
    fn group_by_categories_filters_below_threshold() {
        let items = vec![make_grouped_item(
            1,
            "title",
            &[("AI", 0.9), ("Security", 0.2)],
            &[],
        )];
        // threshold 0.35: Security (0.2) is filtered out, only AI matches.
        let groups = group_by_categories(items, false, 0.35);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "AI");
    }

    #[test]
    fn group_by_categories_uncategorized_fallback_and_ordering() {
        let items = vec![
            make_grouped_item(1, "a", &[("AI", 0.9)], &[]),
            make_grouped_item(2, "b", &[("AI", 0.9)], &[]),
            make_grouped_item(3, "c", &[("AI", 0.9)], &[]),
            make_grouped_item(4, "d", &[("Security", 0.9)], &[]),
            make_grouped_item(5, "e", &[], &[]), // no categories -> Uncategorized
        ];
        let groups = group_by_categories(items, false, 0.35);
        // AI (3 items) first, Security (1 item) second, Uncategorized last.
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].label, "AI");
        assert_eq!(groups[0].item_count, 3);
        assert_eq!(groups[1].label, "Security");
        assert_eq!(groups[2].label, "Uncategorized");
        assert_eq!(groups[2].item_count, 1);
    }

    #[test]
    fn group_by_categories_includes_top_entities_per_bucket() {
        let items = vec![make_grouped_item(
            1,
            "a",
            &[("AI", 0.9)],
            &[("NVIDIA", "organization", 0.9)],
        )];
        let groups = group_by_categories(items, false, 0.35);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].top_entities.len(), 1);
        assert_eq!(groups[0].top_entities[0].text, "NVIDIA");
    }

    #[test]
    fn group_by_entities_empty_input_returns_no_groups() {
        assert!(group_by_entities(vec![]).is_empty());
    }

    #[test]
    fn group_by_entities_clusters_shared_entity() {
        let items = vec![
            make_grouped_item(
                1,
                "NVIDIA unveils GB10",
                &[],
                &[("NVIDIA", "organization", 0.95)],
            ),
            make_grouped_item(
                2,
                "NVIDIA stock rises",
                &[],
                &[("NVIDIA", "organization", 0.9)],
            ),
            make_grouped_item(
                3,
                "Rust 1.100 released",
                &[],
                &[("Rust", "technology", 0.9)],
            ),
        ];
        let groups = group_by_entities(items);
        // "NVIDIA" cluster (2 items) first, singleton "Rust" -> "Other" last.
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].label, "NVIDIA");
        assert_eq!(groups[0].grouping_basis, "entity");
        assert_eq!(groups[0].item_count, 2);
        assert_eq!(groups[1].label, "Other");
        assert_eq!(groups[1].item_count, 1);
    }

    #[test]
    fn group_by_entities_singleton_goes_to_other() {
        let items = vec![make_grouped_item(
            1,
            "unique story",
            &[],
            &[("Unique", "organization", 0.9)],
        )];
        let groups = group_by_entities(items);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "Other");
    }

    #[test]
    fn group_by_entities_items_without_entities_go_to_other() {
        let items = vec![
            make_grouped_item(1, "no entities a", &[], &[]),
            make_grouped_item(2, "no entities b", &[], &[]),
        ];
        let groups = group_by_entities(items);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "Other");
        assert_eq!(groups[0].item_count, 2);
    }

    #[test]
    fn group_by_entities_ignores_single_char_entity_keys() {
        // "a" and "b" are < 2 chars and must be ignored, leaving no eligible anchors.
        let items = vec![
            make_grouped_item(1, "x", &[], &[("a", "organization", 0.9)]),
            make_grouped_item(2, "y", &[], &[("b", "organization", 0.9)]),
        ];
        let groups = group_by_entities(items);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "Other");
    }

    #[test]
    fn group_by_entities_tie_breaks_by_key_ascending() {
        // "aa" and "bb" tie on score and df; the smaller key ("aa") must win.
        let items = vec![
            make_grouped_item(
                1,
                "x",
                &[],
                &[("aa", "organization", 0.9), ("bb", "organization", 0.9)],
            ),
            make_grouped_item(
                2,
                "y",
                &[],
                &[("aa", "organization", 0.9), ("bb", "organization", 0.9)],
            ),
        ];
        let groups = group_by_entities(items);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "aa");
        assert_eq!(groups[0].item_count, 2);
    }

    #[test]
    fn group_by_entities_excludes_ubiquitous_anchor_beyond_80_percent() {
        // 10 items, "common" appears in 9 (df=9 > max(10*0.8, 2.0)=8.0) -> not eligible.
        // "rare" appears in 2 -> eligible, so those 2 cluster and the rest go to Other.
        let mut items: Vec<GroupedDigestItem> = Vec::new();
        for i in 0..10 {
            let mut entities = vec![("common", "organization", 0.9)];
            if i < 2 {
                entities.push(("rare", "organization", 0.9));
            }
            items.push(make_grouped_item(i, "x", &[], &entities));
        }
        let groups = group_by_entities(items);
        let labels: Vec<&str> = groups.iter().map(|g| g.label.as_str()).collect();
        assert!(
            labels.contains(&"rare"),
            "eligible 'rare' anchor must cluster, got {labels:?}"
        );
        assert!(labels.contains(&"Other"));
        assert!(
            !labels.contains(&"common"),
            "ubiquitous 'common' must not be an anchor"
        );
    }

    #[test]
    fn group_by_entities_merges_cooccurring_anchors_via_jaccard() {
        let items = vec![
            make_grouped_item(
                1,
                "NVIDIA unveils GB10",
                &[],
                &[("NVIDIA", "organization", 0.95), ("GB10", "product", 0.85)],
            ),
            make_grouped_item(
                2,
                "NVIDIA GB10 benchmarks",
                &[],
                &[("NVIDIA", "organization", 0.95), ("GB10", "product", 0.85)],
            ),
            make_grouped_item(
                3,
                "GB10 thermal review",
                &[],
                &[("GB10", "product", 0.95), ("NVIDIA", "organization", 0.60)],
            ),
            make_grouped_item(
                4,
                "GB10 power draw",
                &[],
                &[("GB10", "product", 0.95), ("NVIDIA", "organization", 0.60)],
            ),
            make_grouped_item(5, "Rust news", &[], &[("Rust", "technology", 0.9)]),
        ];
        let groups = group_by_entities(items);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].item_count, 4);
        assert!(groups[0].label.contains(" / "));
        assert!(groups[0].label.contains("NVIDIA"));
        assert!(groups[0].label.contains("GB10"));
        assert_eq!(groups[1].label, "Other");
        assert_eq!(groups[1].item_count, 1);
    }

    #[test]
    fn group_by_entities_folds_post_assignment_singleton_into_other() {
        let items = vec![
            make_grouped_item(
                1,
                "Apple supply chain",
                &[],
                &[
                    ("Apple", "organization", 0.95),
                    ("Foxconn", "organization", 0.50),
                ],
            ),
            make_grouped_item(2, "Apple earnings", &[], &[("Apple", "organization", 0.95)]),
            make_grouped_item(
                3,
                "Foxconn factory",
                &[],
                &[("Foxconn", "organization", 0.95)],
            ),
            make_grouped_item(4, "Rust release", &[], &[("Rust", "technology", 0.95)]),
        ];
        let groups = group_by_entities(items);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].label, "Apple");
        assert_eq!(groups[0].item_count, 2);
        assert_eq!(groups[1].label, "Other");
        assert_eq!(groups[1].item_count, 2);
    }

    #[tokio::test]
    async fn http_enricher_analyze_success_parses_response() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/analyze"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "fastino/gliner2.5-multi-v1",
                "device": "cpu",
                "duration_ms": 42,
                "results": [
                    {
                        "categories": [{"label": "AI", "confidence": 0.94}],
                        "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.98}]
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let enricher = HttpGlinerEnricher::new(server.uri(), None, 5).unwrap();
        let req = AnalyzeRequest {
            texts: vec!["NVIDIA unveils GB10".to_string()],
            categories: vec!["AI".to_string()],
            multi_label: false,
            entity_types: vec!["organization".to_string()],
            threshold: 0.45,
            classification_threshold: 0.35,
        };
        let resp = enricher.analyze(&req).await.unwrap();
        assert_eq!(resp.model, "fastino/gliner2.5-multi-v1");
        assert_eq!(resp.duration_ms, 42);
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].categories[0].label, "AI");
        assert_eq!(resp.results[0].entities[0].text, "NVIDIA");
    }

    #[tokio::test]
    async fn http_enricher_sends_bearer_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/analyze"))
            .and(header("Authorization", "Bearer secret-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "m", "device": "cpu", "duration_ms": 1, "results": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let enricher =
            HttpGlinerEnricher::new(server.uri(), Some("secret-token".to_string()), 5).unwrap();
        let req = AnalyzeRequest {
            texts: vec!["t".to_string()],
            categories: vec![],
            multi_label: false,
            entity_types: vec!["organization".to_string()],
            threshold: 0.45,
            classification_threshold: 0.35,
        };
        enricher.analyze(&req).await.unwrap();
    }

    #[tokio::test]
    async fn http_enricher_maps_500_to_provider_unavailable() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/analyze"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;

        let enricher = HttpGlinerEnricher::new(server.uri(), None, 5).unwrap();
        let req = AnalyzeRequest {
            texts: vec!["t".to_string()],
            categories: vec![],
            multi_label: false,
            entity_types: vec!["organization".to_string()],
            threshold: 0.45,
            classification_threshold: 0.35,
        };
        let err = enricher.analyze(&req).await.unwrap_err();
        assert!(
            matches!(err, SyndicrateError::ProviderUnavailable(_)),
            "expected ProviderUnavailable, got {err:?}"
        );
    }

    #[tokio::test]
    async fn http_enricher_health_parses_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "service": "syndicrate-ner",
                "model": "fastino/gliner2.5-multi-v1",
                "device": "cuda:0",
                "dtype": "f16",
                "batch_size": 16
            })))
            .expect(1)
            .mount(&server)
            .await;

        let enricher = HttpGlinerEnricher::new(server.uri(), None, 5).unwrap();
        let health = enricher.health().await.unwrap();
        assert!(health.ok);
        assert_eq!(health.service, "syndicrate-ner");
        assert_eq!(health.batch_size, 16);
    }

    #[tokio::test]
    async fn http_enricher_strips_trailing_slash_from_base_url() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true, "service": "syndicrate-ner", "model": "m",
                "device": "cpu", "dtype": "f32", "batch_size": 1
            })))
            .expect(1)
            .mount(&server)
            .await;

        // Trailing slash must not produce a double-slash path.
        let enricher = HttpGlinerEnricher::new(format!("{}/", server.uri()), None, 5).unwrap();
        enricher.health().await.unwrap();
    }
}
