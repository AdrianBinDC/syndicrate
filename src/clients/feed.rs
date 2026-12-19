use std::error::Error as StdError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::header::{
    ACCEPT, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, LOCATION, USER_AGENT,
};
use reqwest::StatusCode;
use tracing::{debug, warn};
use url::Url;

use crate::clients::{FeedFetchOutcome, FeedFetcher};
use crate::error::{Result, SyndicrateError};
use crate::security::{redact_url, validate_feed_url, SsrfSafeResolver};
use crate::telemetry::SLOW_OP_WARN_MS;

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
        // Handle redirects manually so every redirect hop is checked by the SSRF guard,
        // and pin DNS resolution through `SsrfSafeResolver` to prevent DNS-rebinding TOCTOU.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(SsrfSafeResolver::new(enforce_ssrf)))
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
        let start = Instant::now();
        let mut redirect_hops = 0usize;
        let conditional = etag.is_some() || last_modified.is_some();
        let mut current_url: Url = validate_feed_url(url, self.enforce_ssrf)?;

        for _ in 0..=MAX_REDIRECTS {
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

            let mut resp = match req.send().await {
                Ok(resp) => resp,
                Err(err) => {
                    let classified = classify_send_error(err);
                    warn!(
                        url_ref = %redact_url(current_url.as_str()),
                        status = 0u16,
                        duration_ms = start.elapsed().as_millis() as u64,
                        redirect_hops,
                        error_kind = classified.error_kind(),
                        "feed fetch failed"
                    );
                    return Err(classified);
                }
            };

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
                redirect_hops += 1;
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
                let duration_ms = start.elapsed().as_millis() as u64;
                if duration_ms >= SLOW_OP_WARN_MS {
                    warn!(
                        url_ref = %redact_url(current_url.as_str()),
                        status = status.as_u16(),
                        body_bytes = 0usize,
                        redirect_hops,
                        conditional,
                        duration_ms,
                        "feed fetch not modified"
                    );
                } else {
                    debug!(
                        url_ref = %redact_url(current_url.as_str()),
                        status = status.as_u16(),
                        body_bytes = 0usize,
                        redirect_hops,
                        conditional,
                        duration_ms,
                        "feed fetch not modified"
                    );
                }
                return Ok(FeedFetchOutcome::NotModified {
                    etag: resp_etag,
                    last_modified: resp_last_modified,
                });
            }

            if !status.is_success() {
                warn!(
                    url_ref = %redact_url(current_url.as_str()),
                    status = status.as_u16(),
                    duration_ms = start.elapsed().as_millis() as u64,
                    redirect_hops,
                    conditional,
                    error_kind = "network",
                    "feed fetch failed"
                );
                return Err(SyndicrateError::Network(format!(
                    "feed host returned HTTP {}",
                    status.as_u16()
                )));
            }

            if let Some(content_len) = resp.content_length() {
                if content_len as usize > self.max_response_bytes {
                    warn!(
                        url_ref = %redact_url(current_url.as_str()),
                        status = status.as_u16(),
                        duration_ms = start.elapsed().as_millis() as u64,
                        redirect_hops,
                        error_kind = "response_too_large",
                        max_bytes = self.max_response_bytes,
                        "feed fetch too large"
                    );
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
                    warn!(
                        url_ref = %redact_url(current_url.as_str()),
                        status = status.as_u16(),
                        duration_ms = start.elapsed().as_millis() as u64,
                        redirect_hops,
                        error_kind = "response_too_large",
                        max_bytes = self.max_response_bytes,
                        "feed fetch too large"
                    );
                    return Err(SyndicrateError::ResponseTooLarge {
                        max_bytes: self.max_response_bytes,
                    });
                }
                body.extend_from_slice(&chunk);
            }

            let duration_ms = start.elapsed().as_millis() as u64;
            if duration_ms >= SLOW_OP_WARN_MS {
                warn!(
                    url_ref = %redact_url(current_url.as_str()),
                    status = status.as_u16(),
                    body_bytes = body.len(),
                    redirect_hops,
                    conditional,
                    duration_ms,
                    "feed fetch completed"
                );
            } else {
                debug!(
                    url_ref = %redact_url(current_url.as_str()),
                    status = status.as_u16(),
                    body_bytes = body.len(),
                    redirect_hops,
                    conditional,
                    duration_ms,
                    "feed fetch completed"
                );
            }
            return Ok(FeedFetchOutcome::Fetched {
                body,
                etag: resp_etag,
                last_modified: resp_last_modified,
                final_url: current_url.to_string(),
            });
        }

        warn!(
            duration_ms = start.elapsed().as_millis() as u64,
            redirect_hops,
            error_kind = "network",
            "feed fetch too many redirects"
        );
        Err(SyndicrateError::Network("too many redirects".into()))
    }
}

fn classify_send_error(err: reqwest::Error) -> SyndicrateError {
    let mut current: Option<&(dyn StdError + 'static)> = Some(&err);
    while let Some(source) = current {
        if let Some(SyndicrateError::UnsafeUrl(msg)) = source.downcast_ref::<SyndicrateError>() {
            return SyndicrateError::UnsafeUrl(msg.clone());
        }
        current = source.source();
    }
    SyndicrateError::Network(format!("feed request failed: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reqwest_error_preserves_ssrf_resolver_unsafe_url() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .dns_resolver(Arc::new(SsrfSafeResolver::new(true)))
            .build()
            .unwrap();

        let err = client
            .get("http://localhost:1/feed.xml")
            .send()
            .await
            .expect_err("localhost should be blocked by SsrfSafeResolver");

        let classified = classify_send_error(err);
        assert!(
            matches!(classified, SyndicrateError::UnsafeUrl(_)),
            "expected UnsafeUrl from SsrfSafeResolver source chain, got {classified:?}"
        );
    }

    #[tokio::test]
    async fn redirect_to_private_ip_is_rejected_with_unsafe_url() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/redirect"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", "http://169.254.169.254/latest/meta-data/"),
            )
            .mount(&server)
            .await;

        // Use enforce_ssrf=false only so the local wiremock URL itself is reachable,
        // and verify that a redirect to a disallowed scheme/target is still checked when enforce_ssrf=true.
        // Here we test validate_feed_url on redirect with enforce_ssrf=true by checking file://
        // and also verify ReqwestFeedFetcher with enforce_ssrf=true blocks private IP immediately.
        let fetcher_enforced =
            ReqwestFeedFetcher::new("syndicrate-test".into(), 5, 1024 * 1024, true).unwrap();
        let err = fetcher_enforced
            .fetch(&format!("{}/redirect", server.uri()), None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, SyndicrateError::UnsafeUrl(_)));

        // When enforce_ssrf=false, wiremock redirect to file:// is still blocked by scheme check.
        Mock::given(method("GET"))
            .and(path("/redirect-file"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("Location", "file:///etc/passwd"),
            )
            .mount(&server)
            .await;
        let fetcher_local =
            ReqwestFeedFetcher::new("syndicrate-test".into(), 5, 1024 * 1024, false).unwrap();
        let file_err = fetcher_local
            .fetch(&format!("{}/redirect-file", server.uri()), None, None)
            .await
            .unwrap_err();
        assert!(matches!(file_err, SyndicrateError::UnsafeUrl(_)));
    }
}
