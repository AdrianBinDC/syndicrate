use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, NaiveDate, Utc};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{
    CacheScope, DiscoverResult, GetSkillRequestParams, GetSkillResult, Implementation,
    ListResourceTemplatesResult, ListResourcesResult, ListSkillsResult, ListToolsResult,
    PaginatedRequestParams, ProgressNotificationParam, ReadResourceDirectoryRequestParams,
    ReadResourceDirectoryResult, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, ServerCapabilities,
    ServerConfig, SkillFrontmatter, SkillResource, SkillResources,
};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ErrorData, RoleServer, ServerHandler};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::info;

use crate::error::{Result as AppResult, SyndicrateError};
use crate::service::{
    DigestResponse, PodcastSearchToolResponse, PreviewFeedResponse, ReadFeedResponse,
    SyndicrateService,
};
use crate::skills::SkillRegistry;
use crate::store::{DigestItem, FeedRecord, PurgeSummary, UpdateFeedPatch};
use crate::telemetry::TelemetrySnapshot;

const SERVER_INSTRUCTIONS: &str = "\
syndicrate is a privacy-preserving RSS, Atom, JSON Feed, and podcast MCP server.
- Use `search_podcasts` to discover podcast feeds (PodcastIndex primary with automatic Apple fallback), `preview_feed` to inspect latest items/liveness without subscribing, and `create_feed` to subscribe.
- Use `create_feed`, `list_feeds`, `get_feed`, `update_feed`, and `delete_feed` to manage subscriptions and tags.
- Use `read_feed` to browse paginated items for a single feed (cache-first with ETag/304 conditional refresh).
- Use `get_digest` for recent updates across all feeds or by tag, and `search_items` for full-text search over cached articles and episodes.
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
    /// Include item `summary` text on returned items (default: true). Set to false for compact headline/link/timestamp listings.
    #[serde(default = "default_true")]
    pub include_summary: bool,
    /// Include full article/episode `content_text` on returned items (default: false, returning compact metadata and `summary`).
    #[serde(default)]
    pub include_content: bool,
}

#[derive(Debug, Deserialize, Default, JsonSchema)]
pub struct DigestArgs {
    /// Optional tag filter (e.g. "tech" or "podcasts").
    pub tag: Option<String>,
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
    /// Include item `summary` text on returned items (default: true). Set to false for compact headline/link/timestamp listings.
    #[serde(default = "default_true")]
    pub include_summary: bool,
    /// Include full article/episode `content_text` on returned items (default: false, returning compact metadata and `summary`).
    #[serde(default)]
    pub include_content: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchItemsArgs {
    /// Full-text keyword query across cached article/episode titles, summaries, content, and authors.
    pub query: String,
    /// Optional numeric feed ID filter.
    pub feed_id: Option<i64>,
    /// Optional tag filter.
    pub tag: Option<String>,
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

fn default_podcast_limit() -> usize {
    10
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
        description = "List subscribed RSS, Atom, JSON, and podcast feeds, optionally filtered by tag or feed_type.",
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
            let feeds = self
                .service
                .list_feeds(args.tag.as_deref(), args.feed_type.as_deref())
                .await?;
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
        description = "Read paginated items/episodes from a subscribed feed. Prefers local SQLite cache within freshness TTL, uses conditional ETag/Last-Modified (304) when refreshing, includes RFC3339 published_at_iso timestamps, and omits full content_text by default; set include_content=true to include it or include_summary=false for headline-only output.",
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
                .read_feed(
                    args.feed_id,
                    args.limit,
                    args.offset,
                    since,
                    until,
                    args.force_refresh,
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
        description = "Build a chronological digest of recent articles and podcast episodes across all feeds or a specific tag (default window: last 7d). Includes RFC3339 published_at_iso timestamps and omits full content_text by default for compact payloads; set include_content=true to include it or include_summary=false for headline-only output.",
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
                res = self.service.get_digest_with_progress(
                    args.tag.as_deref(),
                    since,
                    until,
                    args.limit,
                    args.offset,
                    args.refresh_stale,
                    tx.clone(),
                ) => res,
            };
            drop(tx);
            if let Some(handle) = forwarder {
                let _ = handle.await;
            }

            let mut digest = digest_result?;
            if !args.include_content || !args.include_summary {
                for entry in &mut digest.items {
                    if !args.include_content {
                        entry.item.content_text = None;
                    }
                    if !args.include_summary {
                        entry.item.summary = None;
                    }
                }
            }
            Ok(digest)
        })
        .await
    }

    #[tool(
        name = "search_items",
        title = "Search Cached Items",
        description = "Full-text search (SQLite FTS5) across cached articles and podcast episodes, optionally filtered by feed_id, tag, or since/until timestamps. Includes RFC3339 published_at_iso timestamps and always searches full content_text while omitting it from returned items by default; set include_content=true to include it or include_summary=false for headline-only output.",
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
            let mut items = self
                .service
                .search_items(
                    &args.query,
                    args.feed_id,
                    args.tag.as_deref(),
                    since,
                    until,
                    args.limit,
                    args.offset,
                )
                .await?;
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
}
