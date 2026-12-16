use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, NaiveDate, Utc};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{
    CacheScope, CompleteRequestParams, CompleteResult, CompletionInfo, DiscoverResult,
    GetPromptRequestParams, GetPromptResponse, GetPromptResult, GetSkillRequestParams,
    GetSkillResult, Implementation, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListSkillsResult, ListToolsResult, PaginatedRequestParams,
    ProgressNotificationParam, Prompt, PromptArgument, PromptMessage,
    ReadResourceDirectoryRequestParams, ReadResourceDirectoryResult, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Reference, Resource, ResourceContents,
    ResourceTemplate, Role, ServerCapabilities, ServerConfig, SkillFrontmatter, SkillResource,
    SkillResources,
};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ErrorData, RoleServer, ServerHandler};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::info;

use crate::error::{Result as AppResult, SyndicrateError};
use crate::ner::GroupedDigestResponse;
use crate::service::{
    DigestResponse, PodcastSearchToolResponse, PreviewFeedResponse, ReadFeedResponse,
    SyndicrateService,
};
use crate::skills::SkillRegistry;
use crate::store::{DigestItem, FeedRecord, PurgeSummary, SearchSort, UpdateFeedPatch};
use crate::telemetry::TelemetrySnapshot;

const DEFAULT_DIGEST_SUMMARY_MAX_CHARS: usize = 280;

const SERVER_INSTRUCTIONS: &str = "\
syndicrate is a privacy-preserving RSS, Atom, JSON Feed, and podcast MCP server.
- Use `search_podcasts` to discover podcast feeds (PodcastIndex primary with automatic Apple fallback), `preview_feed` to inspect latest items/liveness without subscribing, and `create_feed` to subscribe.
- Use `create_feed`, `list_feeds`, `get_feed`, `update_feed`, and `delete_feed` to manage subscriptions and tags.
- Use `read_feed` to browse paginated items for a single feed (cache-first with ETag/304 conditional refresh).
- Use `get_digest` for recent updates across all feeds or by tag, and `search_items` for full-text search over cached articles and episodes. `read_feed`, `get_digest`, and `search_items` return `total` and `has_more` for pagination via `offset`.
- Use `group_digest` to classify and group recent digest items by NER sidecar categories or entity-driven story clustering (requires SYNDICRATE_NER_URL). When the user asks for a specific topic (e.g. 'political news', 'AI updates') across many feeds, prefer `group_digest` with 3-6 competing `categories` + `only_categories` (and `include_summary=false`, `include_item_entities=false`, `background_refresh=true`) instead of pulling 100+ mixed items via `get_digest`. Supports SQLite-backed analysis caching.
- Items include RFC3339 UTC `published_at_iso` alongside `published_at`; `since`/`until` accept RFC3339 (with timezone offsets), `YYYY-MM-DD`, Unix seconds, or relative windows (`24h`/`7d`). Set `include_summary=false` for compact headline/link/timestamp listings, and `include_content=true` when full body text is needed.
- Use `purge_cache` for cache maintenance and `get_stats` (or `rss://stats`) for privacy-scrubbed aggregate telemetry.
- Use `load_skill` (omit arguments to list, or pass a skill name or `skill://` URI to read) to load workflow guides for feed management, digests, search, and podcast discovery.";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateFeedArgs {
    /// HTTP or HTTPS URL of the RSS, Atom, JSON Feed, or podcast feed.
    pub url: String,
    /// Optional display title; defaults to the feed's own title when fetched.
    pub title: Option<String>,
    /// Optional tags/categories (e.g. ["tech", "podcasts", "rust"]).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional per-feed cache freshness TTL in seconds (overrides server default).
    pub freshness_ttl_secs: Option<u64>,
    /// Fetch and validate the feed immediately on creation (default: true).
    #[serde(default = "default_true")]
    pub fetch_now: bool,
}

#[derive(Debug, Deserialize, Default, JsonSchema)]
pub struct ListFeedsArgs {
    /// Optional tag filter (case-insensitive).
    pub tag: Option<String>,
    /// Optional feed type filter ("rss", "atom", "json", or "podcast").
    pub feed_type: Option<String>,
    /// Optional case-insensitive substring filter matching feed title or URL.
    pub query: Option<String>,
    /// Include feed description in returned items (default: true). Set false for compact directory listings.
    #[serde(default = "default_true")]
    pub include_description: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FeedIdArgs {
    /// Numeric feed ID returned by `create_feed` or `list_feeds`.
    pub feed_id: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateFeedArgs {
    /// Numeric feed ID to update.
    pub feed_id: i64,
    /// Optional new HTTP/HTTPS feed URL.
    pub url: Option<String>,
    /// Optional new display title.
    pub title: Option<String>,
    /// Optional new description.
    pub description: Option<String>,
    /// Optional feed type ("rss", "atom", "json", "podcast").
    pub feed_type: Option<String>,
    /// Optional replacement list of tags.
    pub tags: Option<Vec<String>>,
    /// Optional per-feed cache freshness TTL in seconds (set to 0 to clear override and use global default).
    pub freshness_ttl_secs: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PreviewFeedArgs {
    /// HTTP or HTTPS URL of the RSS, Atom, JSON Feed, or podcast feed to preview without subscribing.
    pub url: String,
    /// Maximum recent items/episodes to return (default: 10, max: 50).
    #[serde(default = "default_preview_limit")]
    pub limit: usize,
    /// Only return items published on or after this RFC3339 timestamp (supports timezone offsets like "2026-12-09T00:00:00-05:00"), "YYYY-MM-DD" date, Unix epoch seconds, or relative window like "24h" / "7d".
    pub since: Option<String>,
    /// Only return items published on or before this RFC3339 timestamp (supports timezone offsets), "YYYY-MM-DD" date (23:59:59Z), Unix epoch seconds, or relative window.
    pub until: Option<String>,
    /// Include item `summary` text on returned items (default: true). Set to false for compact headline/link/timestamp listings.
    #[serde(default = "default_true")]
    pub include_summary: bool,
    /// Include full article/episode `content_text` on returned items (default: false, returning compact metadata and `summary`).
    #[serde(default)]
    pub include_content: bool,
    /// Include per-item `entities` arrays on returned items (default: true). Set to false for compact payloads that keep group-level `top_entities` while omitting per-item entity lists.
    #[serde(default = "default_true")]
    pub include_item_entities: bool,
    /// Optional subset of `categories` to retain in the returned `groups` (case-insensitive match). Pass 3-6 competing `categories` so the classifier separates topics cleanly, then use `only_categories` to return only the topic(s) you want (dramatically reducing payload size).
    pub only_categories: Option<Vec<String>>,
    /// Include the `Uncategorized` fallback group in category mode (default: true). Set to false to omit items that did not match any category.
    #[serde(default = "default_true")]
    pub include_uncategorized: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFeedArgs {
    /// Numeric feed ID to read.
    pub feed_id: i64,
    /// Maximum items to return (default: 20, max: 200).
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Pagination offset (default: 0).
    #[serde(default)]
    pub offset: usize,
    /// Only return items published on or after this RFC3339 timestamp (supports timezone offsets like "2026-12-09T00:00:00-05:00"), "YYYY-MM-DD" date, Unix epoch seconds, or relative window like "24h" / "7d".
    pub since: Option<String>,
    /// Only return items published on or before this RFC3339 timestamp (supports timezone offsets), "YYYY-MM-DD" date (23:59:59Z), Unix epoch seconds, or relative window.
    pub until: Option<String>,
    /// Bypass freshness TTL and force a network check (default: false).
    #[serde(default)]
    pub force_refresh: bool,
    /// Bypass freshness cache and PodcastIndex to fetch the feed URL directly with conditional ETag/Last-Modified (default: false). Use when checking for a newly published episode before PodcastIndex has crawled it.
    #[serde(default)]
    pub direct: bool,
    /// Include item `summary` text on returned items (default: true). Set to false for compact headline/link/timestamp listings.
    #[serde(default = "default_true")]
    pub include_summary: bool,
    /// Include full article/episode `content_text` on returned items (default: false, returning compact metadata and `summary`).
    #[serde(default)]
    pub include_content: bool,
    /// Include per-item `entities` arrays on returned items (default: true). Set to false for compact payloads that keep group-level `top_entities` while omitting per-item entity lists.
    #[serde(default = "default_true")]
    pub include_item_entities: bool,
    /// Optional subset of `categories` to retain in the returned `groups` (case-insensitive match). Pass 3-6 competing `categories` so the classifier separates topics cleanly, then use `only_categories` to return only the topic(s) you want (dramatically reducing payload size).
    pub only_categories: Option<Vec<String>>,
    /// Include the `Uncategorized` fallback group in category mode (default: true). Set to false to omit items that did not match any category.
    #[serde(default = "default_true")]
    pub include_uncategorized: bool,
}

#[derive(Debug, Deserialize, Default, JsonSchema)]
pub struct DigestArgs {
    /// Optional tag filter (e.g. "tech" or "podcasts").
    pub tag: Option<String>,
    /// Optional feed type filter ("rss", "atom", "json", or "podcast").
    pub feed_type: Option<String>,
    /// Only include items published on or after this RFC3339 timestamp (supports timezone offsets like "2026-12-09T00:00:00-05:00"), "YYYY-MM-DD" date, Unix seconds, or relative window like "24h" / "7d" (default: "7d").
    pub since: Option<String>,
    /// Only include items published on or before this RFC3339 timestamp (supports timezone offsets), "YYYY-MM-DD" date (23:59:59Z), Unix seconds, or relative window.
    pub until: Option<String>,
    /// Maximum items to return (default: 30, max: 200).
    #[serde(default = "default_digest_limit")]
    pub limit: usize,
    /// Pagination offset (default: 0).
    #[serde(default)]
    pub offset: usize,
    /// Refresh stale feeds (past freshness TTL) before building the digest (default: true).
    #[serde(default = "default_true")]
    pub refresh_stale: bool,
    /// When true (with refresh_stale=true), return cached digest items immediately and refresh stale feeds asynchronously in the background (stale-while-revalidate; default: false).
    #[serde(default)]
    pub background_refresh: bool,
    /// Include item `summary` text on returned items (default: true). Set to false for compact headline/link/timestamp listings.
    #[serde(default = "default_true")]
    pub include_summary: bool,
    /// Maximum characters per item summary in digest responses (default: 280; set to 0 for full stored summary up to 1000 chars). Ignored when include_summary=false.
    pub summary_max_chars: Option<usize>,
    /// Include full article/episode `content_text` on returned items (default: false, returning compact metadata and `summary`).
    #[serde(default)]
    pub include_content: bool,
    /// Include per-item `entities` arrays on returned items (default: true). Set to false for compact payloads that keep group-level `top_entities` while omitting per-item entity lists.
    #[serde(default = "default_true")]
    pub include_item_entities: bool,
    /// Optional subset of `categories` to retain in the returned `groups` (case-insensitive match). Pass 3-6 competing `categories` so the classifier separates topics cleanly, then use `only_categories` to return only the topic(s) you want (dramatically reducing payload size).
    pub only_categories: Option<Vec<String>>,
    /// Include the `Uncategorized` fallback group in category mode (default: true). Set to false to omit items that did not match any category.
    #[serde(default = "default_true")]
    pub include_uncategorized: bool,
}

#[derive(Debug, Deserialize, Default, JsonSchema)]
pub struct GroupDigestArgs {
    /// Optional tag filter (e.g. "tech" or "podcasts").
    pub tag: Option<String>,
    /// Optional feed type filter ("rss", "atom", "json", or "podcast").
    pub feed_type: Option<String>,
    /// Only include items published on or after this RFC3339 timestamp (supports timezone offsets), "YYYY-MM-DD" date, Unix seconds, or relative window like "24h" / "7d" (default: "24h").
    pub since: Option<String>,
    /// Only include items published on or before this RFC3339 timestamp (supports timezone offsets), "YYYY-MM-DD" date (23:59:59Z), Unix seconds, or relative window.
    pub until: Option<String>,
    /// Maximum items to return (default: 50, max: 200).
    #[serde(default = "default_group_digest_limit")]
    pub limit: usize,
    /// Pagination offset (default: 0).
    #[serde(default)]
    pub offset: usize,
    /// Zero-shot category labels to classify items into (e.g. ["AI & Hardware", "Security"]). When provided, items are grouped by category. When omitted, entity-driven story clustering is used.
    pub categories: Option<Vec<String>>,
    /// When true, an item can appear in multiple category buckets (default: false).
    #[serde(default)]
    pub multi_label: bool,
    /// Entity types for NER extraction (e.g. ["organization", "product", "technology", "person"]). Defaults to all four when omitted.
    pub entity_types: Option<Vec<String>>,
    /// Minimum entity confidence threshold for extraction (default: 0.45).
    pub threshold: Option<f32>,
    /// Minimum category classification confidence to assign an item to a bucket (default: 0.35).
    pub classification_threshold: Option<f32>,
    /// Refresh stale feeds (past freshness TTL) before building the digest (default: true).
    #[serde(default = "default_true")]
    pub refresh_stale: bool,
    /// When true (with refresh_stale=true), return cached digest items immediately and refresh stale feeds asynchronously in the background (stale-while-revalidate; default: false).
    #[serde(default)]
    pub background_refresh: bool,
    /// Include item `summary` text on returned items (default: true). Set to false for compact headline/link/timestamp listings.
    #[serde(default = "default_true")]
    pub include_summary: bool,
    /// Maximum characters per item summary in digest responses (default: 280; set to 0 for full stored summary up to 1000 chars). Ignored when include_summary=false.
    pub summary_max_chars: Option<usize>,
    /// Include full article/episode `content_text` on returned items (default: false, returning compact metadata and `summary`).
    #[serde(default)]
    pub include_content: bool,
    /// Include per-item `entities` arrays on returned items (default: true). Set to false for compact payloads that keep group-level `top_entities` while omitting per-item entity lists.
    #[serde(default = "default_true")]
    pub include_item_entities: bool,
    /// Optional subset of `categories` to retain in the returned `groups` (case-insensitive match). Pass 3-6 competing `categories` so the classifier separates topics cleanly, then use `only_categories` to return only the topic(s) you want (dramatically reducing payload size).
    pub only_categories: Option<Vec<String>>,
    /// Include the `Uncategorized` fallback group in category mode (default: true). Set to false to omit items that did not match any category.
    #[serde(default = "default_true")]
    pub include_uncategorized: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchItemsArgs {
    /// Full-text keyword query across cached article/episode titles, summaries, content, and authors.
    pub query: String,
    /// Optional numeric feed ID filter.
    pub feed_id: Option<i64>,
    /// Optional tag filter.
    pub tag: Option<String>,
    /// Optional feed type filter ("rss", "atom", "json", or "podcast").
    pub feed_type: Option<String>,
    /// Sort order: "relevance" (default, BM25 then newest) or "newest" (published/cached timestamp descending).
    pub sort: Option<String>,
    /// Optional lower bound timestamp (RFC3339 with optional timezone offset, "YYYY-MM-DD", Unix seconds, or relative like "7d").
    pub since: Option<String>,
    /// Optional upper bound timestamp (RFC3339 with optional timezone offset, "YYYY-MM-DD" at 23:59:59Z, Unix seconds, or relative).
    pub until: Option<String>,
    /// Maximum matches to return (default: 20, max: 200).
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Pagination offset (default: 0).
    #[serde(default)]
    pub offset: usize,
    /// Include item `summary` text on returned items (default: true). Set to false for compact headline/link/timestamp listings.
    #[serde(default = "default_true")]
    pub include_summary: bool,
    /// Include full article/episode `content_text` on returned items (default: false, returning compact metadata and `summary`; FTS5 still searches full `content_text`).
    #[serde(default)]
    pub include_content: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchPodcastsArgs {
    /// Podcast title, topic, or host to search for.
    pub query: String,
    /// Maximum results to return (default: 10, max: 50).
    #[serde(default = "default_podcast_limit")]
    pub max_results: usize,
    /// Bypass local search cache and query PodcastIndex (with Apple fallback) directly (default: false).
    #[serde(default)]
    pub force_refresh: bool,
}

#[derive(Debug, Deserialize, Default, JsonSchema)]
pub struct PurgeCacheArgs {
    /// When true, clears all cached items, search responses, and per-feed ETag/Last-Modified validators so subsequent fetches repopulate items instead of returning 304 Not Modified (subscriptions are preserved). When false (default), evicts only entries older than the retention window.
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Deserialize, Default, JsonSchema)]
pub struct LoadSkillArgs {
    /// Optional skill name (e.g. "podcast-discovery"), skill URI (e.g. "skill://podcast-discovery/SKILL.md"), or nested skill resource URI. Omit to list all available skills.
    #[serde(alias = "uri")]
    pub skill: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_preview_limit() -> usize {
    10
}

fn default_limit() -> usize {
    20
}

fn default_digest_limit() -> usize {
    30
}

fn default_group_digest_limit() -> usize {
    50
}

fn default_podcast_limit() -> usize {
    10
}

fn truncate_summary(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.chars().count() <= max_chars {
        return text.to_string();
    }
    let limit = max_chars.saturating_sub(1);
    let hard_byte_end = text
        .char_indices()
        .nth(limit)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    let prefix = &text[..hard_byte_end];
    let next_is_ws = text[hard_byte_end..]
        .chars()
        .next()
        .is_some_and(char::is_whitespace);
    let cut_byte_end = if !next_is_ws {
        if let Some(ws_idx) = prefix.rfind(char::is_whitespace) {
            if prefix[..ws_idx].chars().count() >= limit / 2 {
                ws_idx
            } else {
                hard_byte_end
            }
        } else {
            hard_byte_end
        }
    } else {
        hard_byte_end
    };
    let trimmed = text[..cut_byte_end].trim_end();
    format!("{trimmed}…")
}

/// Parse an RFC3339 timestamp (with Z or offset), `YYYY-MM-DD` date (00:00:00Z),
/// Unix seconds integer, or relative duration ("24h", "7d", "30m").
pub fn parse_since(raw: Option<&str>, now: i64) -> AppResult<Option<i64>> {
    parse_bound(raw, now, "since", false)
}

/// Parse an upper-bound timestamp (`YYYY-MM-DD` resolves to 23:59:59Z).
pub fn parse_until(raw: Option<&str>, now: i64) -> AppResult<Option<i64>> {
    parse_bound(raw, now, "until", true)
}

fn parse_bound(
    raw: Option<&str>,
    now: i64,
    field_name: &str,
    end_of_day_for_date: bool,
) -> AppResult<Option<i64>> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };

    if let Ok(secs) = text.parse::<i64>() {
        return Ok(Some(secs));
    }

    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Ok(Some(dt.with_timezone(&Utc).timestamp()));
    }

    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        let dt = if end_of_day_for_date {
            date.and_hms_opt(23, 59, 59)
        } else {
            date.and_hms_opt(0, 0, 0)
        }
        .ok_or_else(|| SyndicrateError::InvalidInput(format!("invalid date '{text}'")))?;
        return Ok(Some(dt.and_utc().timestamp()));
    }

    // Relative shorthand: "<N>m", "<N>h", "<N>d"
    if text.len() >= 2 {
        let (num_part, unit) = text.split_at(text.len() - 1);
        if let Ok(n) = num_part.parse::<i64>() {
            if n >= 0 {
                let delta = match unit.to_ascii_lowercase().as_str() {
                    "m" => Some(n.saturating_mul(60)),
                    "h" => Some(n.saturating_mul(3_600)),
                    "d" => Some(n.saturating_mul(86_400)),
                    _ => None,
                };
                if let Some(d) = delta {
                    return Ok(Some(now.saturating_sub(d)));
                }
            }
        }
    }

    Err(SyndicrateError::InvalidInput(format!(
        "invalid '{field_name}' timestamp '{text}': expected RFC3339, YYYY-MM-DD, Unix seconds, or relative like '24h' / '7d'"
    )))
}

fn validate_time_range(since: Option<i64>, until: Option<i64>) -> AppResult<()> {
    if let (Some(s), Some(u)) = (since, until) {
        if s > u {
            return Err(SyndicrateError::InvalidInput(
                "'since' must not be after 'until'".into(),
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ListFeedsResponse {
    pub count: usize,
    pub feeds: Vec<FeedRecord>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DeleteFeedResponse {
    pub deleted: bool,
    pub feed_id: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SearchItemsResponse {
    pub count: usize,
    pub total: usize,
    pub has_more: bool,
    pub items: Vec<DigestItem>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SkillSummary {
    pub name: String,
    pub uri: String,
    pub description: String,
    pub resources: Vec<SkillResource>,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct LoadSkillResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<SkillSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frontmatter: Option<SkillFrontmatter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<Vec<SkillResource>>,
}

fn skill_resources_vec(resources: SkillResources) -> Vec<SkillResource> {
    match resources {
        SkillResources::Files(files) => files,
        _ => Vec::new(),
    }
}

fn extract_skill_resource_text(result: ReadResourceResult) -> AppResult<(String, Option<String>)> {
    match result.contents.into_iter().next() {
        Some(ResourceContents::TextResourceContents {
            text, mime_type, ..
        }) => Ok((text, mime_type)),
        Some(ResourceContents::BlobResourceContents {
            blob, mime_type, ..
        }) => Ok((blob, mime_type)),
        Some(_) | None => Err(SyndicrateError::NotFound(
            "skill resource content unavailable".into(),
        )),
    }
}

#[derive(Clone)]
pub struct SyndicrateServer {
    service: SyndicrateService,
    skills: Arc<SkillRegistry>,
    tool_router: ToolRouter<Self>,
}

impl SyndicrateServer {
    pub fn new(service: SyndicrateService) -> Self {
        Self::with_skills(service, Arc::new(SkillRegistry::builtin()))
    }

    pub fn with_skills(service: SyndicrateService, skills: Arc<SkillRegistry>) -> Self {
        Self {
            service,
            skills,
            tool_router: Self::tool_router(),
        }
    }

    pub fn service(&self) -> &SyndicrateService {
        &self.service
    }

    pub fn skills(&self) -> &SkillRegistry {
        &self.skills
    }

    async fn tracked<F, Fut, T>(
        &self,
        tool_name: &'static str,
        f: F,
    ) -> std::result::Result<Json<T>, ErrorData>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<T>>,
        T: Serialize + JsonSchema + 'static,
    {
        let start = Instant::now();
        let outcome = f().await;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        self.service
            .telemetry()
            .record_tool_call(tool_name, elapsed_ms, outcome.is_err());
        match outcome {
            Ok(val) => {
                let payload_bytes = serde_json::to_vec(&val)
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
                    .len();
                info!(
                    tool = tool_name,
                    duration_ms = elapsed_ms,
                    payload_bytes,
                    is_error = false,
                    "mcp tool call"
                );
                Ok(Json(val))
            }
            Err(err) => {
                info!(
                    tool = tool_name,
                    duration_ms = elapsed_ms,
                    payload_bytes = 0usize,
                    is_error = true,
                    "mcp tool call"
                );
                Err(err.into())
            }
        }
    }
}

#[tool_router]
impl SyndicrateServer {
    #[tool(
        name = "create_feed",
        title = "Create Feed Subscription",
        description = "Subscribe to an RSS, Atom, JSON Feed, or podcast URL with optional tags and custom freshness TTL. Validates URL against SSRF rules and optionally fetches initial items immediately.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn create_feed(
        &self,
        Parameters(args): Parameters<CreateFeedArgs>,
    ) -> std::result::Result<Json<FeedRecord>, ErrorData> {
        self.tracked("create_feed", || async move {
            self.service
                .create_feed(
                    args.url,
                    args.title,
                    args.tags,
                    args.freshness_ttl_secs,
                    args.fetch_now,
                )
                .await
        })
        .await
    }

    #[tool(
        name = "list_feeds",
        title = "List Subscribed Feeds",
        description = "List subscribed RSS, Atom, JSON, and podcast feeds, optionally filtered by tag, feed_type, or title/URL substring query. Set include_description=false for compact directory listings.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_feeds(
        &self,
        Parameters(args): Parameters<ListFeedsArgs>,
    ) -> std::result::Result<Json<ListFeedsResponse>, ErrorData> {
        self.tracked("list_feeds", || async move {
            let mut feeds = self
                .service
                .list_feeds(args.tag.as_deref(), args.feed_type.as_deref())
                .await?;
            if let Some(q) = args
                .query
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let needle = q.to_lowercase();
                feeds.retain(|f| {
                    f.title.to_lowercase().contains(&needle)
                        || f.url.to_lowercase().contains(&needle)
                });
            }
            if !args.include_description {
                for feed in &mut feeds {
                    feed.description = None;
                }
            }
            Ok(ListFeedsResponse {
                count: feeds.len(),
                feeds,
            })
        })
        .await
    }

    #[tool(
        name = "get_feed",
        title = "Get Feed Details",
        description = "Get full subscription metadata and cache state for a single feed by ID.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_feed(
        &self,
        Parameters(args): Parameters<FeedIdArgs>,
    ) -> std::result::Result<Json<FeedRecord>, ErrorData> {
        self.tracked("get_feed", || async move {
            self.service.get_feed(args.feed_id).await
        })
        .await
    }

    #[tool(
        name = "update_feed",
        title = "Update Feed Subscription",
        description = "Update a subscribed feed's title, URL, description, type, tags, or per-feed freshness TTL.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn update_feed(
        &self,
        Parameters(args): Parameters<UpdateFeedArgs>,
    ) -> std::result::Result<Json<FeedRecord>, ErrorData> {
        self.tracked("update_feed", || async move {
            let ttl_patch = args
                .freshness_ttl_secs
                .map(|v| if v == 0 { None } else { Some(v) });
            self.service
                .update_feed(
                    args.feed_id,
                    UpdateFeedPatch {
                        url: args.url,
                        title: args.title,
                        description: args.description.map(Some),
                        feed_type: args.feed_type,
                        tags: args.tags,
                        freshness_ttl_secs: ttl_patch,
                    },
                )
                .await
        })
        .await
    }

    #[tool(
        name = "delete_feed",
        title = "Delete Feed Subscription",
        description = "Unsubscribe from a feed and remove its cached items and search index entries.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn delete_feed(
        &self,
        Parameters(args): Parameters<FeedIdArgs>,
    ) -> std::result::Result<Json<DeleteFeedResponse>, ErrorData> {
        self.tracked("delete_feed", || async move {
            let deleted = self.service.delete_feed(args.feed_id).await?;
            if !deleted {
                return Err(SyndicrateError::NotFound(format!("feed {}", args.feed_id)));
            }
            Ok(DeleteFeedResponse {
                deleted: true,
                feed_id: args.feed_id,
            })
        })
        .await
    }

    #[tool(
        name = "preview_feed",
        title = "Preview Feed URL",
        description = "Preview an RSS, Atom, JSON Feed, or podcast URL (metadata + latest items/episodes) without subscribing or writing to SQLite. Validates URL against SSRF rules, uses PodcastIndex when indexed (including Podcasting 2.0 metadata) with direct-HTTP fallback, includes RFC3339 published_at_iso timestamps, and omits full content_text by default; set include_content=true to include it or include_summary=false for headline-only output.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn preview_feed(
        &self,
        Parameters(args): Parameters<PreviewFeedArgs>,
    ) -> std::result::Result<Json<PreviewFeedResponse>, ErrorData> {
        self.tracked("preview_feed", || async move {
            let now = Utc::now().timestamp();
            let since = parse_since(args.since.as_deref(), now)?;
            let until = parse_until(args.until.as_deref(), now)?;
            validate_time_range(since, until)?;
            let mut resp = self
                .service
                .preview_feed(&args.url, args.limit, since, until, args.include_content)
                .await?;
            if !args.include_summary {
                for item in &mut resp.items {
                    item.summary = None;
                }
            }
            Ok(resp)
        })
        .await
    }

    #[tool(
        name = "read_feed",
        title = "Read Feed Items",
        description = "Read paginated items/episodes from a subscribed feed. Returns `total` and `has_more` for pagination via `offset`. Prefers local SQLite cache within freshness TTL, uses conditional ETag/Last-Modified (304) when refreshing, includes RFC3339 published_at_iso timestamps, and omits full content_text by default; set direct=true to bypass cache and PodcastIndex and fetch the origin feed URL directly, include_content=true for full text, or include_summary=false for headline-only output.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn read_feed(
        &self,
        Parameters(args): Parameters<ReadFeedArgs>,
    ) -> std::result::Result<Json<ReadFeedResponse>, ErrorData> {
        self.tracked("read_feed", || async move {
            let now = Utc::now().timestamp();
            let since = parse_since(args.since.as_deref(), now)?;
            let until = parse_until(args.until.as_deref(), now)?;
            validate_time_range(since, until)?;
            let mut resp = self
                .service
                .read_feed_with_options(
                    args.feed_id,
                    args.limit,
                    args.offset,
                    since,
                    until,
                    args.force_refresh,
                    args.direct,
                )
                .await?;
            if !args.include_content || !args.include_summary {
                for item in &mut resp.items {
                    if !args.include_content {
                        item.content_text = None;
                    }
                    if !args.include_summary {
                        item.summary = None;
                    }
                }
            }
            Ok(resp)
        })
        .await
    }

    #[tool(
        name = "get_digest",
        title = "Get Feed Digest",
        description = "Build a chronological digest of recent articles and podcast episodes across all feeds or filtered by tag and/or feed_type (default window: last 7d). When the user asks for a specific topic across many feeds (e.g. political news or AI updates), prefer `group_digest` with 3-6 competing `categories` + `only_categories` instead of `get_digest` so the sidecar filters out unrelated items before they hit your context. Returns `total` and `has_more` to signal when more matching items remain via `offset`. Includes RFC3339 published_at_iso timestamps, caps item summaries at 280 chars by default (override via summary_max_chars or set to 0 for full stored summary), and omits full content_text by default for compact payloads; set include_content=true to include it, include_summary=false for headline-only scans, or background_refresh=true for instant stale-while-revalidate responses.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_digest(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(args): Parameters<DigestArgs>,
    ) -> std::result::Result<Json<DigestResponse>, ErrorData> {
        self.tracked("get_digest", || async move {
            let now = Utc::now().timestamp();
            let since_str = args.since.as_deref().unwrap_or("7d");
            let since = parse_since(Some(since_str), now)?;
            let until = parse_until(args.until.as_deref(), now)?;
            validate_time_range(since, until)?;

            let progress_token = context.meta.get_progress_token();
            let peer = context.peer.clone();
            let ct = context.ct.clone();

            let (tx, forwarder) = if let Some(token) = progress_token {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(usize, usize)>();
                let handle = tokio::spawn(async move {
                    while let Some((completed, total)) = rx.recv().await {
                        let param = ProgressNotificationParam::new(token.clone(), completed as f64)
                            .with_total(total as f64)
                            .with_message(format!("Refreshed {completed}/{total} stale feeds"));
                        let _ = peer.notify_progress(param).await;
                    }
                });
                (Some(tx), Some(handle))
            } else {
                (None, None)
            };

            let digest_result = tokio::select! {
                _ = ct.cancelled() => Err(SyndicrateError::Cancelled),
                res = self.service.get_digest_filtered(
                    args.tag.as_deref(),
                    args.feed_type.as_deref(),
                    since,
                    until,
                    args.limit,
                    args.offset,
                    args.refresh_stale,
                    args.background_refresh,
                    tx.clone(),
                ) => res,
            };
            drop(tx);
            if let Some(handle) = forwarder {
                let _ = handle.await;
            }

            let mut digest = digest_result?;
            let max_chars = args
                .summary_max_chars
                .unwrap_or(DEFAULT_DIGEST_SUMMARY_MAX_CHARS);
            if !args.include_content || !args.include_summary || max_chars > 0 {
                for entry in &mut digest.items {
                    if !args.include_content {
                        entry.item.content_text = None;
                    }
                    if !args.include_summary {
                        entry.item.summary = None;
                    } else if max_chars > 0 {
                        if let Some(summary) = entry.item.summary.as_mut() {
                            *summary = truncate_summary(summary, max_chars);
                        }
                    }
                }
            }
            Ok(digest)
        })
        .await
    }

    #[tool(
        name = "group_digest",
        title = "Group & Categorize Feed Digest",
        description = "Build a digest of recent articles and podcast episodes, then group them by NER sidecar categories or entity-driven story clustering. Requires SYNDICRATE_NER_URL to be configured. Returns groups with `label`, `grouping_basis` (category or entity), `item_count`, `top_entities`, and the grouped items. Supports SQLite-backed analysis caching to avoid re-analyzing unchanged content. Set `categories` (always 3-6 competing labels, never a single label alone) for zero-shot classification, or omit for entity clustering. Use `only_categories` to return only a subset of `categories` (server-side topic filtering), and `include_uncategorized=false` to drop unmatched items. Includes RFC3339 published_at_iso timestamps, caps item summaries at 280 chars by default (override via summary_max_chars or set to 0 for full stored summary), and omits full content_text by default for compact payloads; set include_content=true to include it, include_summary=false for headline-only scans, include_item_entities=false to omit per-item entity arrays while keeping group top_entities, or background_refresh=true for instant stale-while-revalidate responses.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn group_digest(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(args): Parameters<GroupDigestArgs>,
    ) -> std::result::Result<Json<GroupedDigestResponse>, ErrorData> {
        self.tracked("group_digest", || async move {
            let now = Utc::now().timestamp();
            let since_str = args.since.as_deref().unwrap_or("24h");
            let since = parse_since(Some(since_str), now)?;
            let until = parse_until(args.until.as_deref(), now)?;
            validate_time_range(since, until)?;

            let ct = context.ct.clone();

            let request = crate::service::GroupDigestRequest {
                tag: args.tag.clone(),
                feed_type: args.feed_type.clone(),
                since,
                until,
                limit: args.limit,
                offset: args.offset,
                categories: args.categories.clone(),
                multi_label: args.multi_label,
                entity_types: args.entity_types.clone(),
                threshold: args.threshold,
                classification_threshold: args.classification_threshold,
                refresh_stale: args.refresh_stale,
                background_refresh: args.background_refresh,
            };

            let result = tokio::select! {
                _ = ct.cancelled() => Err(SyndicrateError::Cancelled),
                res = self.service.group_digest(request) => res,
            };

            let mut resp = result?;
            if !args.include_uncategorized {
                resp.groups.retain(|g| g.label != "Uncategorized");
            }
            if let Some(only) = args.only_categories.as_ref() {
                let keep: std::collections::HashSet<String> = only
                    .iter()
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !keep.is_empty() {
                    resp.groups
                        .retain(|g| keep.contains(&g.label.trim().to_lowercase()));
                }
            }
            let max_chars = args
                .summary_max_chars
                .unwrap_or(DEFAULT_DIGEST_SUMMARY_MAX_CHARS);
            if !args.include_content
                || !args.include_summary
                || !args.include_item_entities
                || max_chars > 0
            {
                for group in &mut resp.groups {
                    for entry in &mut group.items {
                        if !args.include_content {
                            entry.item.content_text = None;
                        }
                        if !args.include_item_entities {
                            entry.entities.clear();
                        }
                        if !args.include_summary {
                            entry.item.summary = None;
                        } else if max_chars > 0 {
                            if let Some(summary) = entry.item.summary.as_mut() {
                                *summary = truncate_summary(summary, max_chars);
                            }
                        }
                    }
                }
            }
            Ok(resp)
        })
        .await
    }

    #[tool(
        name = "search_items",
        title = "Search Cached Items",
        description = "Full-text search (SQLite FTS5) across cached articles and podcast episodes, optionally filtered by feed_id, tag, feed_type, or since/until timestamps, and sorted by \"relevance\" (default) or \"newest\". Returns `count`, `total`, and `has_more` for pagination via `offset`. Includes RFC3339 published_at_iso timestamps and always searches full content_text while omitting it from returned items by default; set include_content=true to include it or include_summary=false for headline-only output.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn search_items(
        &self,
        Parameters(args): Parameters<SearchItemsArgs>,
    ) -> std::result::Result<Json<SearchItemsResponse>, ErrorData> {
        self.tracked("search_items", || async move {
            let now = Utc::now().timestamp();
            let since = parse_since(args.since.as_deref(), now)?;
            let until = parse_until(args.until.as_deref(), now)?;
            validate_time_range(since, until)?;
            let sort = parse_search_sort(args.sort.as_deref())?;
            let (mut items, total) = self
                .service
                .search_items_filtered_with_total(
                    &args.query,
                    args.feed_id,
                    args.tag.as_deref(),
                    args.feed_type.as_deref(),
                    since,
                    until,
                    sort,
                    args.limit,
                    args.offset,
                )
                .await?;
            let has_more = args.offset.saturating_add(items.len()) < total;
            if !args.include_content || !args.include_summary {
                for entry in &mut items {
                    if !args.include_content {
                        entry.item.content_text = None;
                    }
                    if !args.include_summary {
                        entry.item.summary = None;
                    }
                }
            }
            Ok(SearchItemsResponse {
                count: items.len(),
                total,
                has_more,
                items,
            })
        })
        .await
    }

    #[tool(
        name = "search_podcasts",
        title = "Search Podcasts",
        description = "Search for podcasts using PodcastIndex.org API by default, with automatic fallback to Apple iTunes Search API if credentials are absent or PodcastIndex is unavailable. Results are cached locally.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn search_podcasts(
        &self,
        Parameters(args): Parameters<SearchPodcastsArgs>,
    ) -> std::result::Result<Json<PodcastSearchToolResponse>, ErrorData> {
        self.tracked("search_podcasts", || async move {
            self.service
                .search_podcasts(&args.query, args.max_results, args.force_refresh)
                .await
        })
        .await
    }

    #[tool(
        name = "purge_cache",
        title = "Purge Local Cache",
        description = "Evict expired cache entries older than the configured retention window (default 30 days), or when all=true clear all cached items, search responses, and per-feed ETag/Last-Modified validators so subsequent fetches repopulate items instead of returning 304 Not Modified. Never deletes feed subscriptions.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn purge_cache(
        &self,
        Parameters(args): Parameters<PurgeCacheArgs>,
    ) -> std::result::Result<Json<PurgeSummary>, ErrorData> {
        self.tracked("purge_cache", || async move {
            self.service.purge_cache(args.all).await
        })
        .await
    }

    #[tool(
        name = "get_stats",
        title = "Get Telemetry Stats",
        description = "Return privacy-preserving aggregate telemetry (cache hit ratio, 304 savings, provider breakdown, tool latencies, store counts) with zero URLs, titles, queries, or secrets.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_stats(&self) -> std::result::Result<Json<TelemetrySnapshot>, ErrorData> {
        self.tracked("get_stats", || async move { self.service.stats().await })
            .await
    }

    #[tool(
        name = "load_skill",
        title = "Load Workflow Skill",
        description = "List available syndicrate workflow skills (when called with no arguments) or load a skill's full Markdown instructions and resource manifest by short name (e.g. \"podcast-discovery\") or skill:// URI. Read-only bridge over the MCP Skills extension for tool-only clients.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn load_skill(
        &self,
        Parameters(args): Parameters<LoadSkillArgs>,
    ) -> std::result::Result<Json<LoadSkillResponse>, ErrorData> {
        self.tracked("load_skill", || async move {
            let target = args
                .skill
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let Some(target) = target else {
                let listed = self.skills.list_skills();
                let skills: Vec<SkillSummary> = listed
                    .skills
                    .into_iter()
                    .map(|s| SkillSummary {
                        name: s.frontmatter.name,
                        uri: s.uri,
                        description: s.frontmatter.description,
                        resources: skill_resources_vec(s.resources),
                    })
                    .collect();
                return Ok(LoadSkillResponse {
                    count: Some(skills.len()),
                    skills: Some(skills),
                    ..Default::default()
                });
            };

            if target.starts_with("skill://") {
                if let Ok(got) = self.skills.get_skill(target) {
                    let res = self.skills.read_resource(&got.skill.uri).ok_or_else(|| {
                        SyndicrateError::NotFound(format!("skill resource '{}'", got.skill.uri))
                    })?;
                    let (content, _mime) = extract_skill_resource_text(res)?;
                    return Ok(LoadSkillResponse {
                        name: Some(got.skill.frontmatter.name.clone()),
                        uri: Some(got.skill.uri),
                        frontmatter: Some(got.skill.frontmatter),
                        content: Some(content),
                        resources: Some(skill_resources_vec(got.skill.resources)),
                        ..Default::default()
                    });
                }

                if let Some(res) = self.skills.read_resource(target) {
                    let (content, mime_type) = extract_skill_resource_text(res)?;
                    return Ok(LoadSkillResponse {
                        uri: Some(target.to_string()),
                        mime_type,
                        content: Some(content),
                        ..Default::default()
                    });
                }

                return Err(SyndicrateError::NotFound(format!(
                    "skill '{target}' (call load_skill with no arguments to list available skills)"
                )));
            }

            let listed = self.skills.list_skills();
            let skill = listed
                .skills
                .into_iter()
                .find(|s| s.name() == target)
                .ok_or_else(|| {
                    SyndicrateError::NotFound(format!(
                        "skill '{target}' (call load_skill with no arguments to list available skills)"
                    ))
                })?;

            let res = self.skills.read_resource(&skill.uri).ok_or_else(|| {
                SyndicrateError::NotFound(format!("skill resource '{}'", skill.uri))
            })?;
            let (content, _mime) = extract_skill_resource_text(res)?;

            Ok(LoadSkillResponse {
                name: Some(skill.frontmatter.name.clone()),
                uri: Some(skill.uri),
                frontmatter: Some(skill.frontmatter),
                content: Some(content),
                resources: Some(skill_resources_vec(skill.resources)),
                ..Default::default()
            })
        })
        .await
    }
}

#[tool_handler(name = "syndicrate", version = "0.1.0-alpha.1", router = self.tool_router)]
impl ServerHandler for SyndicrateServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts()
            .enable_completions()
            .enable_skills_with_directory_read()
            .build();
        let server_info = Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
            .with_title("syndicrate")
            .with_description(env!("CARGO_PKG_DESCRIPTION"));
        let mut config = ServerConfig::new(capabilities).with_server_info(server_info);
        config.instructions = Some(SERVER_INSTRUCTIONS.to_string());
        config
    }

    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<DiscoverResult, ErrorData> {
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_ttl_ms(3_600_000)
        .with_cache_scope(CacheScope::Public))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        let mut tools = self.tool_router.list_all();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(ListToolsResult::with_all_items(tools)
            .with_ttl_ms(300_000)
            .with_cache_scope(CacheScope::Public))
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListSkillsResult, ErrorData> {
        Ok(self.skills.list_skills())
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetSkillResult, ErrorData> {
        self.skills.get_skill(&request.uri)
    }

    async fn read_resource_directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceDirectoryResult, ErrorData> {
        self.skills.read_resource_directory(&request.uri)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, ErrorData> {
        let mut resources = vec![
            Resource::new("rss://feeds", "feeds")
                .with_title("Subscribed Feeds")
                .with_description("All subscribed RSS, Atom, JSON, and podcast feeds with tags")
                .with_mime_type("application/json"),
            Resource::new("rss://stats", "stats")
                .with_title("Privacy-Preserving Telemetry")
                .with_description("Aggregate operational metrics with zero PII")
                .with_mime_type("application/json"),
        ];

        if let Ok(feeds) = self.service.list_feeds(None, None).await {
            for feed in feeds {
                resources.push(
                    Resource::new(
                        format!("rss://feeds/{}/items", feed.id),
                        format!("feed-{}-items", feed.id),
                    )
                    .with_title(format!("{} (items)", feed.title))
                    .with_description("Cached recent items for this feed")
                    .with_mime_type("application/json"),
                );
            }
        }

        resources.extend(self.skills.resources());

        Ok(ListResourcesResult::with_all_items(resources)
            .with_ttl_ms(60_000)
            .with_cache_scope(CacheScope::Private))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, ErrorData> {
        let templates = vec![
            ResourceTemplate::new("rss://feeds/{id}/items", "feed-items")
                .with_title("Feed Items")
                .with_description("Recent cached items/episodes for feed {id}")
                .with_mime_type("application/json"),
        ];
        Ok(ListResourceTemplatesResult::with_all_items(templates)
            .with_ttl_ms(300_000)
            .with_cache_scope(CacheScope::Public))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, ErrorData> {
        let uri = request.uri.as_str();

        if uri.starts_with("skill://") {
            let result = self
                .skills
                .read_resource(uri)
                .ok_or_else(|| {
                    ErrorData::resource_not_found(
                        format!("unknown skill resource URI '{uri}'"),
                        None,
                    )
                })?
                .with_ttl_ms(300_000)
                .with_cache_scope(CacheScope::Public);
            return Ok(ReadResourceResponse::Complete(result));
        }

        let payload = if uri == "rss://feeds" {
            let feeds = self.service.list_feeds(None, None).await?;
            serde_json::to_string(&json!({ "count": feeds.len(), "feeds": feeds }))
        } else if uri == "rss://stats" {
            let stats = self.service.stats().await?;
            serde_json::to_string(&stats)
        } else if let Some(rest) = uri
            .strip_prefix("rss://feeds/")
            .and_then(|s| s.strip_suffix("/items"))
        {
            let feed_id: i64 = rest.parse().map_err(|_| {
                ErrorData::invalid_params(format!("invalid feed id in URI '{uri}'"), None)
            })?;
            let resp = self
                .service
                .read_feed(feed_id, 25, 0, None, None, false)
                .await?;
            serde_json::to_string(&resp)
        } else {
            return Err(ErrorData::resource_not_found(
                format!("unknown resource URI '{uri}'"),
                None,
            ));
        }
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

        let content =
            ResourceContents::text(payload, request.uri).with_mime_type("application/json");
        Ok(ReadResourceResponse::Complete(
            ReadResourceResult::new(vec![content])
                .with_ttl_ms(0)
                .with_cache_scope(CacheScope::Private),
        ))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListPromptsResult, ErrorData> {
        let prompts = vec![
            Prompt::new(
                "daily-briefing",
                Some("Summarize recent articles and podcast episodes across your subscriptions"),
                Some(vec![
                    PromptArgument::new("tag")
                        .with_description("Optional subscription tag to filter by")
                        .with_required(false),
                    PromptArgument::new("since")
                        .with_description("Optional time window (e.g. 24h, 48h, 7d, 14d, 30d)")
                        .with_required(false),
                ]),
            )
            .with_title("Daily Feed Briefing"),
            Prompt::new(
                "podcast-roundup",
                Some("Discover podcasts or summarize recent episodes, transcripts, and guests"),
                Some(vec![
                    PromptArgument::new("topic")
                        .with_description("Optional topic to discover new podcasts for")
                        .with_required(false),
                    PromptArgument::new("tag")
                        .with_description("Optional subscription tag to filter episodes by")
                        .with_required(false),
                ]),
            )
            .with_title("Podcast Roundup"),
            Prompt::new(
                "topic-deep-dive",
                Some("Search cached feeds and synthesize a structured briefing on a topic"),
                Some(vec![
                    PromptArgument::new("query")
                        .with_description("Topic or keywords to search for")
                        .with_required(true),
                    PromptArgument::new("tag")
                        .with_description("Optional subscription tag to filter by")
                        .with_required(false),
                    PromptArgument::new("since")
                        .with_description("Optional time window (e.g. 24h, 48h, 7d, 14d, 30d)")
                        .with_required(false),
                ]),
            )
            .with_title("Topic Deep Dive"),
        ];
        Ok(ListPromptsResult::with_all_items(prompts))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetPromptResponse, ErrorData> {
        let args = request.arguments.as_ref();
        let (description, prompt_text) = match request.name.as_str() {
            "daily-briefing" => {
                let tag = prompt_arg(args, "tag");
                let since = prompt_arg(args, "since").unwrap_or_else(|| "24h".to_string());
                let filter_note = match tag {
                    Some(t) => format!("with `tag` = \"{t}\" and `since` = \"{since}\""),
                    None => format!("with `since` = \"{since}\" (across all subscriptions)"),
                };
                let text = format!(
                    "Prepare a concise daily briefing of recent articles and podcast episodes. \
                     Call `get_digest` {filter_note} (summaries are capped at 280 chars by default via \
                     `summary_max_chars`, set to `0` for full summaries, or `include_summary=false` for \
                     headline-only scans). Check `has_more` / `total` in the response and paginate with \
                     `offset` (setting `refresh_stale=false` on follow-up pages) if more items remain in \
                     the window. For topic-based grouping, use `group_digest` with `categories` to \
                     classify items into buckets, or omit `categories` for entity-driven story clustering. \
                     Group key updates by topic or feed, \
                     highlight notable episodes or releases, and use `read_feed` or `search_items` \
                     when you need full item details."
                );
                ("Daily Feed Briefing", text)
            }
            "podcast-roundup" => {
                let topic = prompt_arg(args, "topic");
                let tag = prompt_arg(args, "tag");
                let mut steps = Vec::new();
                if let Some(t) = topic {
                    steps.push(format!(
                        "Use `search_podcasts` to discover podcasts matching \"{t}\" and `preview_feed` to inspect promising candidates."
                    ));
                }
                let digest_scope = match tag {
                    Some(t) => format!("filtered by `tag` = \"{t}\""),
                    None => "across subscribed podcast feeds".to_string(),
                };
                steps.push(format!(
                    "Call `get_digest` ({digest_scope}) and `read_feed` to summarize recent episodes, highlighting transcripts, chapters, and guests."
                ));
                if steps.len() == 1 {
                    steps.push(
                        "Optionally use `search_podcasts` and `preview_feed` if you want to recommend related shows."
                            .to_string(),
                    );
                }
                ("Podcast Roundup", steps.join(" "))
            }
            "topic-deep-dive" => {
                let query = prompt_arg(args, "query").ok_or_else(|| {
                    ErrorData::invalid_params(
                        "missing required argument 'query' for prompt 'topic-deep-dive'",
                        None,
                    )
                })?;
                let tag = prompt_arg(args, "tag");
                let since = prompt_arg(args, "since");
                let mut filters = vec![format!("`query` = \"{query}\"")];
                if let Some(t) = tag {
                    filters.push(format!("`tag` = \"{t}\""));
                }
                if let Some(s) = since {
                    filters.push(format!("`since` = \"{s}\""));
                }
                let text = format!(
                    "Synthesize a structured briefing on \"{query}\". Call `search_items` with {}, \
                     use `get_digest` and `read_feed` for surrounding feed context, and optionally \
                     `search_podcasts` or `preview_feed` for related podcast coverage. Organize the \
                     briefing into key themes, notable sources, and open questions.",
                    filters.join(", ")
                );
                ("Topic Deep Dive", text)
            }
            _ => {
                return Err(ErrorData::invalid_params(
                    format!("unknown prompt '{}'", request.name),
                    None,
                ));
            }
        };

        let result = GetPromptResult::new(vec![PromptMessage::new_text(Role::User, prompt_text)])
            .with_description(description);
        Ok(GetPromptResponse::Complete(result))
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<CompleteResult, ErrorData> {
        let prefix = request.argument.value.as_str();
        let completion = match &request.r#ref {
            Reference::Prompt(p) => match (p.name.as_str(), request.argument.name.as_str()) {
                ("daily-briefing" | "podcast-roundup" | "topic-deep-dive", "tag") => {
                    let prefix_lower = prefix.to_ascii_lowercase();
                    let tags = self.service.list_tags().await?;
                    let matches: Vec<String> = tags
                        .into_iter()
                        .filter(|t| t.to_ascii_lowercase().starts_with(&prefix_lower))
                        .collect();
                    build_completion_info(matches)?
                }
                ("daily-briefing" | "topic-deep-dive", "since") => {
                    const SINCE_PRESETS: [&str; 5] = ["24h", "48h", "7d", "14d", "30d"];
                    let prefix_lower = prefix.to_ascii_lowercase();
                    let matches: Vec<String> = SINCE_PRESETS
                        .iter()
                        .filter(|preset| preset.to_ascii_lowercase().starts_with(&prefix_lower))
                        .map(|preset| (*preset).to_string())
                        .collect();
                    build_completion_info(matches)?
                }
                _ => CompletionInfo::default(),
            },
            Reference::Resource(r) => {
                if r.uri == "rss://feeds/{id}/items" && request.argument.name == "id" {
                    let feeds = self.service.list_feeds(None, None).await?;
                    let matches: Vec<String> = feeds
                        .into_iter()
                        .map(|f| f.id.to_string())
                        .filter(|id| id.starts_with(prefix))
                        .collect();
                    build_completion_info(matches)?
                } else {
                    CompletionInfo::default()
                }
            }
            _ => CompletionInfo::default(),
        };
        Ok(CompleteResult::new(completion))
    }
}

fn prompt_arg(
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Option<String> {
    arguments
        .and_then(|map| map.get(key))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn build_completion_info(
    mut matches: Vec<String>,
) -> std::result::Result<CompletionInfo, ErrorData> {
    let total = u32::try_from(matches.len()).ok();
    let has_more = matches.len() > CompletionInfo::MAX_VALUES;
    matches.truncate(CompletionInfo::MAX_VALUES);
    CompletionInfo::with_pagination(matches, total, has_more)
        .map_err(|e| ErrorData::internal_error(e, None))
}

fn parse_search_sort(raw: Option<&str>) -> AppResult<SearchSort> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(SearchSort::Relevance);
    };
    match s.to_ascii_lowercase().as_str() {
        "relevance" => Ok(SearchSort::Relevance),
        "newest" => Ok(SearchSort::Newest),
        other => Err(SyndicrateError::InvalidInput(format!(
            "invalid sort {other:?}: expected \"relevance\" or \"newest\""
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_since_and_until_formats() {
        let now = 1_700_000_000i64;
        assert_eq!(parse_since(None, now).unwrap(), None);
        assert_eq!(parse_until(None, now).unwrap(), None);
        assert_eq!(
            parse_since(Some("1699990000"), now).unwrap(),
            Some(1_699_990_000)
        );
        assert_eq!(parse_since(Some("24h"), now).unwrap(), Some(now - 86_400));
        assert_eq!(
            parse_since(Some("7d"), now).unwrap(),
            Some(now - 7 * 86_400)
        );
        assert_eq!(parse_since(Some("30m"), now).unwrap(), Some(now - 1_800));
        assert_eq!(
            parse_since(Some("2026-12-08T00:00:00Z"), now).unwrap(),
            Some(1_796_688_000)
        );
        // Timezone offsets (e.g. EST -05:00 and CET +02:00)
        assert_eq!(
            parse_since(Some("2026-12-09T00:00:00-05:00"), now).unwrap(),
            Some(1_796_792_400)
        );
        assert_eq!(
            parse_until(Some("2026-12-09T02:00:00+02:00"), now).unwrap(),
            Some(1_796_774_400)
        );
        // YYYY-MM-DD resolves to 00:00:00Z for `since` and 23:59:59Z for `until`
        assert_eq!(
            parse_since(Some("2026-12-08"), now).unwrap(),
            Some(1_796_688_000)
        );
        assert_eq!(
            parse_until(Some("2026-12-08"), now).unwrap(),
            Some(1_796_688_000 + 86_399)
        );
        assert!(parse_since(Some("not-a-date"), now).is_err());
        assert!(parse_until(Some("not-a-date"), now).is_err());
        assert!(validate_time_range(Some(100), Some(100)).is_ok());
        assert!(validate_time_range(Some(101), Some(100)).is_err());
    }

    #[test]
    fn parse_search_sort_variants() {
        assert_eq!(parse_search_sort(None).unwrap(), SearchSort::Relevance);
        assert_eq!(parse_search_sort(Some("")).unwrap(), SearchSort::Relevance);
        assert_eq!(
            parse_search_sort(Some("RELEVANCE")).unwrap(),
            SearchSort::Relevance
        );
        assert_eq!(
            parse_search_sort(Some("newest")).unwrap(),
            SearchSort::Newest
        );
        assert!(parse_search_sort(Some("oldest")).is_err());
    }
}
