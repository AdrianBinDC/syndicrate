pub mod apple;
pub mod feed;
pub mod podcastindex;

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tracing::warn;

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PodcastSearchResponse {
    pub provider: String,
    pub fallback_used: bool,
    pub results: Vec<PodcastSearchResult>,
}

#[async_trait]
pub trait PodcastDirectory: Send + Sync {
    async fn search(&self, query: &str, max_results: usize) -> Result<PodcastSearchResponse>;
}

/// Podcast directory that tries PodcastIndex first and falls back to Apple iTunes Search API.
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
            match primary.search(query, max_results).await {
                Ok(resp) => {
                    self.telemetry.record_provider_call("podcastindex");
                    return Ok(resp);
                }
                Err(err) => {
                    // Never log search query or credentials.
                    warn!(
                        provider = "podcastindex",
                        error = %err,
                        "primary podcast directory failed; falling back to apple"
                    );
                    self.telemetry.record_provider_fallback();
                }
            }
        } else {
            self.telemetry.record_provider_fallback();
        }

        let mut resp = self
            .fallback
            .search(query, max_results)
            .await
            .map_err(|e| {
                SyndicrateError::ProviderUnavailable(format!(
                    "podcast search failed on fallback provider: {e}"
                ))
            })?;
        resp.fallback_used = true;
        self.telemetry.record_provider_call("apple");
        Ok(resp)
    }
}
