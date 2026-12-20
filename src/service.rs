use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::clients::{
    FeedFetchOutcome, FeedFetcher, PodcastDirectory, PodcastPerson, PodcastSearchResponse,
    PodcastTranscript,
};
use crate::config::Config;
use crate::error::{Result, SyndicrateError};
use crate::ner::{
    self, AnalyzeRequest, GroupedDigestItem, GroupedDigestResponse, ItemEnricher,
    DEFAULT_ENTITY_TYPES,
};
use crate::parser::parse_feed;
use crate::security::{hash_identifier, redact_url, validate_feed_url};
use crate::store::{
    format_unix_rfc3339, CreateFeedInput, DigestItem, FeedRecord, FetchMetadataUpdate, ItemRecord,
    NewItem, PurgeSummary, SearchSort, Store, UpdateFeedPatch,
};
use crate::telemetry::{Telemetry, TelemetrySnapshot, SLOW_OP_WARN_MS};

const MAX_CONCURRENT_DIGEST_REFRESHES: usize = 16;
const PODCASTINDEX_INCREMENTAL_OVERLAP_SECS: i64 = 86_400;
const HISTORICAL_UNTIL_MARGIN_SECS: i64 = 3_600;

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PreviewItem {
    pub guid: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at_iso: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chapters_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcripts: Vec<PodcastTranscript>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub persons: Vec<PodcastPerson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PreviewFeedResponse {
    pub url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site_url: Option<String>,
    pub feed_type: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub podcastindex_id: Option<u64>,
    pub total_items: usize,
    pub items: Vec<PreviewItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadFeedResponse {
    pub feed: FeedRecord,
    pub from_cache: bool,
    pub not_modified: bool,
    pub stale_fallback: bool,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub has_more: bool,
    pub items: Vec<ItemRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DigestResponse {
    pub feeds_checked: usize,
    pub feeds_refreshed: usize,
    #[serde(default)]
    pub stale_feeds_queued: usize,
    pub cache_hits: usize,
    pub refresh_errors: usize,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub has_more: bool,
    pub items: Vec<DigestItem>,
}

/// Request parameters for the `group_digest` service method.
#[derive(Debug, Clone)]
pub struct GroupDigestRequest {
    pub tag: Option<String>,
    pub feed_type: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub limit: usize,
    pub offset: usize,
    pub categories: Option<Vec<String>>,
    pub multi_label: bool,
    pub entity_types: Option<Vec<String>>,
    pub threshold: Option<f32>,
    pub classification_threshold: Option<f32>,
    pub refresh_stale: bool,
    pub background_refresh: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PodcastSearchToolResponse {
    pub provider: String,
    pub fallback_used: bool,
    pub from_cache: bool,
    pub results: Vec<crate::clients::PodcastSearchResult>,
}

#[derive(Clone)]
pub struct SyndicrateService {
    config: Config,
    store: Arc<Mutex<Store>>,
    fetcher: Arc<dyn FeedFetcher>,
    directory: Arc<dyn PodcastDirectory>,
    telemetry: Arc<Telemetry>,
    clock: Clock,
    last_sweep_at: Arc<AtomicI64>,
    enricher: Option<Arc<dyn ItemEnricher>>,
}

impl SyndicrateService {
    pub fn new(
        config: Config,
        store: Store,
        fetcher: Arc<dyn FeedFetcher>,
        directory: Arc<dyn PodcastDirectory>,
        telemetry: Arc<Telemetry>,
    ) -> Self {
        Self::with_clock(config, store, fetcher, directory, telemetry, system_clock())
    }

    pub fn with_clock(
        config: Config,
        store: Store,
        fetcher: Arc<dyn FeedFetcher>,
        directory: Arc<dyn PodcastDirectory>,
        telemetry: Arc<Telemetry>,
        clock: Clock,
    ) -> Self {
        Self {
            config,
            store: Arc::new(Mutex::new(store)),
            fetcher,
            directory,
            telemetry,
            clock,
            last_sweep_at: Arc::new(AtomicI64::new(i64::MIN)),
            enricher: None,
        }
    }

    pub fn with_enricher(mut self, enricher: Arc<dyn ItemEnricher>) -> Self {
        self.enricher = Some(enricher);
        self
    }

    pub fn telemetry(&self) -> Arc<Telemetry> {
        Arc::clone(&self.telemetry)
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    async fn run_store<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Store) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let start = Instant::now();
        let store = Arc::clone(&self.store);
        let outcome = tokio::task::spawn_blocking(move || {
            let guard = store
                .lock()
                .map_err(|_| SyndicrateError::Store("store mutex poisoned".into()))?;
            f(&guard)
        })
        .await
        .map_err(|err| SyndicrateError::Store(format!("store worker task failed: {err}")))?;
        let duration_ms = start.elapsed().as_millis() as u64;
        if duration_ms >= SLOW_OP_WARN_MS || outcome.is_err() {
            warn!(duration_ms, is_error = outcome.is_err(), "store operation");
        } else {
            debug!(duration_ms, is_error = outcome.is_err(), "store operation");
        }
        outcome
    }

    fn validate_url_with_telemetry(&self, raw: &str) -> Result<String> {
        match validate_feed_url(raw, self.config.enforce_ssrf_guard) {
            Ok(url) => Ok(url.to_string()),
            Err(err @ SyndicrateError::UnsafeUrl(_)) => {
                self.telemetry.record_ssrf_block();
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    /// Create a new RSS/Atom/JSON/Podcast feed subscription.
    /// When `fetch_now` is true (default), immediately fetches and caches the feed.
    pub async fn create_feed(
        &self,
        url: String,
        title: Option<String>,
        tags: Vec<String>,
        freshness_ttl_secs: Option<u64>,
        fetch_now: bool,
    ) -> Result<FeedRecord> {
        let validated_url = self.validate_url_with_telemetry(&url)?;
        let now = self.now();

        let fallback_title = title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| validated_url.clone());

        let created = {
            let validated_url = validated_url.clone();
            self.run_store(move |store| {
                store.create_feed(
                    CreateFeedInput {
                        url: validated_url,
                        title: fallback_title,
                        description: None,
                        site_url: None,
                        feed_type: "rss".to_string(),
                        tags,
                        freshness_ttl_secs,
                    },
                    now,
                )
            })
            .await?
        };

        info!(
            feed_id = created.id,
            url_ref = %redact_url(&validated_url),
            "feed subscribed"
        );

        if fetch_now {
            let created_id = created.id;
            match self.refresh_feed_internal(&created).await {
                Ok(_) => {
                    return self
                        .run_store(move |store| {
                            store.get_feed(created_id)?.ok_or_else(|| {
                                SyndicrateError::NotFound(format!("feed {created_id}"))
                            })
                        })
                        .await;
                }
                Err(err) => {
                    // Roll back subscription if initial validation fetch fails with SSRF or parse error.
                    let _ = self
                        .run_store(move |store| store.delete_feed(created_id))
                        .await;
                    return Err(err);
                }
            }
        }

        Ok(created)
    }

    pub async fn list_feeds(
        &self,
        tag: Option<&str>,
        feed_type: Option<&str>,
    ) -> Result<Vec<FeedRecord>> {
        let start = Instant::now();
        let has_tag = tag.is_some();
        let has_feed_type = feed_type.is_some();
        let tag = tag.map(str::to_string);
        let feed_type = feed_type.map(str::to_string);
        let feeds = self
            .run_store(move |store| store.list_feeds(tag.as_deref(), feed_type.as_deref()))
            .await?;
        debug!(
            has_tag,
            has_feed_type,
            feeds_returned = feeds.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "feeds listed"
        );
        Ok(feeds)
    }

    pub async fn list_tags(&self) -> Result<Vec<String>> {
        self.run_store(|store| store.list_tags()).await
    }

    pub async fn get_feed(&self, feed_id: i64) -> Result<FeedRecord> {
        self.run_store(move |store| {
            store
                .get_feed(feed_id)?
                .ok_or_else(|| SyndicrateError::NotFound(format!("feed {feed_id}")))
        })
        .await
    }

    pub async fn update_feed(
        &self,
        feed_id: i64,
        mut patch: UpdateFeedPatch,
    ) -> Result<FeedRecord> {
        patch.url = match patch.url {
            Some(u) => Some(self.validate_url_with_telemetry(&u)?),
            None => None,
        };
        patch.title = patch
            .title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        patch.feed_type = patch
            .feed_type
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty());
        let now = self.now();
        self.run_store(move |store| store.update_feed(feed_id, patch, now))
            .await
    }

    pub async fn delete_feed(&self, feed_id: i64) -> Result<bool> {
        let deleted = self
            .run_store(move |store| store.delete_feed(feed_id))
            .await?;
        if deleted {
            info!(feed_id, "feed deleted");
        }
        Ok(deleted)
    }

    /// Preview an RSS, Atom, JSON Feed, or podcast URL without creating a subscription
    /// or persisting anything to SQLite. Uses PodcastIndex when indexed and falls back
    /// automatically to direct HTTP fetch + feed parsing.
    pub async fn preview_feed(
        &self,
        url: &str,
        limit: usize,
        since: Option<i64>,
        until: Option<i64>,
        include_content: bool,
    ) -> Result<PreviewFeedResponse> {
        let start = Instant::now();
        let validated_url = self.validate_url_with_telemetry(url)?;
        let capped_limit = limit.clamp(1, 50);
        self.telemetry.record_network_fetch();

        if self.directory.supports_episode_lookup() {
            let lookup_start = Instant::now();
            match self.directory.lookup_feed_by_url(&validated_url).await {
                Ok(Some(meta)) => {
                    let lookup_ms = lookup_start.elapsed().as_millis() as u64;
                    let episodes_start = Instant::now();
                    match self
                        .directory
                        .fetch_episodes_by_feed_id(meta.podcastindex_id, since, 100)
                        .await
                    {
                        Ok(episodes) => {
                            let episodes_ms = episodes_start.elapsed().as_millis() as u64;
                            let mut items: Vec<PreviewItem> = episodes
                                .into_iter()
                                .filter(|ep| {
                                    since.is_none_or(|s| ep.published_at.is_some_and(|p| p >= s))
                                        && until
                                            .is_none_or(|u| ep.published_at.is_some_and(|p| p <= u))
                                })
                                .map(|ep| PreviewItem {
                                    guid: ep.guid,
                                    title: ep.title,
                                    link: ep.link,
                                    author: ep.author,
                                    summary: ep.summary,
                                    content_text: if include_content {
                                        ep.content_text
                                    } else {
                                        None
                                    },
                                    published_at: ep.published_at,
                                    published_at_iso: format_unix_rfc3339(ep.published_at),
                                    audio_url: ep.audio_url,
                                    audio_mime: ep.audio_mime,
                                    duration_secs: ep.duration_secs,
                                    chapters_url: ep.chapters_url,
                                    transcripts: ep.transcripts,
                                    persons: ep.persons,
                                    season: ep.season,
                                    episode_number: ep.episode_number,
                                })
                                .collect();
                            items.sort_by_key(|a| std::cmp::Reverse(a.published_at));
                            let total_items = items.len();
                            items.truncate(capped_limit);
                            debug!(
                                provider = "podcastindex",
                                podcastindex_id = meta.podcastindex_id,
                                lookup_ms,
                                episodes_ms,
                                total_items,
                                items_returned = items.len(),
                                duration_ms = start.elapsed().as_millis() as u64,
                                "feed preview completed"
                            );
                            return Ok(PreviewFeedResponse {
                                title: meta.title.unwrap_or_else(|| validated_url.clone()),
                                url: validated_url,
                                description: meta.description,
                                site_url: meta.site_url,
                                feed_type: "podcast".to_string(),
                                provider: "podcastindex".to_string(),
                                podcastindex_id: Some(meta.podcastindex_id),
                                total_items,
                                items,
                            });
                        }
                        Err(err) => {
                            warn!(
                                podcastindex_id = meta.podcastindex_id,
                                error = %err,
                                "podcastindex preview episode fetch failed; falling back to direct fetch"
                            );
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(
                        error = %err,
                        "podcastindex preview lookup failed; falling back to direct fetch"
                    );
                }
            }
        }

        self.telemetry.record_provider_call("direct");
        let fetch_start = Instant::now();
        let outcome = match self.fetcher.fetch(&validated_url, None, None).await {
            Ok(outcome) => outcome,
            Err(err @ SyndicrateError::UnsafeUrl(_)) => {
                self.telemetry.record_ssrf_block();
                return Err(err);
            }
            Err(err) => {
                self.telemetry.record_network_error();
                return Err(err);
            }
        };
        let fetch_ms = fetch_start.elapsed().as_millis() as u64;

        let FeedFetchOutcome::Fetched {
            body, final_url, ..
        } = outcome
        else {
            return Err(SyndicrateError::Network(
                "unexpected 304 Not Modified on unconditional preview fetch".into(),
            ));
        };

        let parse_start = Instant::now();
        let parsed = tokio::task::spawn_blocking(move || parse_feed(&body))
            .await
            .map_err(|err| SyndicrateError::Parse(format!("feed parser task failed: {err}")))??;
        let parse_ms = parse_start.elapsed().as_millis() as u64;
        let mut items: Vec<PreviewItem> = parsed
            .items
            .into_iter()
            .filter(|it| {
                since.is_none_or(|s| it.published_at.is_some_and(|p| p >= s))
                    && until.is_none_or(|u| it.published_at.is_some_and(|p| p <= u))
            })
            .map(|it| PreviewItem {
                guid: it.guid,
                title: it.title,
                link: it.link,
                author: it.author,
                summary: it.summary,
                content_text: if include_content {
                    it.content_text
                } else {
                    None
                },
                published_at: it.published_at,
                published_at_iso: format_unix_rfc3339(it.published_at),
                audio_url: it.audio_url,
                audio_mime: it.audio_mime,
                duration_secs: it.duration_secs,
                chapters_url: it.chapters_url,
                transcripts: it.transcripts,
                persons: it.persons,
                season: it.season,
                episode_number: it.episode_number,
            })
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.published_at));
        let total_items = items.len();
        items.truncate(capped_limit);
        debug!(
            provider = "direct",
            fetch_ms,
            parse_ms,
            total_items,
            items_returned = items.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "feed preview completed"
        );

        Ok(PreviewFeedResponse {
            title: parsed.title.unwrap_or_else(|| final_url.clone()),
            url: final_url,
            description: parsed.description,
            site_url: parsed.site_url,
            feed_type: parsed.feed_type,
            provider: "direct".to_string(),
            podcastindex_id: None,
            total_items,
            items,
        })
    }

    /// Read paginated items for a feed, preferring cache within freshness TTL and using ETag/304 on refresh.
    pub async fn read_feed(
        &self,
        feed_id: i64,
        limit: usize,
        offset: usize,
        since: Option<i64>,
        until: Option<i64>,
        force_refresh: bool,
    ) -> Result<ReadFeedResponse> {
        self.read_feed_with_options(feed_id, limit, offset, since, until, force_refresh, false)
            .await
    }

    /// Read paginated items for a feed with optional `direct` origin RSS bypass.
    #[allow(clippy::too_many_arguments)]
    pub async fn read_feed_with_options(
        &self,
        feed_id: i64,
        limit: usize,
        offset: usize,
        since: Option<i64>,
        until: Option<i64>,
        force_refresh: bool,
        direct: bool,
    ) -> Result<ReadFeedResponse> {
        self.read_feed_with_full_options(
            feed_id,
            limit,
            offset,
            since,
            until,
            force_refresh,
            direct,
            false,
        )
        .await
    }

    /// Read paginated items for a feed with optional `direct` origin RSS bypass
    /// and stale-while-revalidate `background_refresh`.
    #[allow(clippy::too_many_arguments)]
    pub async fn read_feed_with_full_options(
        &self,
        feed_id: i64,
        limit: usize,
        offset: usize,
        since: Option<i64>,
        until: Option<i64>,
        force_refresh: bool,
        direct: bool,
        background_refresh: bool,
    ) -> Result<ReadFeedResponse> {
        let start = Instant::now();
        self.maybe_evict_expired().await?;

        let feed = self.get_feed(feed_id).await?;
        let now = self.now();
        let ttl = feed
            .freshness_ttl_secs
            .unwrap_or(self.config.freshness_ttl_secs) as i64;
        let is_fresh = feed
            .last_fetched_at
            .is_some_and(|ts| now.saturating_sub(ts) < ttl);
        let covered_by_history = until.is_some_and(|u| {
            feed.last_fetched_at
                .is_some_and(|ts| ts >= u.saturating_add(HISTORICAL_UNTIL_MARGIN_SECS))
        });

        let should_refresh = force_refresh || direct;
        let (from_cache, not_modified, stale_fallback) = if !should_refresh && is_fresh {
            self.telemetry.record_cache_hit();
            debug!(feed_id, "read_feed served from fresh cache");
            (true, false, false)
        } else if !should_refresh && covered_by_history {
            self.telemetry.record_cache_hit();
            debug!(feed_id, "read_feed served from historical cache");
            (true, false, false)
        } else if !should_refresh && background_refresh {
            let has_cached = self
                .run_store(move |store| {
                    Ok(!store.list_items(feed_id, 1, 0, None, None)?.is_empty())
                })
                .await?;
            self.telemetry.record_cache_miss();
            if has_cached {
                let svc = self.clone();
                let bg_feed = feed.clone();
                tokio::spawn(async move {
                    if let Err(err) = svc.refresh_feed_with_options(&bg_feed, false).await {
                        warn!(
                            feed_id = bg_feed.id,
                            error = %err,
                            "background read_feed refresh failed"
                        );
                    }
                });
                info!(feed_id, "read_feed queued background refresh");
                (true, false, false)
            } else {
                let outcome = self.refresh_feed_with_options(&feed, false).await?;
                info!(
                    feed_id,
                    provider = outcome.provider,
                    not_modified = outcome.not_modified,
                    fetch_ms = outcome.fetch_ms,
                    parse_ms = outcome.parse_ms,
                    store_ms = outcome.store_ms,
                    items_upserted = outcome.items_upserted,
                    total_ms = outcome.total_ms,
                    "read_feed refreshed"
                );
                if outcome.not_modified {
                    (true, true, false)
                } else {
                    (false, false, false)
                }
            }
        } else {
            self.telemetry.record_cache_miss();
            match self.refresh_feed_with_options(&feed, direct).await {
                Ok(outcome) => {
                    info!(
                        feed_id,
                        provider = outcome.provider,
                        not_modified = outcome.not_modified,
                        fetch_ms = outcome.fetch_ms,
                        parse_ms = outcome.parse_ms,
                        store_ms = outcome.store_ms,
                        items_upserted = outcome.items_upserted,
                        total_ms = outcome.total_ms,
                        "read_feed refreshed"
                    );
                    if outcome.not_modified {
                        (true, true, false)
                    } else {
                        (false, false, false)
                    }
                }
                Err(err) => {
                    // If we already have cached items, serve stale cache gracefully on transient network failure.
                    let has_cached = self
                        .run_store(move |store| {
                            Ok(!store.list_items(feed_id, 1, 0, None, None)?.is_empty())
                        })
                        .await?;
                    if has_cached {
                        warn!(
                            feed_id,
                            error = %err,
                            "feed refresh failed; serving stale cached items"
                        );
                        (true, false, true)
                    } else {
                        return Err(err);
                    }
                }
            }
        };

        let (updated_feed, items, total) = self
            .run_store(move |store| {
                let f = store
                    .get_feed(feed_id)?
                    .ok_or_else(|| SyndicrateError::NotFound(format!("feed {feed_id}")))?;
                let (items, total) =
                    store.list_items_with_total(feed_id, limit, offset, since, until)?;
                Ok((f, items, total))
            })
            .await?;

        let has_more = offset.saturating_add(items.len()) < total;
        debug!(
            feed_id,
            from_cache,
            not_modified,
            stale_fallback,
            limit,
            offset,
            total,
            items_returned = items.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "read feed completed"
        );

        Ok(ReadFeedResponse {
            feed: updated_feed,
            from_cache,
            not_modified,
            stale_fallback,
            total,
            has_more,
            items,
        })
    }

    /// Generate a digest of recent items across all feeds or a specific tag.
    pub async fn get_digest(
        &self,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
        refresh_stale: bool,
    ) -> Result<DigestResponse> {
        self.get_digest_with_progress(tag, since, until, limit, offset, refresh_stale, None)
            .await
    }

    /// Generate a digest of recent items across all feeds or a specific tag,
    /// optionally emitting `(completed, total)` progress updates for stale feed refreshes.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_digest_with_progress(
        &self,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
        refresh_stale: bool,
        progress_tx: Option<tokio::sync::mpsc::UnboundedSender<(usize, usize)>>,
    ) -> Result<DigestResponse> {
        self.get_digest_with_options(
            tag,
            since,
            until,
            limit,
            offset,
            refresh_stale,
            false,
            progress_tx,
        )
        .await
    }

    /// Generate a digest of recent items across all feeds or a specific tag,
    /// supporting stale-while-revalidate `background_refresh` and optional progress updates.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_digest_with_options(
        &self,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
        refresh_stale: bool,
        background_refresh: bool,
        progress_tx: Option<tokio::sync::mpsc::UnboundedSender<(usize, usize)>>,
    ) -> Result<DigestResponse> {
        self.get_digest_filtered(
            tag,
            None,
            since,
            until,
            limit,
            offset,
            refresh_stale,
            background_refresh,
            progress_tx,
        )
        .await
    }

    /// Generate a digest of recent items filtered by optional tag and feed_type,
    /// supporting stale-while-revalidate `background_refresh` and optional progress updates.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_digest_filtered(
        &self,
        tag: Option<&str>,
        feed_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
        refresh_stale: bool,
        background_refresh: bool,
        progress_tx: Option<tokio::sync::mpsc::UnboundedSender<(usize, usize)>>,
    ) -> Result<DigestResponse> {
        let start = Instant::now();
        self.maybe_evict_expired().await?;

        let feeds = self.list_feeds(tag, feed_type).await?;
        let now = self.now();
        let mut feeds_refreshed = 0usize;
        let mut stale_feeds_queued = 0usize;
        let mut cache_hits = 0usize;
        let mut refresh_errors = 0usize;

        let mut refresh_ms = 0u64;
        if refresh_stale {
            let mut stale_feeds = Vec::new();
            for feed in &feeds {
                let ttl = feed
                    .freshness_ttl_secs
                    .unwrap_or(self.config.freshness_ttl_secs) as i64;
                let is_fresh = feed
                    .last_fetched_at
                    .is_some_and(|ts| now.saturating_sub(ts) < ttl);
                if is_fresh {
                    self.telemetry.record_cache_hit();
                    cache_hits += 1;
                } else {
                    self.telemetry.record_cache_miss();
                    stale_feeds.push(feed.clone());
                }
            }

            if !stale_feeds.is_empty() {
                if background_refresh {
                    stale_feeds_queued = stale_feeds.len();
                    let svc = self.clone();
                    tokio::spawn(async move {
                        let _ = Self::refresh_stale_feeds_batch(svc, stale_feeds, None).await;
                    });
                } else {
                    let refresh_start = Instant::now();
                    let (refreshed, errors) =
                        Self::refresh_stale_feeds_batch(self.clone(), stale_feeds, progress_tx)
                            .await;
                    refresh_ms = refresh_start.elapsed().as_millis() as u64;
                    feeds_refreshed = refreshed;
                    refresh_errors = errors;
                }
            }
        }

        let (items, total) = {
            let tag = tag.map(str::to_string);
            let feed_type = feed_type.map(str::to_string);
            self.run_store(move |store| {
                store.list_digest_filtered_with_total(
                    tag.as_deref(),
                    feed_type.as_deref(),
                    since,
                    until,
                    limit,
                    offset,
                )
            })
            .await?
        };
        let has_more = offset.saturating_add(items.len()) < total;

        info!(
            feeds_checked = feeds.len(),
            feeds_refreshed,
            stale_feeds_queued,
            cache_hits,
            refresh_errors,
            items_returned = items.len(),
            total_items = total,
            has_more,
            duration_ms = start.elapsed().as_millis() as u64,
            refresh_ms,
            limit,
            offset,
            has_tag = tag.is_some(),
            has_feed_type = feed_type.is_some(),
            "built feed digest"
        );

        Ok(DigestResponse {
            feeds_checked: feeds.len(),
            feeds_refreshed,
            stale_feeds_queued,
            cache_hits,
            refresh_errors,
            total,
            has_more,
            items,
        })
    }

    /// Group recent digest items by NER sidecar categories or entities, with SQLite-backed
    /// analysis caching to avoid re-analyzing unchanged content.
    pub async fn group_digest(&self, req: GroupDigestRequest) -> Result<GroupedDigestResponse> {
        let start = Instant::now();
        let enricher = self.enricher.as_ref().ok_or_else(|| {
            SyndicrateError::ProviderUnavailable(
                "NER sidecar is not configured; set SYNDICRATE_NER_URL and start the ner-cpu or ner-gpu Docker Compose profile".into(),
            )
        })?;

        // Normalize categories: trim, drop empty, dedup preserving order.
        let mut categories: Vec<String> = Vec::new();
        if let Some(cats) = &req.categories {
            for c in cats {
                let trimmed = c.trim();
                if !trimmed.is_empty() && !categories.contains(&trimmed.to_string()) {
                    categories.push(trimmed.to_string());
                }
            }
        }

        // Normalize entity_types: when None, default to DEFAULT_ENTITY_TYPES; when Some, trim/drop empty/dedup.
        let entity_types: Vec<String> = match &req.entity_types {
            None => DEFAULT_ENTITY_TYPES.iter().map(|s| s.to_string()).collect(),
            Some(types) => {
                let mut result: Vec<String> = Vec::new();
                for t in types {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() && !result.contains(&trimmed.to_string()) {
                        result.push(trimmed.to_string());
                    }
                }
                result
            }
        };

        if categories.is_empty() && entity_types.is_empty() {
            return Err(SyndicrateError::InvalidInput(
                "provide at least one category or entity_type".into(),
            ));
        }

        let threshold = req.threshold.unwrap_or(0.45);
        let classification_threshold = req.classification_threshold.unwrap_or(0.35);
        let multi_label = req.multi_label;

        if categories.len() > 32 {
            return Err(SyndicrateError::InvalidInput(
                "categories must have at most 32 items".into(),
            ));
        }
        if entity_types.len() > 16 {
            return Err(SyndicrateError::InvalidInput(
                "entity_types must have at most 16 items".into(),
            ));
        }
        if !(threshold > 0.0 && threshold <= 1.0) {
            return Err(SyndicrateError::InvalidInput(
                "threshold must be in (0.0, 1.0]".into(),
            ));
        }
        if !(0.0..=1.0).contains(&classification_threshold) {
            return Err(SyndicrateError::InvalidInput(
                "classification_threshold must be in [0.0, 1.0]".into(),
            ));
        }

        // Category mode: append the reserved reject label so GLiNER has an off-topic escape hatch.
        let sidecar_categories: Vec<String> = if categories.is_empty() {
            Vec::new()
        } else {
            let mut v = categories.clone();
            v.push(ner::REJECT_CATEGORY.to_string());
            v
        };

        // Fetch digest items (refreshes stale feeds).
        let digest_start = Instant::now();
        let digest = self
            .get_digest_filtered(
                req.tag.as_deref(),
                req.feed_type.as_deref(),
                req.since,
                req.until,
                req.limit,
                req.offset,
                req.refresh_stale,
                req.background_refresh,
                None,
            )
            .await?;
        let digest_ms = digest_start.elapsed().as_millis() as u64;

        if digest.items.is_empty() {
            let grouping_mode = if categories.is_empty() {
                "entity"
            } else {
                "category"
            };
            debug!(
                grouping_mode,
                total_in_window = digest.total,
                items_analyzed = 0,
                analysis_cache_hits = 0,
                duration_ms = start.elapsed().as_millis() as u64,
                "group digest completed"
            );
            return Ok(GroupedDigestResponse {
                grouping_mode: grouping_mode.to_string(),
                model: String::new(),
                feeds_checked: digest.feeds_checked,
                feeds_refreshed: digest.feeds_refreshed,
                stale_feeds_queued: digest.stale_feeds_queued,
                cache_hits: digest.cache_hits,
                refresh_errors: digest.refresh_errors,
                total_in_window: digest.total,
                items_analyzed: 0,
                analysis_cache_hits: 0,
                has_more: digest.has_more,
                groups: vec![],
            });
        }

        // Compute schema hash and per-item analysis text + content hash.
        let schema_hash = ner::compute_schema_hash(
            &sidecar_categories,
            &entity_types,
            multi_label,
            threshold,
            classification_threshold,
        );

        let item_ids: Vec<i64> = digest.items.iter().map(|d| d.item.id).collect();
        let texts: Vec<String> = digest
            .items
            .iter()
            .map(|d| ner::build_analysis_text(&d.item))
            .collect();
        let content_hashes: Vec<String> =
            texts.iter().map(|t| ner::compute_content_hash(t)).collect();

        // Look up cached analyses.
        let cache_lookup_start = Instant::now();
        let schema_hash_for_lookup = schema_hash.clone();
        let cached = self
            .run_store(move |store| store.get_item_analyses(&item_ids, &schema_hash_for_lookup))
            .await?;
        let cache_lookup_ms = cache_lookup_start.elapsed().as_millis() as u64;

        // Partition into cache hits and misses, preserving original digest index.
        let mut grouped_items: Vec<(usize, GroupedDigestItem)> =
            Vec::with_capacity(digest.items.len());
        let mut miss_indices: Vec<usize> = Vec::new();
        let mut cache_hit_count = 0usize;
        let mut cached_model: Option<String> = None;

        for (idx, digest_item) in digest.items.iter().enumerate() {
            let content_hash = &content_hashes[idx];
            if let Some(cached_analysis) = cached.get(&digest_item.item.id) {
                if cached_analysis.content_hash == *content_hash {
                    // Try to parse cached payload as ItemAnalysis.
                    if let Ok(analysis) =
                        serde_json::from_str::<ner::ItemAnalysis>(&cached_analysis.payload_json)
                    {
                        if cached_model.is_none() && !cached_analysis.model.is_empty() {
                            cached_model = Some(cached_analysis.model.clone());
                        }
                        grouped_items.push((
                            idx,
                            GroupedDigestItem {
                                feed_id: digest_item.feed_id,
                                feed_title: digest_item.feed_title.clone(),
                                feed_tags: digest_item.feed_tags.clone(),
                                item: digest_item.item.clone(),
                                categories: analysis.categories,
                                entities: analysis.entities,
                            },
                        ));
                        cache_hit_count += 1;
                        continue;
                    }
                }
            }
            miss_indices.push(idx);
        }

        // Call sidecar for cache misses.
        let model: String;
        let mut items_analyzed = 0usize;
        let mut ner_ms: u64 = 0;

        if !miss_indices.is_empty() {
            let miss_texts: Vec<String> = miss_indices.iter().map(|&i| texts[i].clone()).collect();
            let miss_content_hashes: Vec<String> = miss_indices
                .iter()
                .map(|&i| content_hashes[i].clone())
                .collect();

            let analyze_req = AnalyzeRequest {
                texts: miss_texts,
                categories: sidecar_categories.clone(),
                multi_label,
                entity_types: entity_types.clone(),
                threshold,
                classification_threshold,
            };

            let ner_start = Instant::now();
            let analyze_resp = match enricher.analyze(&analyze_req).await {
                Ok(resp) => resp,
                Err(err) => {
                    let elapsed_ms = ner_start.elapsed().as_millis() as u64;
                    ner_ms = elapsed_ms;
                    warn!(
                        duration_ms = ner_ms,
                        miss_count = miss_indices.len(),
                        cache_hits = cache_hit_count,
                        "ner analyze failed"
                    );
                    self.telemetry.record_ner_batch(
                        miss_indices.len() as u64,
                        cache_hit_count as u64,
                        elapsed_ms,
                        true,
                    );
                    return Err(err);
                }
            };
            let elapsed_ms = ner_start.elapsed().as_millis() as u64;
            ner_ms = elapsed_ms;
            if analyze_resp.results.len() != miss_indices.len() {
                self.telemetry.record_ner_batch(
                    miss_indices.len() as u64,
                    cache_hit_count as u64,
                    elapsed_ms,
                    true,
                );
                return Err(SyndicrateError::ProviderUnavailable(format!(
                    "NER sidecar returned {} results for {} texts",
                    analyze_resp.results.len(),
                    miss_indices.len()
                )));
            }

            model = analyze_resp.model.clone();
            items_analyzed = analyze_resp.results.len();

            self.telemetry.record_ner_batch(
                items_analyzed as u64,
                cache_hit_count as u64,
                elapsed_ms,
                false,
            );

            // Build grouped items from sidecar results and persist to cache.
            let mut cache_entries: Vec<(i64, String, String)> =
                Vec::with_capacity(miss_indices.len());
            for (result_idx, (&item_idx, analysis)) in
                miss_indices.iter().zip(analyze_resp.results).enumerate()
            {
                let digest_item = &digest.items[item_idx];
                let payload_json = serde_json::to_string(&analysis).unwrap_or_default();

                cache_entries.push((
                    digest_item.item.id,
                    miss_content_hashes[result_idx].clone(),
                    payload_json,
                ));

                grouped_items.push((
                    item_idx,
                    GroupedDigestItem {
                        feed_id: digest_item.feed_id,
                        feed_title: digest_item.feed_title.clone(),
                        feed_tags: digest_item.feed_tags.clone(),
                        item: digest_item.item.clone(),
                        categories: analysis.categories,
                        entities: analysis.entities,
                    },
                ));
            }

            // Persist misses to cache.
            let now = self.now();
            let model_clone = model.clone();
            let schema_hash_clone = schema_hash.clone();
            self.run_store(move |store| {
                store.upsert_item_analyses(&schema_hash_clone, &model_clone, &cache_entries, now)
            })
            .await?;
        } else {
            // All hits: preserve cached model name and record telemetry with zero analyzed items.
            model = cached_model.unwrap_or_default();
            self.telemetry
                .record_ner_batch(0, cache_hit_count as u64, 0, false);
        }

        // Preserve original chronological digest order deterministically.
        grouped_items.sort_by_key(|(idx, _)| *idx);
        let mut final_grouped: Vec<GroupedDigestItem> =
            grouped_items.into_iter().map(|(_, item)| item).collect();

        // Strip the reserved reject label so items that only matched it fall into
        // "Uncategorized" via group_by_categories' existing fallback.
        if !categories.is_empty() {
            for item in &mut final_grouped {
                item.categories.retain(|c| c.label != ner::REJECT_CATEGORY);
            }
        }

        // Group by categories or entities.
        let grouping_start = Instant::now();
        let groups = if !categories.is_empty() {
            ner::group_by_categories(final_grouped, multi_label, classification_threshold)
        } else {
            ner::group_by_entities(final_grouped)
        };
        let grouping_ms = grouping_start.elapsed().as_millis() as u64;
        let grouping_mode = if categories.is_empty() {
            "entity"
        } else {
            "category"
        };
        debug!(
            grouping_mode,
            feeds_checked = digest.feeds_checked,
            total_in_window = digest.total,
            items_analyzed,
            analysis_cache_hits = cache_hit_count,
            miss_count = miss_indices.len(),
            category_count = categories.len(),
            entity_type_count = entity_types.len(),
            digest_ms,
            cache_lookup_ms,
            ner_ms,
            grouping_ms,
            duration_ms = start.elapsed().as_millis() as u64,
            "group digest completed"
        );

        Ok(GroupedDigestResponse {
            grouping_mode: grouping_mode.to_string(),
            model,
            feeds_checked: digest.feeds_checked,
            feeds_refreshed: digest.feeds_refreshed,
            stale_feeds_queued: digest.stale_feeds_queued,
            cache_hits: digest.cache_hits,
            refresh_errors: digest.refresh_errors,
            total_in_window: digest.total,
            items_analyzed,
            analysis_cache_hits: cache_hit_count,
            has_more: digest.has_more,
            groups,
        })
    }

    async fn refresh_stale_feeds_batch(
        svc: Self,
        stale_feeds: Vec<FeedRecord>,
        progress_tx: Option<tokio::sync::mpsc::UnboundedSender<(usize, usize)>>,
    ) -> (usize, usize) {
        let start = Instant::now();
        let total = stale_feeds.len();
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_DIGEST_REFRESHES));
        let mut join_set = JoinSet::new();
        for feed in stale_feeds {
            let svc = svc.clone();
            let sem = Arc::clone(&semaphore);
            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                let feed_id = feed.id;
                let res = svc.refresh_feed_internal(&feed).await;
                (feed_id, res)
            });
        }

        let mut feeds_refreshed = 0usize;
        let mut refresh_errors = 0usize;
        let mut completed: usize = 0;
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((_, Ok(_))) => feeds_refreshed += 1,
                Ok((feed_id, Err(err))) => {
                    refresh_errors += 1;
                    warn!(
                        feed_id,
                        error = %err,
                        "digest refresh failed for feed; continuing with cached items"
                    );
                }
                Err(join_err) => {
                    refresh_errors += 1;
                    warn!(error = %join_err, "digest refresh task panicked");
                }
            }
            completed += 1;
            if let Some(tx) = &progress_tx {
                let _ = tx.send((completed, total));
            }
        }
        let duration_ms = start.elapsed().as_millis() as u64;
        if duration_ms >= SLOW_OP_WARN_MS {
            warn!(
                feeds = total,
                feeds_refreshed, refresh_errors, duration_ms, "digest batch refresh completed"
            );
        } else {
            debug!(
                feeds = total,
                feeds_refreshed, refresh_errors, duration_ms, "digest batch refresh completed"
            );
        }
        (feeds_refreshed, refresh_errors)
    }

    /// Full-text search across cached articles and podcast episodes.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_items(
        &self,
        query: &str,
        feed_id: Option<i64>,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DigestItem>> {
        self.maybe_evict_expired().await?;
        let query = query.to_string();
        let tag = tag.map(str::to_string);
        self.run_store(move |store| {
            store.search_items(&query, feed_id, tag.as_deref(), since, until, limit, offset)
        })
        .await
    }

    /// Full-text search across cached articles and podcast episodes, returning `(items, total)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_items_with_total(
        &self,
        query: &str,
        feed_id: Option<i64>,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<DigestItem>, usize)> {
        self.search_items_filtered_with_total(
            query,
            feed_id,
            tag,
            None,
            since,
            until,
            SearchSort::Relevance,
            limit,
            offset,
        )
        .await
    }

    /// Full-text search with optional `feed_type` filter and `sort` order, returning `(items, total)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_items_filtered_with_total(
        &self,
        query: &str,
        feed_id: Option<i64>,
        tag: Option<&str>,
        feed_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        sort: SearchSort,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<DigestItem>, usize)> {
        let start = Instant::now();
        self.maybe_evict_expired().await?;
        let has_tag = tag.is_some();
        let has_feed_type = feed_type.is_some();
        let query = query.to_string();
        let tag = tag.map(str::to_string);
        let feed_type = feed_type.map(str::to_string);
        let (items, total) = self
            .run_store(move |store| {
                store.search_items_filtered_with_total(
                    &query,
                    feed_id,
                    tag.as_deref(),
                    feed_type.as_deref(),
                    since,
                    until,
                    sort,
                    limit,
                    offset,
                )
            })
            .await?;
        debug!(
            has_feed_id = feed_id.is_some(),
            has_tag,
            has_feed_type,
            sort = ?sort,
            limit,
            offset,
            total,
            items_returned = items.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "search items completed"
        );
        Ok((items, total))
    }

    /// Search for podcasts using PodcastIndex (default) with automatic fallback to Apple iTunes Search API.
    pub async fn search_podcasts(
        &self,
        query: &str,
        max_results: usize,
        force_refresh: bool,
    ) -> Result<PodcastSearchToolResponse> {
        let start = Instant::now();
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err(SyndicrateError::InvalidInput(
                "search query must not be empty".into(),
            ));
        }

        self.maybe_evict_expired().await?;

        let max_results = max_results.clamp(1, 50);
        let cache_key = hash_identifier(&format!(
            "podcast-search:{}:{}",
            trimmed.to_ascii_lowercase(),
            max_results
        ));
        let now = self.now();
        let min_cached_at = now.saturating_sub(self.config.freshness_ttl_secs as i64);

        if !force_refresh {
            let cached = {
                let cache_key = cache_key.clone();
                self.run_store(move |store| store.get_search_cache(&cache_key, min_cached_at))
                    .await?
            };
            if let Some((_provider, payload, _ts)) = cached {
                if let Ok(resp) = serde_json::from_str::<PodcastSearchResponse>(&payload) {
                    self.telemetry.record_cache_hit();
                    debug!(
                        from_cache = true,
                        provider = resp.provider,
                        result_count = resp.results.len(),
                        duration_ms = start.elapsed().as_millis() as u64,
                        "podcast search completed"
                    );
                    return Ok(PodcastSearchToolResponse {
                        provider: resp.provider,
                        fallback_used: resp.fallback_used,
                        from_cache: true,
                        results: resp.results,
                    });
                }
            }
        }

        self.telemetry.record_cache_miss();
        let resp = self.directory.search(trimmed, max_results).await?;
        if let Ok(serialized) = serde_json::to_string(&resp) {
            let provider = resp.provider.clone();
            self.run_store(move |store| {
                store.put_search_cache(&cache_key, &provider, &serialized, now)
            })
            .await?;
        }

        debug!(
            from_cache = false,
            provider = resp.provider,
            fallback_used = resp.fallback_used,
            result_count = resp.results.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "podcast search completed"
        );
        Ok(PodcastSearchToolResponse {
            provider: resp.provider,
            fallback_used: resp.fallback_used,
            from_cache: false,
            results: resp.results,
        })
    }

    /// Evict expired cache entries (retention window) or purge the entire cache.
    pub async fn purge_cache(&self, all: bool) -> Result<PurgeSummary> {
        let summary = if all {
            self.run_store(|store| store.purge_all_cache()).await?
        } else {
            self.evict_expired_internal().await?
        };
        if all {
            self.telemetry
                .record_evictions((summary.items_deleted + summary.search_entries_deleted) as u64);
        }
        Ok(summary)
    }

    /// Run retention eviction on read paths at most once per `sweep_interval_secs`.
    async fn maybe_evict_expired(&self) -> Result<PurgeSummary> {
        let now = self.now();
        let interval = self.config.sweep_interval_secs as i64;
        let last = self.last_sweep_at.load(Ordering::Relaxed);
        if last != i64::MIN && now.saturating_sub(last) < interval {
            return Ok(PurgeSummary::default());
        }
        self.evict_expired_internal().await
    }

    /// Run scheduled retention eviction without clearing active feed subscriptions.
    pub async fn evict_expired_internal(&self) -> Result<PurgeSummary> {
        let start = Instant::now();
        let now = self.now();
        let cutoff = now.saturating_sub(self.config.retention_secs());
        let summary = self
            .run_store(move |store| store.purge_expired(cutoff))
            .await?;
        self.last_sweep_at.store(now, Ordering::Relaxed);
        let total = (summary.items_deleted + summary.search_entries_deleted) as u64;
        if total > 0 {
            self.telemetry.record_evictions(total);
            info!(
                items_deleted = summary.items_deleted,
                search_entries_deleted = summary.search_entries_deleted,
                duration_ms = start.elapsed().as_millis() as u64,
                "evicted expired cache entries"
            );
        } else {
            debug!(
                items_deleted = summary.items_deleted,
                search_entries_deleted = summary.search_entries_deleted,
                duration_ms = start.elapsed().as_millis() as u64,
                "eviction ran with nothing to delete"
            );
        }
        Ok(summary)
    }

    pub async fn stats(&self) -> Result<TelemetrySnapshot> {
        let counts = self.run_store(|store| store.counts()).await?;
        Ok(self.telemetry.snapshot(Some(counts)))
    }

    async fn try_refresh_via_podcastindex(&self, feed: &FeedRecord) -> Option<RefreshOutcome> {
        if !self.directory.supports_episode_lookup() {
            return None;
        }
        // Skip PodcastIndex for feeds already fetched without a PodcastIndex ID (unindexed
        // podcasts or non-podcasts); purge_cache(all: true) clears last_fetched_at to re-probe.
        if feed.podcastindex_id.is_none() && feed.last_fetched_at.is_some() {
            return None;
        }

        let total_start = Instant::now();
        let mut lookup_ms = 0u64;
        let (podcastindex_id, lookup_meta) = if let Some(pi_id) = feed.podcastindex_id {
            (pi_id, None)
        } else {
            let lookup_start = Instant::now();
            let lookup_result = self.directory.lookup_feed_by_url(&feed.url).await;
            lookup_ms = lookup_start.elapsed().as_millis() as u64;
            match lookup_result {
                Ok(Some(meta)) => (meta.podcastindex_id, Some(meta)),
                Ok(None) => return None,
                Err(err) => {
                    warn!(
                        feed_id = feed.id,
                        lookup_ms,
                        error = %err,
                        "podcastindex feed lookup failed; falling back to direct RSS fetch"
                    );
                    return None;
                }
            }
        };

        let since = feed
            .last_fetched_at
            .map(|ts| ts.saturating_sub(PODCASTINDEX_INCREMENTAL_OVERLAP_SECS));
        let episodes_start = Instant::now();
        let episodes = match self
            .directory
            .fetch_episodes_by_feed_id(podcastindex_id, since, 100)
            .await
        {
            Ok(eps) => eps,
            Err(err) => {
                let episodes_ms = episodes_start.elapsed().as_millis() as u64;
                warn!(
                    feed_id = feed.id,
                    podcastindex_id,
                    lookup_ms,
                    episodes_ms,
                    error = %err,
                    "podcastindex episode fetch failed; falling back to direct RSS fetch"
                );
                return None;
            }
        };
        let episodes_ms = episodes_start.elapsed().as_millis() as u64;
        let fetch_ms = lookup_ms + episodes_ms;
        let parse_ms = 0u64;

        let now = self.now();
        let new_items: Vec<NewItem> = episodes
            .into_iter()
            .map(|ep| NewItem {
                guid: ep.guid,
                title: ep.title,
                link: ep.link,
                author: ep.author,
                summary: ep.summary,
                content_text: ep.content_text,
                published_at: ep.published_at,
                audio_url: ep.audio_url,
                audio_mime: ep.audio_mime,
                duration_secs: ep.duration_secs,
                chapters_url: ep.chapters_url,
                transcripts: ep.transcripts,
                persons: ep.persons,
                season: ep.season,
                episode_number: ep.episode_number,
            })
            .collect();

        let feed_id = feed.id;
        let new_title = if feed.title == feed.url {
            lookup_meta.as_ref().and_then(|m| m.title.clone())
        } else {
            None
        };
        let description = lookup_meta.as_ref().and_then(|m| m.description.clone());
        let site_url = lookup_meta.as_ref().and_then(|m| m.site_url.clone());

        let store_start = Instant::now();
        match self
            .run_store(move |store| {
                store.record_fetch_metadata(
                    feed_id,
                    now,
                    FetchMetadataUpdate {
                        title: new_title.as_deref(),
                        description: description.as_deref(),
                        site_url: site_url.as_deref(),
                        feed_type: Some("podcast"),
                        podcastindex_id: Some(podcastindex_id),
                        ..Default::default()
                    },
                )?;
                store.upsert_items(feed_id, &new_items, now)
            })
            .await
        {
            Ok(upserted) => {
                let store_ms = store_start.elapsed().as_millis() as u64;
                let total_ms = total_start.elapsed().as_millis() as u64;
                let provider = "podcastindex";
                if total_ms >= SLOW_OP_WARN_MS {
                    warn!(
                        feed_id,
                        provider,
                        podcastindex_id,
                        fetch_ms,
                        lookup_ms,
                        episodes_ms,
                        parse_ms,
                        store_ms,
                        total_ms,
                        items = upserted,
                        "slow feed refresh"
                    );
                } else {
                    debug!(
                        feed_id,
                        provider,
                        podcastindex_id,
                        fetch_ms,
                        lookup_ms,
                        episodes_ms,
                        parse_ms,
                        store_ms,
                        total_ms,
                        items = upserted,
                        "feed refreshed via podcastindex"
                    );
                }
                Some(RefreshOutcome {
                    provider,
                    not_modified: false,
                    fetch_ms,
                    parse_ms,
                    store_ms,
                    total_ms,
                    items_upserted: upserted,
                })
            }
            Err(err) => {
                warn!(
                    feed_id,
                    error = %err,
                    "failed to persist podcastindex feed refresh"
                );
                None
            }
        }
    }

    async fn refresh_feed_internal(&self, feed: &FeedRecord) -> Result<RefreshOutcome> {
        self.refresh_feed_with_options(feed, false).await
    }

    async fn refresh_feed_with_options(
        &self,
        feed: &FeedRecord,
        bypass_podcastindex: bool,
    ) -> Result<RefreshOutcome> {
        self.telemetry.record_network_fetch();

        if !bypass_podcastindex {
            if let Some(outcome) = self.try_refresh_via_podcastindex(feed).await {
                return Ok(outcome);
            }
        }

        self.telemetry.record_provider_call("direct");
        let total_start = Instant::now();
        let fetch_start = Instant::now();

        let outcome = match self
            .fetcher
            .fetch(
                &feed.url,
                feed.etag.as_deref(),
                feed.last_modified.as_deref(),
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(err @ SyndicrateError::UnsafeUrl(_)) => {
                self.telemetry.record_ssrf_block();
                warn!(
                    feed_id = feed.id,
                    provider = "direct",
                    fetch_ms = fetch_start.elapsed().as_millis() as u64,
                    error_kind = err.error_kind(),
                    "feed fetch failed"
                );
                return Err(err);
            }
            Err(err) => {
                self.telemetry.record_network_error();
                warn!(
                    feed_id = feed.id,
                    provider = "direct",
                    fetch_ms = fetch_start.elapsed().as_millis() as u64,
                    error_kind = err.error_kind(),
                    "feed fetch failed"
                );
                return Err(err);
            }
        };
        let fetch_ms = fetch_start.elapsed().as_millis() as u64;
        let provider = "direct";

        let now = self.now();
        match outcome {
            FeedFetchOutcome::NotModified {
                etag,
                last_modified,
            } => {
                self.telemetry.record_conditional_304();
                let parse_ms = 0u64;
                let store_start = Instant::now();
                let feed_id = feed.id;
                self.run_store(move |store| {
                    store.record_fetch_metadata(
                        feed_id,
                        now,
                        FetchMetadataUpdate {
                            etag: etag.as_deref(),
                            last_modified: last_modified.as_deref(),
                            ..Default::default()
                        },
                    )
                })
                .await?;
                let store_ms = store_start.elapsed().as_millis() as u64;
                let total_ms = total_start.elapsed().as_millis() as u64;
                if total_ms >= SLOW_OP_WARN_MS {
                    warn!(
                        feed_id = feed.id,
                        provider, fetch_ms, parse_ms, store_ms, total_ms, "slow feed refresh"
                    );
                } else {
                    debug!(
                        feed_id = feed.id,
                        provider,
                        fetch_ms,
                        parse_ms,
                        store_ms,
                        total_ms,
                        "feed unchanged (HTTP 304)"
                    );
                }
                Ok(RefreshOutcome {
                    provider,
                    not_modified: true,
                    fetch_ms,
                    parse_ms,
                    store_ms,
                    total_ms,
                    items_upserted: 0,
                })
            }
            FeedFetchOutcome::Fetched {
                body,
                etag,
                last_modified,
                final_url,
            } => {
                let parse_start = Instant::now();
                let parsed = tokio::task::spawn_blocking(move || parse_feed(&body))
                    .await
                    .map_err(|err| {
                        SyndicrateError::Parse(format!("feed parser task failed: {err}"))
                    })??;
                let parse_ms = parse_start.elapsed().as_millis() as u64;
                let feed_id = feed.id;
                // Only overwrite user-supplied title if the stored title is still the raw URL placeholder.
                let new_title = if feed.title == feed.url {
                    parsed.title.clone()
                } else {
                    None
                };
                let updated_url = if final_url != feed.url {
                    Some(final_url)
                } else {
                    None
                };
                let store_start = Instant::now();
                let upserted = self
                    .run_store(move |store| {
                        store.record_fetch_metadata(
                            feed_id,
                            now,
                            FetchMetadataUpdate {
                                etag: etag.as_deref(),
                                last_modified: last_modified.as_deref(),
                                title: new_title.as_deref(),
                                description: parsed.description.as_deref(),
                                site_url: parsed.site_url.as_deref(),
                                feed_type: Some(&parsed.feed_type),
                                podcastindex_id: None,
                                final_url: updated_url.as_deref(),
                            },
                        )?;
                        store.upsert_items(feed_id, &parsed.items, now)
                    })
                    .await?;
                let store_ms = store_start.elapsed().as_millis() as u64;
                let total_ms = total_start.elapsed().as_millis() as u64;
                if total_ms >= SLOW_OP_WARN_MS {
                    warn!(
                        feed_id = feed.id,
                        provider,
                        fetch_ms,
                        parse_ms,
                        store_ms,
                        total_ms,
                        items = upserted,
                        "slow feed refresh"
                    );
                } else {
                    debug!(
                        feed_id = feed.id,
                        provider,
                        fetch_ms,
                        parse_ms,
                        store_ms,
                        total_ms,
                        items = upserted,
                        "feed refreshed"
                    );
                }
                Ok(RefreshOutcome {
                    provider,
                    not_modified: false,
                    fetch_ms,
                    parse_ms,
                    store_ms,
                    total_ms,
                    items_upserted: upserted,
                })
            }
        }
    }
}

struct RefreshOutcome {
    provider: &'static str,
    not_modified: bool,
    fetch_ms: u64,
    parse_ms: u64,
    store_ms: u64,
    total_ms: u64,
    items_upserted: usize,
}
