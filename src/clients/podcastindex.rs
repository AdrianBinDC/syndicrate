use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::header::USER_AGENT;
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use sha1::{Digest, Sha1};
use tracing::{debug, warn};

use crate::clients::{
    PodcastDirectory, PodcastEpisode, PodcastFeedLookup, PodcastPerson, PodcastSearchResponse,
    PodcastSearchResult, PodcastTranscript,
};
use crate::error::{Result, SyndicrateError};
use crate::parser::clean_text;
use crate::security::hash_identifier;

const MAX_SUMMARY_CHARS: usize = 1_000;
const MAX_CONTENT_CHARS: usize = 4_000;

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
    async fn signed_get(
        &self,
        endpoint: &str,
        query: &[(&str, String)],
    ) -> Result<reqwest::Response> {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| SyndicrateError::Network(format!("system clock error: {e}")))?
            .as_secs();
        let auth_hash = compute_auth_hash(&self.api_key, &self.api_secret, unix_secs);
        let url = format!("{}/{}", self.base_url, endpoint.trim_start_matches('/'));
        let send_start = Instant::now();

        match self
            .client
            .get(&url)
            .query(query)
            .header(USER_AGENT, &self.user_agent)
            .header("X-Auth-Key", &self.api_key)
            .header("X-Auth-Date", unix_secs.to_string())
            .header("Authorization", auth_hash)
            .send()
            .await
        {
            Ok(resp) => {
                debug!(
                    endpoint,
                    status = resp.status().as_u16(),
                    duration_ms = send_start.elapsed().as_millis() as u64,
                    "podcastindex request completed"
                );
                Ok(resp)
            }
            Err(e) => {
                warn!(
                    endpoint,
                    duration_ms = send_start.elapsed().as_millis() as u64,
                    error_kind = "network",
                    "podcastindex request failed"
                );
                Err(SyndicrateError::Network(format!(
                    "podcastindex request failed: {e}"
                )))
            }
        }
    }

    async fn signed_get_json<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        query: &[(&str, String)],
    ) -> Result<T> {
        let resp = self.signed_get(endpoint, query).await?;

        if !resp.status().is_success() {
            return Err(SyndicrateError::ProviderUnavailable(format!(
                "podcastindex returned HTTP {}",
                resp.status().as_u16()
            )));
        }

        resp.json::<T>()
            .await
            .map_err(|e| SyndicrateError::Parse(format!("podcastindex JSON parse failed: {e}")))
    }
}

#[derive(Debug, Deserialize)]
struct ApiSearchResponse {
    #[serde(default)]
    feeds: Vec<ApiFeed>,
}

#[derive(Debug, Deserialize)]
struct ApiFeedLookupResponse {
    #[serde(default)]
    feed: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ApiEpisodesResponse {
    #[serde(default)]
    items: Vec<ApiEpisode>,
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
    owner_name: Option<String>,
    artwork: Option<String>,
    image: Option<String>,
    itunes_id: Option<u64>,
    language: Option<String>,
    episode_count: Option<u64>,
    #[serde(default)]
    categories: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiTranscript {
    url: Option<String>,
    #[serde(rename = "type")]
    mime_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiPerson {
    name: Option<String>,
    role: Option<String>,
    group: Option<String>,
    href: Option<String>,
    img: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiEpisode {
    id: Option<u64>,
    guid: Option<String>,
    title: Option<String>,
    link: Option<String>,
    description: Option<String>,
    date_published: Option<i64>,
    enclosure_url: Option<String>,
    enclosure_type: Option<String>,
    duration: Option<i64>,
    season: Option<u64>,
    episode: Option<u64>,
    chapters_url: Option<String>,
    transcript_url: Option<String>,
    #[serde(default)]
    transcripts: Option<Vec<ApiTranscript>>,
    #[serde(default)]
    persons: Option<Vec<ApiPerson>>,
}

fn parse_feed_lookup(resp: ApiFeedLookupResponse) -> Result<Option<PodcastFeedLookup>> {
    let Some(val) = resp.feed else {
        return Ok(None);
    };
    // PodcastIndex returns `"feed": []` (empty JSON array) when a feed URL is not indexed.
    if !val.is_object() {
        return Ok(None);
    }
    let feed: ApiFeed = serde_json::from_value(val)
        .map_err(|e| SyndicrateError::Parse(format!("podcastindex feed parse failed: {e}")))?;
    let Some(podcastindex_id) = feed.id.filter(|&id| id > 0) else {
        return Ok(None);
    };
    let title = feed
        .title
        .map(|t| clean_text(&t, 300))
        .filter(|s| !s.is_empty());
    let description = feed
        .description
        .map(|d| clean_text(&d, MAX_SUMMARY_CHARS))
        .filter(|s| !s.is_empty());
    let site_url = feed.link.filter(|s| !s.trim().is_empty());
    let author = feed
        .author
        .or(feed.owner_name)
        .map(|a| clean_text(&a, 200))
        .filter(|s| !s.is_empty());
    Ok(Some(PodcastFeedLookup {
        podcastindex_id,
        title,
        description,
        site_url,
        author,
    }))
}

fn convert_episode(ep: ApiEpisode) -> PodcastEpisode {
    let title = ep
        .title
        .map(|t| clean_text(&t, 500))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(untitled)".to_string());
    let link = ep.link.filter(|s| !s.trim().is_empty());
    let raw_desc = ep.description.as_deref().unwrap_or("");
    let summary = {
        let cleaned = clean_text(raw_desc, MAX_SUMMARY_CHARS);
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    };
    let content_text = {
        let cleaned = clean_text(raw_desc, MAX_CONTENT_CHARS);
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    };
    let published_at = ep.date_published.filter(|&ts| ts > 0);
    let audio_url = ep.enclosure_url.filter(|s| !s.trim().is_empty());
    let audio_mime = ep.enclosure_type.filter(|s| !s.trim().is_empty());
    let duration_secs = ep
        .duration
        .and_then(|d| u64::try_from(d).ok())
        .filter(|&d| d > 0);
    let chapters_url = ep.chapters_url.filter(|s| !s.trim().is_empty());

    let mut transcripts: Vec<PodcastTranscript> = ep
        .transcripts
        .unwrap_or_default()
        .into_iter()
        .filter_map(|t| {
            let url = t.url?.trim().to_string();
            if url.is_empty() {
                return None;
            }
            Some(PodcastTranscript {
                url,
                mime_type: t
                    .mime_type
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty()),
            })
        })
        .collect();
    if transcripts.is_empty() {
        if let Some(url) = ep
            .transcript_url
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
        {
            transcripts.push(PodcastTranscript {
                url,
                mime_type: None,
            });
        }
    }

    let persons: Vec<PodcastPerson> = ep
        .persons
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| {
            let name = p
                .name
                .map(|n| clean_text(&n, 200))
                .filter(|n| !n.is_empty())?;
            Some(PodcastPerson {
                name,
                role: p
                    .role
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                group: p
                    .group
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                href: p
                    .href
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                img: p
                    .img
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            })
        })
        .collect();

    let author = persons
        .iter()
        .find(|p| {
            p.role
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case("host"))
        })
        .or_else(|| persons.first())
        .map(|p| p.name.clone());

    let guid = ep
        .guid
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .or_else(|| ep.id.map(|id| format!("pi:{id}")))
        .or_else(|| audio_url.clone())
        .or_else(|| link.clone())
        .unwrap_or_else(|| {
            format!(
                "gen:{}",
                hash_identifier(&format!("{}:{}", title, published_at.unwrap_or_default()))
            )
        });

    PodcastEpisode {
        guid,
        title,
        link,
        author,
        summary,
        content_text,
        published_at,
        audio_url,
        audio_mime,
        duration_secs,
        chapters_url,
        transcripts,
        persons,
        season: ep.season.filter(|&s| s > 0),
        episode_number: ep.episode.filter(|&e| e > 0),
    }
}

#[async_trait]
impl PodcastDirectory for PodcastIndexClient {
    async fn search(&self, query: &str, max_results: usize) -> Result<PodcastSearchResponse> {
        let start = Instant::now();
        let max_str = max_results.clamp(1, 50).to_string();
        let params = [
            ("q", query.to_string()),
            ("max", max_str),
            ("similar", "true".to_string()),
            ("fulltext", "true".to_string()),
        ];
        let body: ApiSearchResponse = self.signed_get_json("search/byterm", &params).await?;

        let results: Vec<PodcastSearchResult> = body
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

        debug!(
            result_count = results.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "podcastindex search completed"
        );
        Ok(PodcastSearchResponse {
            provider: "podcastindex".to_string(),
            fallback_used: false,
            results,
        })
    }

    fn supports_episode_lookup(&self) -> bool {
        true
    }

    async fn lookup_feed_by_url(&self, url: &str) -> Result<Option<PodcastFeedLookup>> {
        let start = Instant::now();
        let params = [("url", url.to_string())];
        let resp = self.signed_get("podcasts/byfeedurl", &params).await?;
        let status = resp.status();
        // PodcastIndex returns HTTP 400 (or 404) when a feed URL is not indexed in its directory.
        if matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND) {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(SyndicrateError::ProviderUnavailable(format!(
                "podcastindex returned HTTP {}",
                status.as_u16()
            )));
        }
        let body: ApiFeedLookupResponse = resp
            .json()
            .await
            .map_err(|e| SyndicrateError::Parse(format!("podcastindex JSON parse failed: {e}")))?;
        let parsed = parse_feed_lookup(body)?;
        debug!(
            found = parsed.is_some(),
            duration_ms = start.elapsed().as_millis() as u64,
            "podcastindex feed lookup completed"
        );
        Ok(parsed)
    }

    async fn fetch_episodes_by_feed_id(
        &self,
        feed_id: u64,
        since: Option<i64>,
        max: usize,
    ) -> Result<Vec<PodcastEpisode>> {
        let start = Instant::now();
        let mut params = vec![
            ("id", feed_id.to_string()),
            ("max", max.clamp(1, 200).to_string()),
            ("fulltext", "true".to_string()),
        ];
        if let Some(since_ts) = since {
            params.push(("since", since_ts.to_string()));
        }
        let body: ApiEpisodesResponse = self.signed_get_json("episodes/byfeedid", &params).await?;
        let episodes: Vec<PodcastEpisode> = body.items.into_iter().map(convert_episode).collect();
        debug!(
            feed_id,
            requested_max = max,
            result_count = episodes.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "podcastindex episodes fetched"
        );
        Ok(episodes)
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

    #[test]
    fn parses_byfeedurl_quirks_and_episode_transcript_fallback() {
        // PodcastIndex returns `"feed": []` when not indexed
        let empty: ApiFeedLookupResponse =
            serde_json::from_str(r#"{"status":"true","feed":[]}"#).unwrap();
        assert_eq!(parse_feed_lookup(empty).unwrap(), None);

        let null_feed: ApiFeedLookupResponse =
            serde_json::from_str(r#"{"status":"false","feed":null}"#).unwrap();
        assert_eq!(parse_feed_lookup(null_feed).unwrap(), None);

        let valid: ApiFeedLookupResponse = serde_json::from_str(
            r#"{"status":"true","feed":{"id":75075,"title":"Show &amp; Tell","description":"<p>Hello &mdash; world</p>","link":"https://show.example","ownerName":"Host Name"}}"#,
        )
        .unwrap();
        let meta = parse_feed_lookup(valid).unwrap().unwrap();
        assert_eq!(meta.podcastindex_id, 75075);
        assert_eq!(meta.title.as_deref(), Some("Show & Tell"));
        assert_eq!(meta.description.as_deref(), Some("Hello — world"));
        assert_eq!(meta.author.as_deref(), Some("Host Name"));

        // Episode with transcriptUrl fallback, zero duration, and null transcripts/persons
        let ep: ApiEpisode = serde_json::from_str(
            r#"{
                "id": 1234,
                "guid": "",
                "title": "Ep 1",
                "description": "<p>Notes &rsquo;26</p>",
                "duration": 0,
                "transcriptUrl": "https://cdn.example/ep1.vtt",
                "transcripts": null,
                "persons": null
            }"#,
        )
        .unwrap();
        let converted = convert_episode(ep);
        assert_eq!(converted.guid, "pi:1234");
        assert_eq!(converted.duration_secs, None);
        assert_eq!(converted.transcripts.len(), 1);
        assert_eq!(converted.transcripts[0].url, "https://cdn.example/ep1.vtt");
        assert_eq!(converted.transcripts[0].mime_type, None);
        assert_eq!(converted.summary.as_deref(), Some("Notes ’26"));
    }
}
