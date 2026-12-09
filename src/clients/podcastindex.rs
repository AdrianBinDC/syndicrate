use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::header::USER_AGENT;
use serde::Deserialize;
use serde_json::Value;
use sha1::{Digest, Sha1};

use crate::clients::{PodcastDirectory, PodcastSearchResponse, PodcastSearchResult};
use crate::error::{Result, SyndicrateError};

/// Compute the PodcastIndex API v1.0 SHA-1 authorization header:
/// lowercase hex of `sha1(api_key + api_secret + unix_timestamp_secs)`.
pub fn compute_auth_hash(api_key: &str, api_secret: &str, unix_secs: u64) -> String {
    let data = format!("{api_key}{api_secret}{unix_secs}");
    let mut hasher = Sha1::new();
    hasher.update(data.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(40);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[derive(Clone)]
pub struct PodcastIndexClient {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    api_secret: String,
    user_agent: String,
}

impl PodcastIndexClient {
    pub fn new(
        base_url: String,
        api_key: String,
        api_secret: String,
        user_agent: String,
        timeout_secs: u64,
    ) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .map_err(|e| SyndicrateError::Network(format!("build podcastindex client: {e}")))?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            api_secret,
            user_agent,
        })
    }
}

#[derive(Debug, Deserialize)]
struct ApiSearchResponse {
    #[serde(default)]
    feeds: Vec<ApiFeed>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiFeed {
    id: Option<u64>,
    title: Option<String>,
    url: Option<String>,
    link: Option<String>,
    description: Option<String>,
    author: Option<String>,
    artwork: Option<String>,
    image: Option<String>,
    itunes_id: Option<u64>,
    language: Option<String>,
    episode_count: Option<u64>,
    #[serde(default)]
    categories: Option<Value>,
}

#[async_trait]
impl PodcastDirectory for PodcastIndexClient {
    async fn search(&self, query: &str, max_results: usize) -> Result<PodcastSearchResponse> {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| SyndicrateError::Network(format!("system clock error: {e}")))?
            .as_secs();
        let auth_hash = compute_auth_hash(&self.api_key, &self.api_secret, unix_secs);
        let url = format!("{}/search/byterm", self.base_url);
        let max_str = max_results.clamp(1, 50).to_string();

        let resp = self
            .client
            .get(&url)
            .query(&[("q", query), ("max", max_str.as_str())])
            .header(USER_AGENT, &self.user_agent)
            .header("X-Auth-Key", &self.api_key)
            .header("X-Auth-Date", unix_secs.to_string())
            .header("Authorization", auth_hash)
            .send()
            .await
            .map_err(|e| SyndicrateError::Network(format!("podcastindex request failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(SyndicrateError::ProviderUnavailable(format!(
                "podcastindex returned HTTP {}",
                resp.status().as_u16()
            )));
        }

        let body: ApiSearchResponse = resp
            .json()
            .await
            .map_err(|e| SyndicrateError::Parse(format!("podcastindex JSON parse failed: {e}")))?;

        let results = body
            .feeds
            .into_iter()
            .filter_map(|f| {
                let feed_url = f.url.filter(|u| !u.trim().is_empty())?;
                let title = f
                    .title
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| feed_url.clone());
                let mut categories: Vec<String> = match f.categories {
                    Some(Value::Object(map)) => map
                        .into_values()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .filter(|c| !c.trim().is_empty())
                        .collect(),
                    Some(Value::Array(arr)) => arr
                        .into_iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .filter(|c| !c.trim().is_empty())
                        .collect(),
                    _ => Vec::new(),
                };
                categories.sort();
                categories.dedup();
                Some(PodcastSearchResult {
                    title,
                    author: f.author.filter(|s| !s.trim().is_empty()),
                    feed_url,
                    description: f.description.filter(|s| !s.trim().is_empty()),
                    website_url: f.link.filter(|s| !s.trim().is_empty()),
                    artwork_url: f
                        .artwork
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| f.image.filter(|s| !s.trim().is_empty())),
                    categories,
                    episode_count: f.episode_count,
                    language: f.language.filter(|s| !s.trim().is_empty()),
                    itunes_id: f.itunes_id.filter(|&id| id > 0),
                    podcastindex_id: f.id,
                })
            })
            .collect();

        Ok(PodcastSearchResponse {
            provider: "podcastindex".to_string(),
            fallback_used: false,
            results,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_auth_matches_reference_example() {
        // Matches Podcastindex-org-Examples/rust-podcastindex-org-example formula:
        // sha1(api_key + api_secret + unix_secs) as lowercase hex.
        let hash = compute_auth_hash("my-key", "my-secret", 1_700_000_000);
        assert_eq!(hash.len(), 40);
        assert_eq!(hash, hash.to_ascii_lowercase());
        // Verified independently: sha1("my-keymy-secret1700000000")
        let mut expected = Sha1::new();
        expected.update(b"my-keymy-secret1700000000");
        let expected_hex: String = expected
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hash, expected_hex);
    }

    #[test]
    fn handles_podcastindex_openapi_quirks_for_categories_and_itunes_id() {
        let json = r#"{
            "status": "true",
            "feeds": [
                {
                    "id": 1,
                    "title": "Array Categories Show",
                    "url": "https://example.com/1.rss",
                    "itunesId": 0,
                    "categories": []
                },
                {
                    "id": 2,
                    "title": "Null Categories Show",
                    "url": "https://example.com/2.rss",
                    "itunesId": null,
                    "categories": null
                }
            ]
        }"#;
        let parsed: ApiSearchResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.feeds.len(), 2);
        assert_eq!(parsed.feeds[0].itunes_id.filter(|&id| id > 0), None);
        assert!(matches!(parsed.feeds[0].categories, Some(Value::Array(_))));
        assert!(parsed.feeds[1].categories.is_none());
    }
}
