pub mod apple;
pub mod feed;
pub mod podcastindex;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::error::{Result, SyndicrateError};
use crate::telemetry::Telemetry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedFetchOutcome {
    NotModified {
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Fetched {
        body: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
        final_url: String,
    },
}

#[async_trait]
pub trait FeedFetcher: Send + Sync {
    async fn fetch(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FeedFetchOutcome>;
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct PodcastSearchResult {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub feed_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub website_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub itunes_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub podcastindex_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct PodcastTranscript {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct PodcastPerson {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub img: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PodcastFeedLookup {
    pub podcastindex_id: u64,
    pub title: Option<String>,
    pub description: Option<String>,
    pub site_url: Option<String>,
    pub author: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PodcastEpisode {
    pub guid: String,
    pub title: String,
    pub link: Option<String>,
    pub author: Option<String>,
    pub summary: Option<String>,
    pub content_text: Option<String>,
    pub published_at: Option<i64>,
    pub audio_url: Option<String>,
    pub audio_mime: Option<String>,
    pub duration_secs: Option<u64>,
    pub chapters_url: Option<String>,
    pub transcripts: Vec<PodcastTranscript>,
    pub persons: Vec<PodcastPerson>,
    pub season: Option<u64>,
    pub episode_number: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PodcastSearchResponse {
    pub provider: String,
    pub fallback_used: bool,
    pub results: Vec<PodcastSearchResult>,
}

#[async_trait]
pub trait PodcastDirectory: Send + Sync {
    async fn search(&self, query: &str, max_results: usize) -> Result<PodcastSearchResponse>;

    /// Whether this directory supports feed metadata & episode lookup (`/podcasts/byfeedurl`, `/episodes/byfeedid`).
    fn supports_episode_lookup(&self) -> bool {
        false
    }

    /// Look up podcast metadata by RSS feed URL. Returns `Ok(None)` if not indexed.
    async fn lookup_feed_by_url(&self, _url: &str) -> Result<Option<PodcastFeedLookup>> {
        Ok(None)
    }

    /// Fetch recent episodes by PodcastIndex feed ID (including Podcasting 2.0 metadata).
    async fn fetch_episodes_by_feed_id(
        &self,
        _feed_id: u64,
        _since: Option<i64>,
        _max: usize,
    ) -> Result<Vec<PodcastEpisode>> {
        Ok(Vec::new())
    }
}

/// Normalize a podcast feed URL for case- and trailing-slash-insensitive deduplication.
fn normalize_feed_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Podcast directory that tries PodcastIndex first and falls back to or supplements sparse results
/// with Apple iTunes Search API.
pub struct FallbackPodcastDirectory {
    primary: Option<Arc<dyn PodcastDirectory>>,
    fallback: Arc<dyn PodcastDirectory>,
    telemetry: Arc<Telemetry>,
}

impl FallbackPodcastDirectory {
    pub fn new(
        primary: Option<Arc<dyn PodcastDirectory>>,
        fallback: Arc<dyn PodcastDirectory>,
        telemetry: Arc<Telemetry>,
    ) -> Self {
        Self {
            primary,
            fallback,
            telemetry,
        }
    }
}

#[async_trait]
impl PodcastDirectory for FallbackPodcastDirectory {
    async fn search(&self, query: &str, max_results: usize) -> Result<PodcastSearchResponse> {
        if let Some(primary) = &self.primary {
            let primary_start = Instant::now();
            match primary.search(query, max_results).await {
                Ok(mut resp) => {
                    debug!(
                        provider = "podcastindex",
                        duration_ms = primary_start.elapsed().as_millis() as u64,
                        result_count = resp.results.len(),
                        "podcast search primary completed"
                    );
                    self.telemetry.record_provider_call("podcastindex");
                    if resp.results.len() < max_results {
                        let primary_count = resp.results.len();
                        let supplement_start = Instant::now();
                        match self.fallback.search(query, max_results).await {
                            Ok(apple_resp) => {
                                let apple_result_count = apple_resp.results.len();
                                let mut seen: HashSet<String> = resp
                                    .results
                                    .iter()
                                    .map(|r| normalize_feed_url(&r.feed_url))
                                    .collect();
                                let mut appended = 0usize;
                                for candidate in apple_resp.results {
                                    if resp.results.len() >= max_results {
                                        break;
                                    }
                                    if seen.insert(normalize_feed_url(&candidate.feed_url)) {
                                        resp.results.push(candidate);
                                        appended += 1;
                                    }
                                }
                                if appended > 0 {
                                    self.telemetry.record_provider_call("apple");
                                    self.telemetry.record_provider_fallback();
                                    resp.fallback_used = true;
                                    resp.provider = if primary_count == 0 {
                                        "apple".to_string()
                                    } else {
                                        "podcastindex+apple".to_string()
                                    };
                                }
                                debug!(
                                    provider = "apple",
                                    duration_ms = supplement_start.elapsed().as_millis() as u64,
                                    result_count = apple_result_count,
                                    primary_count,
                                    appended,
                                    "podcast search supplement completed"
                                );
                            }
                            Err(err) => {
                                // Never log search query, URLs, or credentials.
                                let error_kind = match err {
                                    SyndicrateError::ProviderUnavailable(_) => {
                                        "provider_unavailable"
                                    }
                                    SyndicrateError::Network(_) => "network",
                                    SyndicrateError::Parse(_) => "parse",
                                    _ => "other",
                                };
                                debug!(
                                    provider = "apple",
                                    duration_ms = supplement_start.elapsed().as_millis() as u64,
                                    error_kind,
                                    primary_count,
                                    "apple supplement failed; returning primary results"
                                );
                            }
                        }
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    // Never log search query or credentials.
                    warn!(
                        provider = "podcastindex",
                        duration_ms = primary_start.elapsed().as_millis() as u64,
                        error = %err,
                        "primary podcast directory failed; falling back to apple"
                    );
                    self.telemetry.record_provider_fallback();
                }
            }
        } else {
            self.telemetry.record_provider_fallback();
        }

        let fallback_start = Instant::now();
        let mut resp = match self.fallback.search(query, max_results).await {
            Ok(resp) => resp,
            Err(e) => {
                return Err(SyndicrateError::ProviderUnavailable(format!(
                    "podcast search failed on fallback provider: {e}"
                )));
            }
        };
        debug!(
            provider = "apple",
            duration_ms = fallback_start.elapsed().as_millis() as u64,
            result_count = resp.results.len(),
            fallback_used = true,
            "podcast search fallback completed"
        );
        resp.fallback_used = true;
        self.telemetry.record_provider_call("apple");
        Ok(resp)
    }

    fn supports_episode_lookup(&self) -> bool {
        self.primary
            .as_ref()
            .is_some_and(|p| p.supports_episode_lookup())
    }

    async fn lookup_feed_by_url(&self, url: &str) -> Result<Option<PodcastFeedLookup>> {
        let Some(primary) = &self.primary else {
            return Ok(None);
        };
        let start = Instant::now();
        let res = primary.lookup_feed_by_url(url).await;
        if let Ok(found) = &res {
            debug!(
                provider = "podcastindex",
                duration_ms = start.elapsed().as_millis() as u64,
                found = found.is_some(),
                "podcast feed lookup completed"
            );
            self.telemetry.record_provider_call("podcastindex");
        }
        res
    }

    async fn fetch_episodes_by_feed_id(
        &self,
        feed_id: u64,
        since: Option<i64>,
        max: usize,
    ) -> Result<Vec<PodcastEpisode>> {
        let Some(primary) = &self.primary else {
            return Ok(Vec::new());
        };
        let start = Instant::now();
        let res = primary.fetch_episodes_by_feed_id(feed_id, since, max).await;
        if let Ok(results) = &res {
            debug!(
                provider = "podcastindex",
                feed_id,
                result_count = results.len(),
                duration_ms = start.elapsed().as_millis() as u64,
                "podcast episodes fetched"
            );
            self.telemetry.record_provider_call("podcastindex");
        }
        res
    }
}
