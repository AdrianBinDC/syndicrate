use std::time::Instant;

use chrono::{DateTime, Utc};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ListResourceTemplatesResult, ListResourcesResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    Resource, ResourceContents, ResourceTemplate, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ErrorData, RoleServer, ServerHandler};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{Result as AppResult, SyndicrateError};
use crate::service::SyndicrateService;
use crate::store::UpdateFeedPatch;

const SERVER_INSTRUCTIONS: &str = "\
syndicrate is a privacy-preserving RSS, Atom, JSON Feed, and podcast MCP server.
- Use `search_podcasts` to discover podcast feeds (PodcastIndex primary with automatic Apple fallback), `preview_feed` to inspect latest items/liveness without subscribing, and `create_feed` to subscribe.
- Use `create_feed`, `list_feeds`, `get_feed`, `update_feed`, and `delete_feed` to manage subscriptions and tags.
- Use `read_feed` to browse paginated items for a single feed (cache-first with ETag/304 conditional refresh).
- Use `get_digest` for recent updates across all feeds or by tag, and `search_items` for full-text search over cached articles and episodes.
- Use `purge_cache` for cache maintenance and `get_stats` (or `rss://stats`) for privacy-scrubbed aggregate telemetry.";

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
    /// Only return items published on or after this ISO-8601/RFC3339 timestamp, Unix epoch seconds, or relative window like "24h" / "7d".
    pub since: Option<String>,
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
    /// Only return items published on or after this ISO-8601/RFC3339 timestamp, Unix epoch seconds, or relative window like "24h" / "7d".
    pub since: Option<String>,
    /// Bypass freshness TTL and force a network check (default: false).
    #[serde(default)]
    pub force_refresh: bool,
}

#[derive(Debug, Deserialize, Default, JsonSchema)]
pub struct DigestArgs {
    /// Optional tag filter (e.g. "tech" or "podcasts").
    pub tag: Option<String>,
    /// Only include items published on or after this RFC3339 timestamp, Unix seconds, or relative window like "24h" / "7d" (default: "7d").
    pub since: Option<String>,
    /// Maximum items to return (default: 30, max: 200).
    #[serde(default = "default_digest_limit")]
    pub limit: usize,
    /// Pagination offset (default: 0).
    #[serde(default)]
    pub offset: usize,
    /// Refresh stale feeds (past freshness TTL) before building the digest (default: true).
    #[serde(default = "default_true")]
    pub refresh_stale: bool,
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
    /// Optional lower bound timestamp (RFC3339, Unix seconds, or relative like "7d").
    pub since: Option<String>,
    /// Maximum matches to return (default: 20, max: 200).
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Pagination offset (default: 0).
    #[serde(default)]
    pub offset: usize,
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

/// Parse an RFC3339 timestamp, Unix seconds integer, or relative duration ("24h", "7d", "30m").
pub fn parse_since(raw: Option<&str>, now: i64) -> AppResult<Option<i64>> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };

    if let Ok(secs) = text.parse::<i64>() {
        return Ok(Some(secs));
    }

    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Ok(Some(dt.with_timezone(&Utc).timestamp()));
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
        "invalid 'since' timestamp '{text}': expected RFC3339, Unix seconds, or relative like '24h' / '7d'"
    )))
}

fn to_json_tool_result<T: Serialize>(value: &T) -> std::result::Result<CallToolResult, ErrorData> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

#[derive(Clone)]
pub struct SyndicrateServer {
    service: SyndicrateService,
    tool_router: ToolRouter<Self>,
}

impl SyndicrateServer {
    pub fn new(service: SyndicrateService) -> Self {
        Self {
            service,
            tool_router: Self::tool_router(),
        }
    }

    pub fn service(&self) -> &SyndicrateService {
        &self.service
    }

    async fn tracked<F, Fut, T>(
        &self,
        tool_name: &'static str,
        f: F,
    ) -> std::result::Result<CallToolResult, ErrorData>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<T>>,
        T: Serialize,
    {
        let start = Instant::now();
        let outcome = f().await;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        self.service
            .telemetry()
            .record_tool_call(tool_name, elapsed_ms, outcome.is_err());
        match outcome {
            Ok(val) => to_json_tool_result(&val),
            Err(err) => Err(err.into()),
        }
    }
}

#[tool_router]
impl SyndicrateServer {
    #[tool(
        name = "create_feed",
        description = "Subscribe to an RSS, Atom, JSON Feed, or podcast URL with optional tags and custom freshness TTL. Validates URL against SSRF rules and optionally fetches initial items immediately."
    )]
    async fn create_feed(
        &self,
        Parameters(args): Parameters<CreateFeedArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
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
        description = "List subscribed RSS, Atom, JSON, and podcast feeds, optionally filtered by tag or feed_type."
    )]
    async fn list_feeds(
        &self,
        Parameters(args): Parameters<ListFeedsArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("list_feeds", || async move {
            let feeds = self
                .service
                .list_feeds(args.tag.as_deref(), args.feed_type.as_deref())?;
            Ok(json!({ "count": feeds.len(), "feeds": feeds }))
        })
        .await
    }

    #[tool(
        name = "get_feed",
        description = "Get full subscription metadata and cache state for a single feed by ID."
    )]
    async fn get_feed(
        &self,
        Parameters(args): Parameters<FeedIdArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked(
            "get_feed",
            || async move { self.service.get_feed(args.feed_id) },
        )
        .await
    }

    #[tool(
        name = "update_feed",
        description = "Update a subscribed feed's title, URL, description, type, tags, or per-feed freshness TTL."
    )]
    async fn update_feed(
        &self,
        Parameters(args): Parameters<UpdateFeedArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("update_feed", || async move {
            let ttl_patch = args
                .freshness_ttl_secs
                .map(|v| if v == 0 { None } else { Some(v) });
            self.service.update_feed(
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
        })
        .await
    }

    #[tool(
        name = "delete_feed",
        description = "Unsubscribe from a feed and remove its cached items and search index entries."
    )]
    async fn delete_feed(
        &self,
        Parameters(args): Parameters<FeedIdArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("delete_feed", || async move {
            let deleted = self.service.delete_feed(args.feed_id)?;
            if !deleted {
                return Err(SyndicrateError::NotFound(format!("feed {}", args.feed_id)));
            }
            Ok(json!({ "deleted": true, "feed_id": args.feed_id }))
        })
        .await
    }

    #[tool(
        name = "preview_feed",
        description = "Preview an RSS, Atom, JSON Feed, or podcast URL (metadata + latest items/episodes) without subscribing or writing to SQLite. Validates URL against SSRF rules, uses PodcastIndex when indexed (including Podcasting 2.0 metadata) with direct-HTTP fallback, and omits full content_text by default; set include_content=true to include it."
    )]
    async fn preview_feed(
        &self,
        Parameters(args): Parameters<PreviewFeedArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("preview_feed", || async move {
            let now = Utc::now().timestamp();
            let since = parse_since(args.since.as_deref(), now)?;
            self.service
                .preview_feed(&args.url, args.limit, since, args.include_content)
                .await
        })
        .await
    }

    #[tool(
        name = "read_feed",
        description = "Read paginated items/episodes from a subscribed feed. Prefers local SQLite cache within freshness TTL, uses conditional ETag/Last-Modified (304) when refreshing, and strips HTML to clean text."
    )]
    async fn read_feed(
        &self,
        Parameters(args): Parameters<ReadFeedArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("read_feed", || async move {
            let now = Utc::now().timestamp();
            let since = parse_since(args.since.as_deref(), now)?;
            self.service
                .read_feed(
                    args.feed_id,
                    args.limit,
                    args.offset,
                    since,
                    args.force_refresh,
                )
                .await
        })
        .await
    }

    #[tool(
        name = "get_digest",
        description = "Build a chronological digest of recent articles and podcast episodes across all feeds or a specific tag (default window: last 7d). Omits full content_text by default for compact payloads; set include_content=true to include it."
    )]
    async fn get_digest(
        &self,
        Parameters(args): Parameters<DigestArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("get_digest", || async move {
            let now = Utc::now().timestamp();
            let since_str = args.since.as_deref().unwrap_or("7d");
            let since = parse_since(Some(since_str), now)?;
            let mut digest = self
                .service
                .get_digest(
                    args.tag.as_deref(),
                    since,
                    args.limit,
                    args.offset,
                    args.refresh_stale,
                )
                .await?;
            if !args.include_content {
                for entry in &mut digest.items {
                    entry.item.content_text = None;
                }
            }
            Ok(digest)
        })
        .await
    }

    #[tool(
        name = "search_items",
        description = "Full-text search (SQLite FTS5) across cached articles and podcast episodes, optionally filtered by feed_id, tag, or since timestamp. Always searches full content_text but omits it from returned items by default; set include_content=true to include it."
    )]
    async fn search_items(
        &self,
        Parameters(args): Parameters<SearchItemsArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("search_items", || async move {
            let now = Utc::now().timestamp();
            let since = parse_since(args.since.as_deref(), now)?;
            let mut items = self.service.search_items(
                &args.query,
                args.feed_id,
                args.tag.as_deref(),
                since,
                args.limit,
                args.offset,
            )?;
            if !args.include_content {
                for entry in &mut items {
                    entry.item.content_text = None;
                }
            }
            Ok(json!({ "count": items.len(), "items": items }))
        })
        .await
    }

    #[tool(
        name = "search_podcasts",
        description = "Search for podcasts using PodcastIndex.org API by default, with automatic fallback to Apple iTunes Search API if credentials are absent or PodcastIndex is unavailable. Results are cached locally."
    )]
    async fn search_podcasts(
        &self,
        Parameters(args): Parameters<SearchPodcastsArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("search_podcasts", || async move {
            self.service
                .search_podcasts(&args.query, args.max_results, args.force_refresh)
                .await
        })
        .await
    }

    #[tool(
        name = "purge_cache",
        description = "Evict expired cache entries older than the configured retention window (default 30 days), or when all=true clear all cached items, search responses, and per-feed ETag/Last-Modified validators so subsequent fetches repopulate items instead of returning 304 Not Modified. Never deletes feed subscriptions."
    )]
    async fn purge_cache(
        &self,
        Parameters(args): Parameters<PurgeCacheArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("purge_cache", || async move {
            self.service.purge_cache(args.all)
        })
        .await
    }

    #[tool(
        name = "get_stats",
        description = "Return privacy-preserving aggregate telemetry (cache hit ratio, 304 savings, provider breakdown, tool latencies, store counts) with zero URLs, titles, queries, or secrets."
    )]
    async fn get_stats(&self) -> std::result::Result<CallToolResult, ErrorData> {
        self.tracked("get_stats", || async move { self.service.stats() })
            .await
    }
}

#[tool_handler(name = "syndicrate", version = "0.1.0-alpha.1", router = self.tool_router)]
impl ServerHandler for SyndicrateServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        let server_info = Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
            .with_title("syndicrate")
            .with_description(env!("CARGO_PKG_DESCRIPTION"));
        let mut config = ServerConfig::new(capabilities).with_server_info(server_info);
        config.instructions = Some(SERVER_INSTRUCTIONS.to_string());
        config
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

        if let Ok(feeds) = self.service.list_feeds(None, None) {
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

        Ok(ListResourcesResult::with_all_items(resources))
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
        Ok(ListResourceTemplatesResult::with_all_items(templates))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, ErrorData> {
        let uri = request.uri.as_str();
        let payload = if uri == "rss://feeds" {
            let feeds = self.service.list_feeds(None, None)?;
            serde_json::to_string_pretty(&json!({ "count": feeds.len(), "feeds": feeds }))
        } else if uri == "rss://stats" {
            let stats = self.service.stats()?;
            serde_json::to_string_pretty(&stats)
        } else if let Some(rest) = uri
            .strip_prefix("rss://feeds/")
            .and_then(|s| s.strip_suffix("/items"))
        {
            let feed_id: i64 = rest.parse().map_err(|_| {
                ErrorData::invalid_params(format!("invalid feed id in URI '{uri}'"), None)
            })?;
            let resp = self.service.read_feed(feed_id, 25, 0, None, false).await?;
            serde_json::to_string_pretty(&resp)
        } else {
            return Err(ErrorData::resource_not_found(
                format!("unknown resource URI '{uri}'"),
                None,
            ));
        }
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

        let content =
            ResourceContents::text(payload, request.uri).with_mime_type("application/json");
        Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
            vec![content],
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_since_formats() {
        let now = 1_700_000_000i64;
        assert_eq!(parse_since(None, now).unwrap(), None);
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
        assert!(parse_since(Some("not-a-date"), now).is_err());
    }
}
