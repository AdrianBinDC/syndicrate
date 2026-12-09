use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{
    ACCEPT, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, LOCATION, USER_AGENT,
};
use reqwest::StatusCode;
use url::Url;

use crate::clients::{FeedFetchOutcome, FeedFetcher};
use crate::error::{Result, SyndicrateError};
use crate::security::{resolve_and_validate_host, validate_feed_url};

const MAX_REDIRECTS: usize = 5;

#[derive(Clone)]
pub struct ReqwestFeedFetcher {
    client: reqwest::Client,
    user_agent: String,
    max_response_bytes: usize,
    enforce_ssrf: bool,
}

impl ReqwestFeedFetcher {
    pub fn new(
        user_agent: String,
        timeout_secs: u64,
        max_response_bytes: usize,
        enforce_ssrf: bool,
    ) -> Result<Self> {
        // Handle redirects manually so every redirect hop is checked by the SSRF guard.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| SyndicrateError::Network(format!("build http client: {e}")))?;
        Ok(Self {
            client,
            user_agent,
            max_response_bytes,
            enforce_ssrf,
        })
    }
}

#[async_trait]
impl FeedFetcher for ReqwestFeedFetcher {
    async fn fetch(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FeedFetchOutcome> {
        let mut current_url: Url = validate_feed_url(url, self.enforce_ssrf)?;

        for _ in 0..=MAX_REDIRECTS {
            resolve_and_validate_host(&current_url, self.enforce_ssrf).await?;

            let mut req = self
                .client
                .get(current_url.clone())
                .header(USER_AGENT, &self.user_agent)
                .header(
                    ACCEPT,
                    "application/rss+xml, application/atom+xml, application/feed+json, application/xml, text/xml;q=0.9, */*;q=0.8",
                );

            if let Some(tag) = etag.filter(|s| !s.is_empty()) {
                req = req.header(IF_NONE_MATCH, tag);
            }
            if let Some(lm) = last_modified.filter(|s| !s.is_empty()) {
                req = req.header(IF_MODIFIED_SINCE, lm);
            }

            let mut resp = req
                .send()
                .await
                .map_err(|e| SyndicrateError::Network(format!("feed request failed: {e}")))?;

            let status = resp.status();
            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        SyndicrateError::Network("redirect response missing Location header".into())
                    })?;
                let next = current_url.join(loc).map_err(|e| {
                    SyndicrateError::Network(format!("invalid redirect target: {e}"))
                })?;
                current_url = validate_feed_url(next.as_str(), self.enforce_ssrf)?;
                continue;
            }

            let resp_etag = resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let resp_last_modified = resp
                .headers()
                .get(LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());

            if status == StatusCode::NOT_MODIFIED {
                return Ok(FeedFetchOutcome::NotModified {
                    etag: resp_etag,
                    last_modified: resp_last_modified,
                });
            }

            if !status.is_success() {
                return Err(SyndicrateError::Network(format!(
                    "feed host returned HTTP {}",
                    status.as_u16()
                )));
            }

            if let Some(content_len) = resp.content_length() {
                if content_len as usize > self.max_response_bytes {
                    return Err(SyndicrateError::ResponseTooLarge {
                        max_bytes: self.max_response_bytes,
                    });
                }
            }

            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| SyndicrateError::Network(format!("read feed body: {e}")))?
            {
                if body.len().saturating_add(chunk.len()) > self.max_response_bytes {
                    return Err(SyndicrateError::ResponseTooLarge {
                        max_bytes: self.max_response_bytes,
                    });
                }
                body.extend_from_slice(&chunk);
            }

            return Ok(FeedFetchOutcome::Fetched {
                body,
                etag: resp_etag,
                last_modified: resp_last_modified,
                final_url: current_url.to_string(),
            });
        }

        Err(SyndicrateError::Network("too many redirects".into()))
    }
}
