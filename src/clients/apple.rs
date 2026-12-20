use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::header::USER_AGENT;
use serde::Deserialize;
use tracing::{debug, warn};

use crate::clients::{PodcastDirectory, PodcastSearchResponse, PodcastSearchResult};
use crate::error::{Result, SyndicrateError};

#[derive(Clone)]
pub struct ApplePodcastsClient {
    client: reqwest::Client,
    base_url: String,
    user_agent: String,
}

impl ApplePodcastsClient {
    pub fn new(base_url: String, user_agent: String, timeout_secs: u64) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .map_err(|e| SyndicrateError::Network(format!("build apple client: {e}")))?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            user_agent,
        })
    }
}

#[derive(Debug, Deserialize)]
struct ItunesSearchResponse {
    #[serde(default)]
    results: Vec<ItunesPodcast>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItunesPodcast {
    collection_id: Option<u64>,
    collection_name: Option<String>,
    artist_name: Option<String>,
    feed_url: Option<String>,
    collection_view_url: Option<String>,
    artwork_url600: Option<String>,
    artwork_url100: Option<String>,
    track_count: Option<u64>,
    #[serde(default)]
    genres: Vec<String>,
}

#[async_trait]
impl PodcastDirectory for ApplePodcastsClient {
    async fn search(&self, query: &str, max_results: usize) -> Result<PodcastSearchResponse> {
        let start = Instant::now();
        let url = format!("{}/search", self.base_url);
        let limit_str = max_results.clamp(1, 50).to_string();

        let resp = match self
            .client
            .get(&url)
            .query(&[
                ("media", "podcast"),
                ("entity", "podcast"),
                ("term", query),
                ("limit", limit_str.as_str()),
            ])
            .header(USER_AGENT, &self.user_agent)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                warn!(
                    duration_ms = start.elapsed().as_millis() as u64,
                    error_kind = "network",
                    "apple search failed"
                );
                return Err(SyndicrateError::Network(format!(
                    "apple search request failed: {e}"
                )));
            }
        };

        if !resp.status().is_success() {
            warn!(
                status = resp.status().as_u16(),
                duration_ms = start.elapsed().as_millis() as u64,
                error_kind = "provider_unavailable",
                "apple search failed"
            );
            return Err(SyndicrateError::ProviderUnavailable(format!(
                "apple podcast search returned HTTP {}",
                resp.status().as_u16()
            )));
        }

        let body: ItunesSearchResponse = match resp.json().await {
            Ok(body) => body,
            Err(e) => {
                warn!(
                    duration_ms = start.elapsed().as_millis() as u64,
                    error_kind = "parse",
                    "apple search failed"
                );
                return Err(SyndicrateError::Parse(format!(
                    "apple JSON parse failed: {e}"
                )));
            }
        };

        let results: Vec<PodcastSearchResult> = body
            .results
            .into_iter()
            .filter_map(|p| {
                let feed_url = p.feed_url.filter(|u| !u.trim().is_empty())?;
                let title = p
                    .collection_name
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| feed_url.clone());
                let categories = p
                    .genres
                    .into_iter()
                    .filter(|g| !g.trim().is_empty() && g != "Podcasts")
                    .collect();
                Some(PodcastSearchResult {
                    title,
                    author: p.artist_name.filter(|s| !s.trim().is_empty()),
                    feed_url,
                    description: None,
                    website_url: p.collection_view_url.filter(|s| !s.trim().is_empty()),
                    artwork_url: p
                        .artwork_url600
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| p.artwork_url100.filter(|s| !s.trim().is_empty())),
                    categories,
                    episode_count: p.track_count,
                    language: None,
                    itunes_id: p.collection_id,
                    podcastindex_id: None,
                })
            })
            .collect();

        debug!(
            result_count = results.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "apple search completed"
        );
        Ok(PodcastSearchResponse {
            provider: "apple".to_string(),
            fallback_used: false,
            results,
        })
    }
}
