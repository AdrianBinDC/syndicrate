use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use http::Request;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams, ResourceContents};
use serde_json::json;
use tower::ServiceExt;
use wiremock::matchers::{header, header_exists, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use syndicrate::clients::apple::ApplePodcastsClient;
use syndicrate::clients::feed::ReqwestFeedFetcher;
use syndicrate::clients::podcastindex::{compute_auth_hash, PodcastIndexClient};
use syndicrate::clients::{FallbackPodcastDirectory, PodcastDirectory};
use syndicrate::config::Config;
use syndicrate::error::SyndicrateError;
use syndicrate::http::{build_router, build_router_with_auth, serve_http_with_shutdown};
use syndicrate::server::SyndicrateServer;
use syndicrate::service::{Clock, SyndicrateService};
use syndicrate::store::{Store, UpdateFeedPatch};
use syndicrate::telemetry::Telemetry;

const RSS_PODCAST_V1: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
  <channel>
    <title>Systems Cast</title>
    <link>https://systemscast.example.com</link>
    <description>Deep dives into Rust and distributed systems.</description>
    <item>
      <guid>sys-001</guid>
      <title>Memory Safety in Practice</title>
      <link>https://systemscast.example.com/1</link>
      <author>Alice</author>
      <pubDate>Tue, 08 Dec 2026 10:00:00 GMT</pubDate>
      <description><![CDATA[<p>Exploring <b>borrow checker</b> patterns.</p>]]></description>
      <enclosure url="https://cdn.example.com/sys-001.mp3" length="50000" type="audio/mpeg" />
      <itunes:duration>2400</itunes:duration>
    </item>
  </channel>
</rss>"#;

const RSS_PODCAST_V2: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
  <channel>
    <title>Systems Cast</title>
    <link>https://systemscast.example.com</link>
    <description>Deep dives into Rust and distributed systems.</description>
    <item>
      <guid>sys-002</guid>
      <title>Zero-Copy Parsing with Tokio</title>
      <link>https://systemscast.example.com/2</link>
      <author>Alice</author>
      <pubDate>Tue, 08 Dec 2026 15:00:00 GMT</pubDate>
      <description><![CDATA[<p>Streaming bytes efficiently.</p>]]></description>
      <enclosure url="https://cdn.example.com/sys-002.mp3" length="60000" type="audio/mpeg" />
      <itunes:duration>1800</itunes:duration>
    </item>
    <item>
      <guid>sys-001</guid>
      <title>Memory Safety in Practice</title>
      <link>https://systemscast.example.com/1</link>
      <author>Alice</author>
      <pubDate>Tue, 08 Dec 2026 10:00:00 GMT</pubDate>
      <description><![CDATA[<p>Exploring <b>borrow checker</b> patterns.</p>]]></description>
      <enclosure url="https://cdn.example.com/sys-001.mp3" length="50000" type="audio/mpeg" />
      <itunes:duration>2400</itunes:duration>
    </item>
  </channel>
</rss>"#;

const ATOM_BLOG: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Kernel Notes</title>
  <link href="https://kernel.example.com/"/>
  <entry>
    <id>kn-1</id>
    <title>io_uring Schedulers</title>
    <link href="https://kernel.example.com/io-uring"/>
    <author><name>Bob</name></author>
    <updated>2026-12-08T12:00:00Z</updated>
    <summary>Low-latency Linux I/O with Rust bindings.</summary>
  </entry>
</feed>"#;

const JSON_FEED: &str = r#"{
  "version": "https://jsonfeed.org/version/1.1",
  "title": "Release Radar",
  "home_page_url": "https://releases.example.com/",
  "items": [
    {
      "id": "rel-1",
      "url": "https://releases.example.com/sqlite",
      "title": "SQLite FTS5 Tips",
      "content_text": "Fast full-text search inside embedded databases.",
      "date_published": "2026-12-08T09:00:00Z"
    }
  ]
}"#;

fn build_test_service(
    podcastindex_url: Option<String>,
    apple_url: String,
    enforce_ssrf: bool,
    max_response_bytes: usize,
    now_clock: Arc<AtomicI64>,
) -> (SyndicrateService, Arc<Telemetry>) {
    let config = Config {
        enforce_ssrf_guard: enforce_ssrf,
        max_response_bytes,
        freshness_ttl_secs: 1800, // 30 minutes
        retention_days: 30,
        user_agent: "syndicrate-test/0.1".to_string(),
        ..Default::default()
    };

    let telemetry = Arc::new(Telemetry::new(false));
    let store = Store::open_in_memory().unwrap();
    let fetcher = Arc::new(
        ReqwestFeedFetcher::new(
            config.user_agent.clone(),
            5,
            config.max_response_bytes,
            config.enforce_ssrf_guard,
        )
        .unwrap(),
    );

    let primary: Option<Arc<dyn PodcastDirectory>> = podcastindex_url.map(|base| {
        Arc::new(
            PodcastIndexClient::new(
                base,
                "test-pi-key".to_string(),
                "test-pi-secret".to_string(),
                config.user_agent.clone(),
                5,
            )
            .unwrap(),
        ) as Arc<dyn PodcastDirectory>
    });

    let fallback: Arc<dyn PodcastDirectory> =
        Arc::new(ApplePodcastsClient::new(apple_url, config.user_agent.clone(), 5).unwrap());

    let directory = Arc::new(FallbackPodcastDirectory::new(
        primary,
        fallback,
        Arc::clone(&telemetry),
    ));

    let clock_clone = Arc::clone(&now_clock);
    let clock: Clock = Arc::new(move || clock_clone.load(Ordering::SeqCst));

    let service = SyndicrateService::with_clock(
        config,
        store,
        fetcher,
        directory,
        Arc::clone(&telemetry),
        clock,
    );
    (service, telemetry)
}

#[tokio::test]
async fn podcastindex_primary_sends_valid_sha1_headers_and_caches_results() {
    let pi_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .and(query_param("q", "rust"))
        .and(query_param("max", "5"))
        .and(header("X-Auth-Key", "test-pi-key"))
        .and(header("User-Agent", "syndicrate-test/0.1"))
        .and(header_exists("X-Auth-Date"))
        .and(header_exists("Authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feeds": [
                {
                    "id": 4242,
                    "title": "Rustacean Station",
                    "url": "https://rustacean-station.org/podcast.rss",
                    "link": "https://rustacean-station.org",
                    "description": "Community Rust podcast",
                    "author": "Rust Community",
                    "artwork": "https://rustacean-station.org/art.png",
                    "itunesId": 1476444625,
                    "language": "en",
                    "episodeCount": 120,
                    "categories": { "102": "Technology", "105": "Software How-To" }
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(
        Some(pi_server.uri()),
        apple_server.uri(),
        false,
        1024 * 1024,
        clock,
    );

    // First search hits mocked PodcastIndex
    let first = service.search_podcasts("rust", 5, false).await.unwrap();
    assert_eq!(first.provider, "podcastindex");
    assert!(!first.fallback_used);
    assert!(!first.from_cache);
    assert_eq!(first.results.len(), 1);
    assert_eq!(first.results[0].title, "Rustacean Station");
    assert_eq!(first.results[0].podcastindex_id, Some(4242));

    // Verify exact SHA-1 signature header received by wiremock
    let received = pi_server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let auth_date: u64 = received[0]
        .headers
        .get("X-Auth-Date")
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let auth_header = received[0]
        .headers
        .get("Authorization")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(
        auth_header,
        compute_auth_hash("test-pi-key", "test-pi-secret", auth_date)
    );

    // Second identical search hits local SQLite cache (Mock::expect(1) verifies no second HTTP call)
    let second = service.search_podcasts("rust", 5, false).await.unwrap();
    assert!(second.from_cache);
    assert_eq!(second.provider, "podcastindex");
    assert_eq!(second.results, first.results);
}

#[tokio::test]
async fn podcast_search_falls_back_to_apple_on_podcastindex_failure_and_missing_creds() {
    let pi_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    // PodcastIndex returns 503 Service Unavailable
    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&pi_server)
        .await;

    // Apple iTunes Search returns valid results
    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("media", "podcast"))
        .and(query_param("entity", "podcast"))
        .and(query_param("term", "systems"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resultCount": 1,
            "results": [
                {
                    "collectionId": 999888,
                    "collectionName": "Oxide and Friends",
                    "artistName": "Oxide Computer",
                    "feedUrl": "https://feeds.transistor.fm/oxide-and-friends",
                    "collectionViewUrl": "https://podcasts.apple.com/podcast/id999888",
                    "artworkUrl600": "https://example.com/art600.jpg",
                    "trackCount": 200,
                    "genres": ["Technology", "Podcasts"]
                }
            ]
        })))
        .expect(2)
        .mount(&apple_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));

    // Case 1: PodcastIndex configured but fails -> falls back to Apple
    let (service_with_pi, _tel) = build_test_service(
        Some(pi_server.uri()),
        apple_server.uri(),
        false,
        1024 * 1024,
        Arc::clone(&clock),
    );
    let resp = service_with_pi
        .search_podcasts("systems", 5, false)
        .await
        .unwrap();
    assert_eq!(resp.provider, "apple");
    assert!(resp.fallback_used);
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].title, "Oxide and Friends");
    assert_eq!(resp.results[0].categories, vec!["Technology"]);

    let stats = service_with_pi.stats().await.unwrap();
    assert_eq!(stats.network.provider_fallbacks, 1);
    assert_eq!(stats.providers.get("apple"), Some(&1));

    // Case 2: No PodcastIndex credentials at all -> directly uses Apple fallback
    let (service_no_pi, _tel2) =
        build_test_service(None, apple_server.uri(), false, 1024 * 1024, clock);
    let resp2 = service_no_pi
        .search_podcasts("systems", 5, false)
        .await
        .unwrap();
    assert_eq!(resp2.provider, "apple");
    assert!(resp2.fallback_used);
    assert_eq!(resp2.results.len(), 1);
}

#[tokio::test]
async fn cache_first_conditional_304_refresh_stale_fallback_and_30_day_eviction() {
    let feed_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    // Initial fetch returns V1 with ETag + Last-Modified
    Mock::given(method("GET"))
        .and(path("/podcast.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("ETag", "\"v1-etag\"")
                .insert_header("Last-Modified", "Tue, 08 Dec 2026 10:00:00 GMT")
                .set_body_string(RSS_PODCAST_V1),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&feed_server)
        .await;

    // Next conditional GET with matching ETag returns 304 Not Modified
    Mock::given(method("GET"))
        .and(path("/podcast.xml"))
        .and(header("If-None-Match", "\"v1-etag\""))
        .and(header_exists("If-Modified-Since"))
        .respond_with(ResponseTemplate::new(304).insert_header("ETag", "\"v1-etag\""))
        .up_to_n_times(1)
        .with_priority(2)
        .mount(&feed_server)
        .await;

    // Third GET returns V2 with a new episode
    Mock::given(method("GET"))
        .and(path("/podcast.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("ETag", "\"v2-etag\"")
                .set_body_string(RSS_PODCAST_V2),
        )
        .up_to_n_times(1)
        .with_priority(3)
        .mount(&feed_server)
        .await;

    // Fourth GET simulates upstream outage (503) to test graceful stale-cache fallback
    Mock::given(method("GET"))
        .and(path("/podcast.xml"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(4)
        .mount(&feed_server)
        .await;

    let t0 = 1_796_700_000i64;
    let clock = Arc::new(AtomicI64::new(t0));
    let (service, _tel) = build_test_service(
        None,
        apple_server.uri(),
        false,
        1024 * 1024,
        Arc::clone(&clock),
    );

    let feed_url = format!("{}/podcast.xml", feed_server.uri());
    let feed = service
        .create_feed(
            feed_url,
            None,
            vec!["podcasts".into(), "rust".into()],
            None,
            true,
        )
        .await
        .unwrap();
    assert_eq!(feed.title, "Systems Cast");
    assert_eq!(feed.feed_type, "podcast");
    assert_eq!(feed.etag.as_deref(), Some("\"v1-etag\""));

    // Read within freshness TTL (t0 + 60s < 1800s): pure cache hit, zero extra HTTP calls
    clock.store(t0 + 60, Ordering::SeqCst);
    let r1 = service
        .read_feed(feed.id, 10, 0, None, None, false)
        .await
        .unwrap();
    assert!(r1.from_cache);
    assert!(!r1.not_modified);
    assert_eq!(r1.items.len(), 1);
    assert_eq!(
        r1.items[0].published_at_iso.as_deref(),
        Some("2026-12-08T10:00:00Z")
    );
    assert_eq!(
        r1.items[0].audio_url.as_deref(),
        Some("https://cdn.example.com/sys-001.mp3")
    );
    assert_eq!(feed_server.received_requests().await.unwrap().len(), 1);

    // Advance clock past freshness TTL (t0 + 2000s): triggers conditional GET -> 304 Not Modified
    clock.store(t0 + 2000, Ordering::SeqCst);
    let r2 = service
        .read_feed(feed.id, 10, 0, None, None, false)
        .await
        .unwrap();
    assert!(r2.from_cache);
    assert!(r2.not_modified);
    assert_eq!(r2.items.len(), 1);
    let reqs = feed_server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[1]
            .headers
            .get("If-Modified-Since")
            .unwrap()
            .to_str()
            .unwrap(),
        "Tue, 08 Dec 2026 10:00:00 GMT"
    );

    // Force refresh gets V2 with 2 episodes
    let r3 = service
        .read_feed(feed.id, 10, 0, None, None, true)
        .await
        .unwrap();
    assert!(!r3.from_cache);
    assert!(!r3.not_modified);
    assert_eq!(r3.items.len(), 2);
    assert_eq!(r3.items[0].guid, "sys-002");

    // Advance past freshness TTL again; upstream returns 503 -> serves stale cache gracefully!
    clock.store(t0 + 5000, Ordering::SeqCst);
    let r4 = service
        .read_feed(feed.id, 10, 0, None, None, false)
        .await
        .unwrap();
    assert!(r4.from_cache);
    assert!(r4.stale_fallback);
    assert_eq!(r4.items.len(), 2);

    // Advance 31 days past last cache time -> retention eviction clears expired items while keeping subscription!
    clock.store(t0 + 5000 + (31 * 86_400), Ordering::SeqCst);
    let evicted = service.purge_cache(false).await.unwrap();
    assert_eq!(evicted.items_deleted, 2);
    assert!(service.get_feed(feed.id).await.is_ok()); // Subscription preserved!

    let stats = service.stats().await.unwrap();
    assert_eq!(stats.cache.hits, 1);
    assert_eq!(stats.cache.conditional_304, 1);
    assert_eq!(stats.cache.evictions, 2);
    assert_eq!(stats.store.unwrap().feeds, 1);
}

#[tokio::test]
async fn multi_format_digest_fts5_search_and_crud_lifecycle() {
    let feed_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_PODCAST_V1))
        .mount(&feed_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/atom"))
        .respond_with(ResponseTemplate::new(200).set_body_string(ATOM_BLOG))
        .mount(&feed_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(JSON_FEED))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_740_000));
    let (service, _tel) = build_test_service(None, apple_server.uri(), false, 1024 * 1024, clock);

    let f_pod = service
        .create_feed(
            format!("{}/rss", feed_server.uri()),
            None,
            vec!["rust".into(), "podcasts".into()],
            None,
            true,
        )
        .await
        .unwrap();
    let f_atom = service
        .create_feed(
            format!("{}/atom", feed_server.uri()),
            None,
            vec!["rust".into(), "linux".into()],
            None,
            true,
        )
        .await
        .unwrap();
    let f_json = service
        .create_feed(
            format!("{}/json", feed_server.uri()),
            None,
            vec!["databases".into()],
            None,
            true,
        )
        .await
        .unwrap();

    assert_eq!(f_pod.feed_type, "podcast");
    assert_eq!(f_atom.feed_type, "atom");
    assert_eq!(f_json.feed_type, "json");

    // Digest filtered by tag "rust" returns items from podcast + atom, ordered newest first
    let digest = service
        .get_digest(Some("rust"), None, None, 10, 0, true)
        .await
        .unwrap();
    assert_eq!(digest.feeds_checked, 2);
    assert_eq!(digest.cache_hits, 2);
    assert_eq!(digest.items.len(), 2);
    assert_eq!(digest.items[0].item.guid, "kn-1"); // 12:00 UTC
    assert_eq!(digest.items[1].item.guid, "sys-001"); // 10:00 UTC

    // FTS5 search finds items across RSS/Atom/JSON feeds
    let hits = service
        .search_items("io_uring", None, Some("linux"), None, None, 10, 0)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].feed_id, f_atom.id);

    let db_hits = service
        .search_items("FTS5", None, None, None, None, 10, 0)
        .await
        .unwrap();
    assert_eq!(db_hits.len(), 1);
    assert_eq!(db_hits[0].feed_id, f_json.id);

    // Update feed tags and verify filtering updates
    let updated = service
        .update_feed(
            f_json.id,
            UpdateFeedPatch {
                title: Some("SQLite Radar".into()),
                tags: Some(vec!["rust".into(), "databases".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.title, "SQLite Radar");
    assert_eq!(
        service.list_feeds(Some("rust"), None).await.unwrap().len(),
        3
    );

    // Delete feed and verify items disappear from FTS5 search
    assert!(service.delete_feed(f_json.id).await.unwrap());
    assert!(service
        .search_items("FTS5", None, None, None, None, 10, 0)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn ssrf_guard_blocks_private_urls_and_malicious_redirects() {
    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(
        None,
        "http://127.0.0.1:1".to_string(),
        true, // SSRF guard ON
        1024 * 1024,
        clock,
    );

    for bad in [
        "http://127.0.0.1:8080/feed.xml",
        "http://169.254.169.254/latest/meta-data/",
        "http://localhost/rss",
        "file:///etc/passwd",
        "http://10.0.0.1/internal.xml",
    ] {
        let err = service
            .create_feed(bad.to_string(), None, vec![], None, false)
            .await
            .unwrap_err();
        assert!(
            matches!(err, SyndicrateError::UnsafeUrl(_)),
            "expected UnsafeUrl for {bad}, got {err:?}"
        );
    }

    let stats = service.stats().await.unwrap();
    assert_eq!(stats.security.ssrf_blocks, 5);

    // Also verify redirect handling: valid 301 updates feed URL, malicious redirect to file:// is blocked.
    let feed_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/old-path"))
        .respond_with(ResponseTemplate::new(301).insert_header("Location", "/new-path"))
        .mount(&feed_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/new-path"))
        .respond_with(ResponseTemplate::new(200).set_body_string(ATOM_BLOG))
        .mount(&feed_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/evil-redirect"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "file:///etc/passwd"))
        .mount(&feed_server)
        .await;

    let clock2 = Arc::new(AtomicI64::new(1_796_700_000));
    let (local_service, _t2) =
        build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock2);
    let redirected = local_service
        .create_feed(
            format!("{}/old-path", feed_server.uri()),
            None,
            vec![],
            None,
            true,
        )
        .await
        .unwrap();
    assert!(redirected.url.ends_with("/new-path"));

    let evil_err = local_service
        .create_feed(
            format!("{}/evil-redirect", feed_server.uri()),
            None,
            vec![],
            None,
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(evil_err, SyndicrateError::UnsafeUrl(_)));
}

#[tokio::test]
async fn rejects_oversized_and_malformed_feeds_with_clean_rollback() {
    let feed_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/huge"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(4096)))
        .mount(&feed_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/broken"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>not an rss feed</html>"))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(
        None,
        apple_server.uri(),
        false,
        2048, // 2 KiB cap
        clock,
    );

    let err_large = service
        .create_feed(
            format!("{}/huge", feed_server.uri()),
            None,
            vec![],
            None,
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_large,
        SyndicrateError::ResponseTooLarge { .. }
    ));

    let err_parse = service
        .create_feed(
            format!("{}/broken", feed_server.uri()),
            None,
            vec![],
            None,
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(err_parse, SyndicrateError::Parse(_)));

    // Neither failed feed left an orphan subscription behind
    assert!(service.list_feeds(None, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn privacy_preserving_telemetry_and_otlp_export_never_leak_pii() {
    let feed_server = MockServer::start().await;
    let otlp_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/private/secret-token-xyz987/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_PODCAST_V1))
        .mount(&feed_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/metrics"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&otlp_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, telemetry) =
        build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);

    let private_url = format!("{}/private/secret-token-xyz987/feed.xml", feed_server.uri());
    let feed = service
        .create_feed(
            private_url,
            Some("My Private Feed Title".into()),
            vec![],
            None,
            true,
        )
        .await
        .unwrap();
    let _ = service
        .read_feed(feed.id, 5, 0, None, None, false)
        .await
        .unwrap();

    // Verify local telemetry snapshot contains zero PII
    let stats_json = serde_json::to_string(&service.stats().await.unwrap()).unwrap();
    assert!(!stats_json.contains("secret-token-xyz987"));
    assert!(!stats_json.contains("My Private Feed Title"));
    assert!(!stats_json.contains("Systems Cast"));

    // Export OTLP JSON to mock collector and inspect the wire payload
    let client = reqwest::Client::new();
    let exported = telemetry
        .export_otlp(&client, &format!("{}/v1/metrics", otlp_server.uri()))
        .await;
    assert!(exported);

    let otlp_reqs = otlp_server.received_requests().await.unwrap();
    assert_eq!(otlp_reqs.len(), 1);
    let body = String::from_utf8(otlp_reqs[0].body.clone()).unwrap();
    assert!(body.contains("syndicrate.cache.hits"));
    assert!(body.contains("strict-aggregate-no-pii"));
    assert!(!body.contains("secret-token-xyz987"));
    assert!(!body.contains("My Private Feed Title"));
    assert!(!body.contains("Systems Cast"));
}

#[tokio::test]
async fn mcp_server_capabilities_resources_and_http_health_work() {
    let feed_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/atom"))
        .respond_with(ResponseTemplate::new(200).set_body_string(ATOM_BLOG))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);

    let feed = service
        .create_feed(
            format!("{}/atom", feed_server.uri()),
            None,
            vec!["tech".into()],
            None,
            true,
        )
        .await
        .unwrap();

    let server = SyndicrateServer::new(service);
    let info = server.get_info();
    assert_eq!(info.server_info.name, "syndicrate");
    assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
    assert!(info.capabilities.tools.is_some());
    assert!(info.capabilities.resources.is_some());
    assert!(info.capabilities.supports_skills());
    assert!(info.capabilities.supports_directory_read());
    assert!(info.instructions.as_deref().unwrap().contains("syndicrate"));

    // Test Streamable HTTP /health endpoint
    let app = build_router(server.clone());
    let req = Request::builder()
        .uri("/health")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), http::StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], br#"{"ok":true,"service":"syndicrate"}"#);

    // Exercise MCP Resource reading directly via duplex in-memory client/server session
    use rmcp::ServiceExt as RmcpServiceExt;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let client = ().serve(client_io).await.unwrap();
    let tools = client.list_all_tools().await.unwrap();
    let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "create_feed",
        "list_feeds",
        "get_feed",
        "update_feed",
        "delete_feed",
        "read_feed",
        "get_digest",
        "search_items",
        "search_podcasts",
        "purge_cache",
        "get_stats",
    ] {
        assert!(
            tool_names.contains(&expected),
            "missing tool {expected}: {tool_names:?}"
        );
    }

    let resources = client.list_all_resources().await.unwrap();
    let uris: Vec<&str> = resources.iter().map(|r| r.uri.as_str()).collect();
    assert!(uris.contains(&"rss://feeds"));
    assert!(uris.contains(&"rss://stats"));
    let expected_feed_uri = format!("rss://feeds/{}/items", feed.id);
    assert!(uris.contains(&expected_feed_uri.as_str()));

    let templates = client.list_all_resource_templates().await.unwrap();
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].uri_template, "rss://feeds/{id}/items");

    let read_res = client
        .read_resource(ReadResourceRequestParams::new(expected_feed_uri))
        .await
        .unwrap();
    assert_eq!(read_res.contents.len(), 1);
    match &read_res.contents[0] {
        ResourceContents::TextResourceContents {
            text, mime_type, ..
        } => {
            assert_eq!(mime_type.as_deref(), Some("application/json"));
            assert!(text.contains("io_uring Schedulers"));
        }
        other => panic!("unexpected resource content: {other:?}"),
    }

    // Exercise MCP tool execution over the JSON-RPC wire protocol
    let stats_call = client
        .call_tool(CallToolRequestParams::new("get_stats"))
        .await
        .unwrap();
    assert!(!stats_call.is_error.unwrap_or(false));
    let stats_json = serde_json::to_string(&stats_call.content).unwrap();
    assert!(stats_json.contains("strict-aggregate-no-pii"));

    let search_args = serde_json::json!({ "query": "io_uring" })
        .as_object()
        .cloned()
        .unwrap();
    let search_call = client
        .call_tool(CallToolRequestParams::new("search_items").with_arguments(search_args))
        .await
        .unwrap();
    assert!(!search_call.is_error.unwrap_or(false));
    let search_json = serde_json::to_string(&search_call.content).unwrap();
    assert!(search_json.contains("io_uring Schedulers"));

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn duplicate_create_feed_and_mcp_errors_preserve_context() {
    let feed_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/atom"))
        .respond_with(ResponseTemplate::new(200).set_body_string(ATOM_BLOG))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);
    let url = format!("{}/atom", feed_server.uri());

    service
        .create_feed(url.clone(), None, vec![], None, true)
        .await
        .unwrap();

    // Second subscription to the same URL should return a feed-specific Conflict error
    let dup_err = service
        .create_feed(url.clone(), None, vec![], None, false)
        .await
        .unwrap_err();
    match &dup_err {
        SyndicrateError::Conflict(msg) => {
            assert!(
                msg.contains("feed") && msg.contains("already subscribed"),
                "expected feed-specific conflict message, got: {msg:?}"
            );
            assert!(
                !msg.contains("unique key"),
                "should not leak generic SQLite wording: {msg:?}"
            );
        }
        other => panic!("expected SyndicrateError::Conflict, got {other:?}"),
    }

    let dup_mcp_err = rmcp::ErrorData::from(dup_err);
    assert!(
        dup_mcp_err.message.contains("already exists:")
            && dup_mcp_err
                .message
                .contains("feed URL is already subscribed"),
        "expected 'already exists:' prefix in MCP ErrorData, got: {:?}",
        dup_mcp_err.message
    );

    // Also verify MCP tool errors over JSON-RPC wire preserve context
    use rmcp::ServiceExt as RmcpServiceExt;
    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let client = ().serve(client_io).await.unwrap();

    let missing_args = serde_json::json!({ "feed_id": 999999 })
        .as_object()
        .cloned()
        .unwrap();
    let missing_err = client
        .call_tool(CallToolRequestParams::new("get_feed").with_arguments(missing_args))
        .await
        .unwrap_err();
    let missing_msg = missing_err.to_string();
    assert!(
        missing_msg.contains("not found: feed 999999"),
        "expected 'not found: feed 999999' over MCP wire, got: {missing_msg}"
    );

    let dup_args = serde_json::json!({ "url": url, "fetch_now": false })
        .as_object()
        .cloned()
        .unwrap();
    let dup_wire_err = client
        .call_tool(CallToolRequestParams::new("create_feed").with_arguments(dup_args))
        .await
        .unwrap_err();
    let dup_wire_msg = dup_wire_err.to_string();
    assert!(
        dup_wire_msg.contains("already exists: feed URL is already subscribed"),
        "expected 'already exists: feed URL is already subscribed' over MCP wire, got: {dup_wire_msg}"
    );

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn http_server_serves_health_and_shuts_down_gracefully_on_signal() {
    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(
        None,
        "http://127.0.0.1:1".to_string(),
        false,
        1024 * 1024,
        clock,
    );
    let server = SyndicrateServer::new(service);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server_handle = tokio::spawn(async move {
        serve_http_with_shutdown(listener, server, async {
            let _ = shutdown_rx.await;
        })
        .await
        .map_err(|e| e.to_string())
    });

    // Verify /health responds with 200 OK before shutdown.
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{addr}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert_eq!(body, r#"{"ok":true,"service":"syndicrate"}"#);

    // Trigger graceful shutdown and verify the server exits promptly.
    shutdown_tx.send(()).unwrap();
    let joined = tokio::time::timeout(Duration::from_secs(2), server_handle)
        .await
        .expect("HTTP server did not shut down within 2 seconds")
        .expect("HTTP server task panicked");
    assert_eq!(joined, Ok(()));
}

fn extract_tool_json(result: &rmcp::model::CallToolResult) -> serde_json::Value {
    assert!(!result.is_error.unwrap_or(false));
    let first = serde_json::to_value(
        result
            .content
            .first()
            .expect("expected content block from tool call"),
    )
    .unwrap();
    let text = first["text"]
        .as_str()
        .expect("expected text content block from tool call");
    assert!(
        !text.contains("\n  "),
        "expected compact JSON tool output without pretty indentation"
    );
    serde_json::from_str(text).expect("expected valid JSON payload in tool response")
}

#[tokio::test]
async fn mcp_digest_and_search_omit_content_text_by_default_and_support_include_content() {
    let feed_server = MockServer::start().await;
    let now = chrono::Utc::now();
    let published_rfc3339 = now.to_rfc3339();
    let rich_json_feed = json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Deep Dive Blog",
        "home_page_url": "https://deepdive.example.com/",
        "items": [
            {
                "id": "dd-1",
                "url": "https://deepdive.example.com/compact-payloads",
                "title": "Compact MCP Payloads",
                "summary": "Keep agent context lean by default.",
                "content_text": "Full article body containing unique keyword xylophone_benchmark for FTS5 testing.",
                "date_published": published_rfc3339
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/deepdive.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(rich_json_feed))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(now.timestamp()));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);
    service
        .create_feed(
            format!("{}/deepdive.json", feed_server.uri()),
            None,
            vec!["ergonomics".into()],
            None,
            true,
        )
        .await
        .unwrap();

    use rmcp::ServiceExt as RmcpServiceExt;
    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // 1. get_digest with default args omits content_text while preserving metadata & summary
    let digest_default = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("get_digest"))
            .await
            .unwrap(),
    );
    let digest_items = digest_default["items"].as_array().unwrap();
    assert_eq!(digest_items.len(), 1);
    let digest_item = &digest_items[0]["item"];
    assert_eq!(digest_item["title"], "Compact MCP Payloads");
    assert_eq!(
        digest_item["summary"],
        "Keep agent context lean by default."
    );
    assert_eq!(
        digest_item["link"],
        "https://deepdive.example.com/compact-payloads"
    );
    assert!(
        digest_item.get("content_text").is_none(),
        "expected get_digest default payload to omit content_text, got: {digest_item}"
    );

    // 2. get_digest with include_content: true returns full content_text
    let digest_full_args = json!({ "include_content": true })
        .as_object()
        .cloned()
        .unwrap();
    let digest_full = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("get_digest").with_arguments(digest_full_args))
            .await
            .unwrap(),
    );
    let digest_full_item = &digest_full["items"].as_array().unwrap()[0]["item"];
    assert!(
        digest_full_item["content_text"]
            .as_str()
            .unwrap_or_default()
            .contains("xylophone_benchmark"),
        "expected get_digest with include_content=true to include content_text, got: {digest_full_item}"
    );

    // 3. search_items with default args matches against content_text in FTS5 yet omits content_text in payload
    let search_default_args = json!({ "query": "xylophone_benchmark" })
        .as_object()
        .cloned()
        .unwrap();
    let search_default = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("search_items").with_arguments(search_default_args),
            )
            .await
            .unwrap(),
    );
    let search_items = search_default["items"].as_array().unwrap();
    assert_eq!(search_items.len(), 1);
    let search_item = &search_items[0]["item"];
    assert_eq!(search_item["title"], "Compact MCP Payloads");
    assert_eq!(
        search_item["summary"],
        "Keep agent context lean by default."
    );
    assert_eq!(
        search_item["link"],
        "https://deepdive.example.com/compact-payloads"
    );
    assert!(
        search_item.get("content_text").is_none(),
        "expected search_items default payload to omit content_text, got: {search_item}"
    );

    // 4. search_items with include_content: true includes content_text
    let search_full_args = json!({ "query": "xylophone_benchmark", "include_content": true })
        .as_object()
        .cloned()
        .unwrap();
    let search_full = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("search_items").with_arguments(search_full_args))
            .await
            .unwrap(),
    );
    let search_full_item = &search_full["items"].as_array().unwrap()[0]["item"];
    assert!(
        search_full_item["content_text"]
            .as_str()
            .unwrap_or_default()
            .contains("xylophone_benchmark"),
        "expected search_items with include_content=true to include content_text, got: {search_full_item}"
    );

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn mcp_tool_schemas_document_relative_since_and_purge_cache_validator_reset() {
    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(
        None,
        "http://127.0.0.1:1".to_string(),
        false,
        1024 * 1024,
        clock,
    );

    use rmcp::ServiceExt as RmcpServiceExt;
    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    let tools = client.list_all_tools().await.unwrap();
    let find_tool = |name: &str| -> serde_json::Value {
        let tool = tools
            .iter()
            .find(|t| t.name.as_ref() == name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        serde_json::to_value(tool).unwrap()
    };

    // read_feed.since documents relative windows like "24h" / "7d"
    let read_feed = find_tool("read_feed");
    let read_since_desc = read_feed["inputSchema"]["properties"]["since"]["description"]
        .as_str()
        .unwrap_or_default();
    assert!(
        read_since_desc.contains("24h") && read_since_desc.contains("7d"),
        "expected read_feed.since description to mention relative windows like 24h / 7d, got: {read_since_desc:?}"
    );

    // purge_cache tool and `all` property document ETag/Last-Modified validator reset
    let purge_cache = find_tool("purge_cache");
    let purge_tool_desc = purge_cache["description"].as_str().unwrap_or_default();
    let purge_all_desc = purge_cache["inputSchema"]["properties"]["all"]["description"]
        .as_str()
        .unwrap_or_default();
    assert!(
        purge_tool_desc.contains("ETag") && purge_tool_desc.contains("Last-Modified"),
        "expected purge_cache tool description to document ETag/Last-Modified reset, got: {purge_tool_desc:?}"
    );
    assert!(
        purge_all_desc.contains("ETag") && purge_all_desc.contains("Last-Modified"),
        "expected purge_cache.all description to document ETag/Last-Modified reset, got: {purge_all_desc:?}"
    );

    // get_digest, search_items, read_feed, and preview_feed expose include_content, include_summary, and until
    for tool_name in ["get_digest", "search_items", "read_feed", "preview_feed"] {
        let tool = find_tool(tool_name);
        let props = &tool["inputSchema"]["properties"];

        let content_prop = &props["include_content"];
        assert_eq!(
            content_prop["type"].as_str(),
            Some("boolean"),
            "expected {tool_name}.include_content to be a boolean schema property, got: {content_prop}"
        );
        assert!(
            content_prop["description"]
                .as_str()
                .unwrap_or_default()
                .contains("content_text"),
            "expected {tool_name}.include_content description to mention content_text, got: {content_prop}"
        );

        let summary_prop = &props["include_summary"];
        assert_eq!(
            summary_prop["type"].as_str(),
            Some("boolean"),
            "expected {tool_name}.include_summary to be a boolean schema property, got: {summary_prop}"
        );

        assert!(
            props.get("until").is_some(),
            "expected {tool_name} to expose 'until' property"
        );
    }

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn mcp_compact_payloads_iso_timestamps_read_feed_parity_and_date_bounds() {
    let feed_server = MockServer::start().await;
    let rich_json_feed = json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Apple Dispatch",
        "home_page_url": "https://apple-dispatch.example.com/",
        "items": [
            {
                "id": "ad-new",
                "url": "https://apple-dispatch.example.com/dec9",
                "title": "Dec 9 EST Story",
                "summary": "Summary for Dec 9 story.",
                "content_text": "Full body for Dec 9 story.",
                "date_published": "2026-12-09T15:00:00Z"
            },
            {
                "id": "ad-old",
                "url": "https://apple-dispatch.example.com/dec8",
                "title": "Dec 8 EST Story",
                "summary": "Summary for Dec 8 story.",
                "content_text": "Full body for Dec 8 story.",
                "date_published": "2026-12-09T03:00:00Z" // 2026-12-08 22:00 EST
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/apple.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(rich_json_feed))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_859_000));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);
    let feed = service
        .create_feed(
            format!("{}/apple.json", feed_server.uri()),
            None,
            vec!["apple".into()],
            None,
            true,
        )
        .await
        .unwrap();

    use rmcp::ServiceExt as RmcpServiceExt;
    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // 1. read_feed defaults to include_content=false and includes published_at_iso + summary
    let read_default_args = json!({ "feed_id": feed.id }).as_object().cloned().unwrap();
    let read_default = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("read_feed").with_arguments(read_default_args))
            .await
            .unwrap(),
    );
    let read_items = read_default["items"].as_array().unwrap();
    assert_eq!(read_items.len(), 2);
    assert_eq!(read_items[0]["published_at_iso"], "2026-12-09T15:00:00Z");
    assert_eq!(read_items[0]["summary"], "Summary for Dec 9 story.");
    assert!(read_items[0].get("content_text").is_none());

    // 2. read_feed with include_content=true and include_summary=false
    let read_custom_args = json!({
        "feed_id": feed.id,
        "include_summary": false,
        "include_content": true
    })
    .as_object()
    .cloned()
    .unwrap();
    let read_custom = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("read_feed").with_arguments(read_custom_args))
            .await
            .unwrap(),
    );
    let custom_items = read_custom["items"].as_array().unwrap();
    assert!(custom_items[0].get("summary").is_none());
    assert_eq!(
        custom_items[0]["content_text"],
        "Full body for Dec 9 story."
    );

    // 3. get_digest with EST midnight offset (`2026-12-09T00:00:00-05:00`) + include_summary=false
    let digest_est_args = json!({
        "tag": "apple",
        "since": "2026-12-09T00:00:00-05:00",
        "include_summary": false,
        "refresh_stale": false
    })
    .as_object()
    .cloned()
    .unwrap();
    let digest_est = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("get_digest").with_arguments(digest_est_args))
            .await
            .unwrap(),
    );
    let est_items = digest_est["items"].as_array().unwrap();
    assert_eq!(est_items.len(), 1);
    assert_eq!(est_items[0]["item"]["guid"], "ad-new");
    assert_eq!(
        est_items[0]["item"]["published_at_iso"],
        "2026-12-09T15:00:00Z"
    );
    assert!(est_items[0]["item"].get("summary").is_none());
    assert!(est_items[0]["item"].get("content_text").is_none());

    // 4. get_digest with `until` isolates the earlier item
    let digest_until_args = json!({
        "tag": "apple",
        "since": "2026-12-08",
        "until": "2026-12-09T04:59:59Z",
        "refresh_stale": false
    })
    .as_object()
    .cloned()
    .unwrap();
    let digest_until = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("get_digest").with_arguments(digest_until_args))
            .await
            .unwrap(),
    );
    let until_items = digest_until["items"].as_array().unwrap();
    assert_eq!(until_items.len(), 1);
    assert_eq!(until_items[0]["item"]["guid"], "ad-old");

    // 5. search_items supports include_summary=false and until filter
    let search_args = json!({
        "query": "Story",
        "since": "2026-12-08",
        "until": "2026-12-09T04:59:59Z",
        "include_summary": false
    })
    .as_object()
    .cloned()
    .unwrap();
    let search_resp = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("search_items").with_arguments(search_args))
            .await
            .unwrap(),
    );
    let s_items = search_resp["items"].as_array().unwrap();
    assert_eq!(s_items.len(), 1);
    assert_eq!(s_items[0]["item"]["guid"], "ad-old");
    assert!(s_items[0]["item"].get("summary").is_none());

    // 6. since > until fails cleanly with invalid_params
    let bad_range_args = json!({
        "since": "2026-12-10",
        "until": "2026-12-09"
    })
    .as_object()
    .cloned()
    .unwrap();
    let bad_err = client
        .call_tool(CallToolRequestParams::new("get_digest").with_arguments(bad_range_args))
        .await
        .unwrap_err();
    assert!(bad_err
        .to_string()
        .contains("'since' must not be after 'until'"));

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn get_digest_refreshes_stale_feeds_concurrently() {
    let feed_server = MockServer::start().await;

    for i in 1..=4 {
        let feed_json = json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": format!("Feed {i}"),
            "items": [{
                "id": format!("item-{i}"),
                "title": format!("Story {i}"),
                "date_published": "2026-12-09T12:00:00Z"
            }]
        });
        Mock::given(method("GET"))
            .and(path(format!("/feed-{i}.json")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(feed_json)
                    .set_delay(Duration::from_millis(250)),
            )
            .expect(1)
            .mount(&feed_server)
            .await;
    }

    let clock = Arc::new(AtomicI64::new(1_796_859_000));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);

    for i in 1..=4 {
        service
            .create_feed(
                format!("{}/feed-{i}.json", feed_server.uri()),
                Some(format!("Feed {i}")),
                vec!["concurrent".into()],
                None,
                false,
            )
            .await
            .unwrap();
    }

    let start = std::time::Instant::now();
    let digest = service
        .get_digest(Some("concurrent"), None, None, 20, 0, true)
        .await
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(digest.feeds_checked, 4);
    assert_eq!(digest.feeds_refreshed, 4);
    assert_eq!(digest.refresh_errors, 0);
    assert_eq!(digest.items.len(), 4);
    assert!(
        elapsed < Duration::from_millis(800),
        "expected concurrent refresh (<800ms for 4x250ms feeds), took {elapsed:?}"
    );
}

#[tokio::test]
async fn mcp_tools_have_correct_annotations() {
    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(
        None,
        "http://127.0.0.1:1".to_string(),
        false,
        1024 * 1024,
        clock,
    );

    use rmcp::ServiceExt as RmcpServiceExt;
    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    let tools = client.list_all_tools().await.unwrap();

    // Annotation matrix from issue #44
    let expected = [
        ("list_feeds", true, false, true, false),
        ("get_feed", true, false, true, false),
        ("search_items", true, false, true, false),
        ("get_stats", true, false, true, false),
        ("preview_feed", true, false, true, true),
        ("search_podcasts", true, false, true, true),
        ("read_feed", true, false, true, true),
        ("get_digest", true, false, true, true),
        ("group_digest", true, false, true, true),
        ("create_feed", false, false, false, true),
        ("update_feed", false, false, true, false),
        ("delete_feed", false, true, true, false),
        ("purge_cache", false, true, true, false),
        ("load_skill", true, false, true, false),
    ];

    let actual_names: std::collections::BTreeSet<&str> =
        tools.iter().map(|t| t.name.as_ref()).collect();
    let expected_names: std::collections::BTreeSet<&str> =
        expected.iter().map(|(name, ..)| *name).collect();
    assert_eq!(
        actual_names, expected_names,
        "MCP tool list drifted from annotation matrix; update expected annotations for added/removed tools"
    );
    assert_eq!(
        tools.len(),
        expected.len(),
        "duplicate tool names or mismatched tool count"
    );

    for (name, read_only, destructive, idempotent, open_world) in expected {
        let tool = tools
            .iter()
            .find(|t| t.name.as_ref() == name)
            .unwrap_or_else(|| panic!("missing tool {name}"));

        assert!(
            tool.title
                .as_deref()
                .map(str::trim)
                .is_some_and(|t| !t.is_empty()),
            "tool {name} missing non-empty title"
        );

        let annotations = tool
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("tool {name} missing annotations"));

        assert_eq!(
            annotations.read_only_hint,
            Some(read_only),
            "tool {name} read_only_hint mismatch"
        );
        assert_eq!(
            annotations.destructive_hint,
            Some(destructive),
            "tool {name} destructive_hint mismatch"
        );
        assert_eq!(
            annotations.idempotent_hint,
            Some(idempotent),
            "tool {name} idempotent_hint mismatch"
        );
        assert_eq!(
            annotations.open_world_hint,
            Some(open_world),
            "tool {name} open_world_hint mismatch"
        );
    }

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn concurrent_store_operations_run_cleanly_on_shared_service() {
    let feed_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_PODCAST_V1))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);

    let feed = service
        .create_feed(
            format!("{}/feed.xml", feed_server.uri()),
            None,
            vec!["systems".into()],
            None,
            true,
        )
        .await
        .unwrap();
    assert!(feed.id > 0);

    let mut set = tokio::task::JoinSet::new();
    for i in 0..8 {
        let svc = service.clone();
        set.spawn(async move {
            let feeds = svc.list_feeds(None, None).await.unwrap();
            assert_eq!(feeds.len(), 1);

            let hits = svc
                .search_items("borrow", None, None, None, None, 10, 0)
                .await
                .unwrap();
            assert!(!hits.is_empty(), "iteration {i} expected search hits");

            let digest = svc
                .get_digest(Some("systems"), None, None, 10, 0, false)
                .await
                .unwrap();
            assert_eq!(digest.feeds_checked, 1);

            let stats = svc.stats().await.unwrap();
            assert_eq!(stats.store.unwrap().feeds, 1);
        });
    }

    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
}

#[tokio::test]
async fn mcp_tools_expose_object_output_schemas_and_structured_content() {
    let feed_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_PODCAST_V1))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);

    use rmcp::model::CallToolRequestParams;
    use rmcp::ServiceExt as RmcpServiceExt;
    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // 1. All 14 tools must expose an object-rooted outputSchema in tools/list
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 14);
    for tool in &tools {
        let schema = tool
            .output_schema
            .as_ref()
            .unwrap_or_else(|| panic!("tool {} missing output_schema", tool.name));
        assert_eq!(
            schema.get("type").and_then(|v| v.as_str()),
            Some("object"),
            "tool {} output_schema must have type=object, got: {:?}",
            tool.name,
            schema
        );
    }

    // Helper: assert structured_content is present and identical to parsed text content
    fn assert_structured_matches_text(res: &rmcp::model::CallToolResult) -> serde_json::Value {
        let structured = res
            .structured_content
            .as_ref()
            .expect("expected structured_content to be Some");
        let text_val = serde_json::to_value(&res.content[0]).unwrap();
        let text = text_val["text"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(structured, &parsed);
        structured.clone()
    }

    // 2. Call multiple tools over the wire and verify structuredContent parity
    let stats_res = client
        .call_tool(CallToolRequestParams::new("get_stats"))
        .await
        .unwrap();
    let stats_json = assert_structured_matches_text(&stats_res);
    assert_eq!(stats_json["service"], "syndicrate");

    let create_args = serde_json::json!({
        "url": format!("{}/feed.xml", feed_server.uri()),
        "tags": ["rust"],
        "fetch_now": true
    })
    .as_object()
    .cloned()
    .unwrap();
    let created_res = client
        .call_tool(CallToolRequestParams::new("create_feed").with_arguments(create_args))
        .await
        .unwrap();
    let created_json = assert_structured_matches_text(&created_res);
    let feed_id = created_json["id"].as_i64().unwrap();

    let list_res = client
        .call_tool(CallToolRequestParams::new("list_feeds"))
        .await
        .unwrap();
    let list_json = assert_structured_matches_text(&list_res);
    assert_eq!(list_json["count"], 1);

    let search_args = serde_json::json!({ "query": "borrow" })
        .as_object()
        .cloned()
        .unwrap();
    let search_res = client
        .call_tool(CallToolRequestParams::new("search_items").with_arguments(search_args))
        .await
        .unwrap();
    let search_json = assert_structured_matches_text(&search_res);
    assert_eq!(search_json["count"], 1);

    let del_args = serde_json::json!({ "feed_id": feed_id })
        .as_object()
        .cloned()
        .unwrap();
    let del_res = client
        .call_tool(CallToolRequestParams::new("delete_feed").with_arguments(del_args))
        .await
        .unwrap();
    let del_json = assert_structured_matches_text(&del_res);
    assert_eq!(del_json["deleted"], true);
    assert_eq!(del_json["feed_id"], feed_id);

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn http_bearer_auth_protects_mcp_while_health_remains_open() {
    let feed_server = MockServer::start().await;
    let apple_server = MockServer::start().await;
    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _temp) = build_test_service(None, apple_server.uri(), false, 1024 * 1024, clock);
    let _ = feed_server;

    let server = SyndicrateServer::new(service);
    let app = build_router_with_auth(server, Some("super-secret-bearer-token".to_string()));

    // 1. /health remains unauthenticated.
    let health_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_resp.status(), http::StatusCode::OK);

    let init_payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "0.1.0" }
        }
    })
    .to_string();

    // 2. /mcp without Authorization returns 401.
    let unauth_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/mcp")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::ACCEPT, "application/json, text/event-stream")
                .body(axum::body::Body::from(init_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_resp.status(), http::StatusCode::UNAUTHORIZED);
    assert_eq!(
        unauth_resp
            .headers()
            .get(http::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer")
    );
    let unauth_body = axum::body::to_bytes(unauth_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&unauth_body[..], br#"{"error":"unauthorized"}"#);

    // 3. /mcp with wrong token returns 401.
    let wrong_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/mcp")
                .header(http::header::AUTHORIZATION, "Bearer wrong-token")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::ACCEPT, "application/json, text/event-stream")
                .body(axum::body::Body::from(init_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_resp.status(), http::StatusCode::UNAUTHORIZED);

    // 4. /mcp with valid Bearer token (case-insensitive scheme) succeeds.
    let ok_resp = app
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/mcp")
                .header(http::header::HOST, "127.0.0.1:8088")
                .header(
                    http::header::AUTHORIZATION,
                    "bearer super-secret-bearer-token",
                )
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::ACCEPT, "application/json, text/event-stream")
                .body(axum::body::Body::from(init_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = ok_resp.status();
    let body = axum::body::to_bytes(ok_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        http::StatusCode::OK,
        "expected 200 OK for valid bearer token, got {status}: {}",
        String::from_utf8_lossy(&body)
    );
}

#[tokio::test]
async fn mcp_cache_hints_and_deterministic_tool_ordering() {
    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(
        None,
        "http://127.0.0.1:1".to_string(),
        false,
        1024 * 1024,
        clock,
    );

    use rmcp::model::{
        CacheScope, ClientCapabilities, Implementation, ProtocolVersion, ReadResourceRequestParams,
        RequestMetaObject,
    };
    use rmcp::service::{serve_client_with_lifecycle, ClientLifecycleMode};
    use rmcp::ServiceExt as RmcpServiceExt;

    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let client = serve_client_with_lifecycle(
        (),
        client_io,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
    )
    .await
    .unwrap();

    // 1. discover returns ttl_ms == 3_600_000 and cache_scope == Public.
    let discover_meta = RequestMetaObject::with_client_context(
        ProtocolVersion::V_2026_07_28,
        Implementation::new("test-client", "0.1.0"),
        ClientCapabilities::default(),
    );
    let discover_res = client.discover(discover_meta).await.unwrap();
    assert_eq!(discover_res.ttl_ms, 3_600_000);
    assert_eq!(discover_res.cache_scope, CacheScope::Public);

    // 2. tools/list returns tools sorted alphabetically with ttl_ms == Some(300_000) and Public.
    let tools_res = client.list_tools(None).await.unwrap();
    assert_eq!(tools_res.ttl_ms, Some(300_000));
    assert_eq!(tools_res.cache_scope, Some(CacheScope::Public));
    let tool_names: Vec<&str> = tools_res.tools.iter().map(|t| t.name.as_ref()).collect();
    let mut sorted_names = tool_names.clone();
    sorted_names.sort_unstable();
    assert_eq!(tool_names, sorted_names, "tools/list must be sorted");
    assert_eq!(tool_names.len(), 14);

    // 3. resources/list returns ttl_ms == Some(60_000) and Private.
    let resources_res = client.list_resources(None).await.unwrap();
    assert_eq!(resources_res.ttl_ms, Some(60_000));
    assert_eq!(resources_res.cache_scope, Some(CacheScope::Private));

    // 4. resources/templates/list returns ttl_ms == Some(300_000) and Public.
    let templates_res = client.list_resource_templates(None).await.unwrap();
    assert_eq!(templates_res.ttl_ms, Some(300_000));
    assert_eq!(templates_res.cache_scope, Some(CacheScope::Public));

    // 5. resources/read returns ttl_ms == Some(300_000) / Public for skill:// and Some(0) / Private for rss://feeds.
    let skill_uri = resources_res
        .resources
        .iter()
        .find(|r| r.uri.starts_with("skill://"))
        .expect("expected at least one skill:// resource")
        .uri
        .clone();
    let skill_read = client
        .read_resource(ReadResourceRequestParams::new(skill_uri))
        .await
        .unwrap();
    assert_eq!(skill_read.ttl_ms, Some(300_000));
    assert_eq!(skill_read.cache_scope, Some(CacheScope::Public));

    let feeds_read = client
        .read_resource(ReadResourceRequestParams::new("rss://feeds"))
        .await
        .unwrap();
    assert_eq!(feeds_read.ttl_ms, Some(0));
    assert_eq!(feeds_read.cache_scope, Some(CacheScope::Private));

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn mcp_prompts_and_argument_completions_work_over_wire() {
    let feed_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_PODCAST_V1))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);
    let feed = service
        .create_feed(
            format!("{}/feed.xml", feed_server.uri()),
            None,
            vec!["rust".to_string(), "podcasts".to_string()],
            None,
            true,
        )
        .await
        .unwrap();

    use rmcp::model::{
        ArgumentInfo, CompleteRequestParams, GetPromptRequestParams, Reference, Role,
    };
    use rmcp::ServiceExt as RmcpServiceExt;

    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let client = ().serve(client_io).await.unwrap();

    // 1. Server capabilities advertise prompts and completions
    let peer_info = client
        .peer_info()
        .expect("server initialize info should be present");
    assert!(
        peer_info.capabilities.prompts.is_some(),
        "expected prompts capability to be enabled"
    );
    assert!(
        peer_info.capabilities.completions.is_some(),
        "expected completions capability to be enabled"
    );

    // 2. prompts/list returns all 3 curated prompts in deterministic order
    let prompts = client.list_all_prompts().await.unwrap();
    let prompt_names: Vec<&str> = prompts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        prompt_names,
        vec!["daily-briefing", "podcast-roundup", "topic-deep-dive"]
    );

    // 3. prompts/get succeeds for all 3 prompts with arguments
    let daily = client
        .get_prompt(
            GetPromptRequestParams::new("daily-briefing").with_arguments(
                serde_json::json!({ "tag": "rust", "since": "24h" })
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(daily.messages.len(), 1);
    assert_eq!(daily.messages[0].role, Role::User);
    let daily_text = serde_json::to_value(&daily.messages[0].content).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(daily_text.contains("get_digest"));
    assert!(daily_text.contains("rust"));

    let roundup = client
        .get_prompt(
            GetPromptRequestParams::new("podcast-roundup").with_arguments(
                serde_json::json!({ "topic": "systems programming", "tag": "podcasts" })
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(roundup.messages.len(), 1);
    let roundup_text = serde_json::to_value(&roundup.messages[0].content).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(roundup_text.contains("search_podcasts"));
    assert!(roundup_text.contains("preview_feed"));
    assert!(roundup_text.contains("get_digest"));

    let deep_dive = client
        .get_prompt(
            GetPromptRequestParams::new("topic-deep-dive").with_arguments(
                serde_json::json!({ "query": "async rust", "tag": "rust", "since": "7d" })
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(deep_dive.messages.len(), 1);
    let deep_dive_text = serde_json::to_value(&deep_dive.messages[0].content).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(deep_dive_text.contains("search_items"));
    assert!(deep_dive_text.contains("async rust"));

    // Error cases: missing/blank required `query` and unknown prompt name
    let missing_query = client
        .get_prompt(GetPromptRequestParams::new("topic-deep-dive"))
        .await;
    assert!(
        missing_query.is_err(),
        "expected error when query is missing"
    );

    let blank_query = client
        .get_prompt(
            GetPromptRequestParams::new("topic-deep-dive").with_arguments(
                serde_json::json!({ "query": "   " })
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await;
    assert!(blank_query.is_err(), "expected error when query is blank");

    let unknown_prompt = client
        .get_prompt(GetPromptRequestParams::new("nonexistent-prompt"))
        .await;
    assert!(
        unknown_prompt.is_err(),
        "expected error for unknown prompt name"
    );

    // 4. completion/complete autocompletes tags, since presets, and feed IDs
    let tag_comp = client
        .complete(CompleteRequestParams::new(
            Reference::for_prompt("daily-briefing"),
            ArgumentInfo::new("tag", "ru"),
        ))
        .await
        .unwrap();
    assert_eq!(tag_comp.completion.values, vec!["rust"]);
    assert_eq!(tag_comp.completion.total, Some(1));
    assert_eq!(tag_comp.completion.has_more, Some(false));

    let tag_comp_case = client
        .complete(CompleteRequestParams::new(
            Reference::for_prompt("topic-deep-dive"),
            ArgumentInfo::new("tag", "PO"),
        ))
        .await
        .unwrap();
    assert_eq!(tag_comp_case.completion.values, vec!["podcasts"]);

    let since_comp = client
        .complete(CompleteRequestParams::new(
            Reference::for_prompt("daily-briefing"),
            ArgumentInfo::new("since", "2"),
        ))
        .await
        .unwrap();
    assert_eq!(since_comp.completion.values, vec!["24h"]);

    let feed_id_str = feed.id.to_string();
    let feed_id_prefix = &feed_id_str[..1];
    let resource_comp = client
        .complete(CompleteRequestParams::new(
            Reference::for_resource("rss://feeds/{id}/items"),
            ArgumentInfo::new("id", feed_id_prefix),
        ))
        .await
        .unwrap();
    assert!(resource_comp.completion.values.contains(&feed_id_str));

    let unmatched_comp = client
        .complete(CompleteRequestParams::new(
            Reference::for_prompt("unknown-prompt"),
            ArgumentInfo::new("tag", "ru"),
        ))
        .await
        .unwrap();
    assert!(unmatched_comp.completion.values.is_empty());

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[derive(Clone, Default)]
struct RecordingProgressClient {
    notifications: Arc<tokio::sync::Mutex<Vec<rmcp::model::ProgressNotificationParam>>>,
}

impl rmcp::ClientHandler for RecordingProgressClient {
    async fn on_progress(
        &self,
        params: rmcp::model::ProgressNotificationParam,
        _context: rmcp::service::NotificationContext<rmcp::RoleClient>,
    ) {
        self.notifications.lock().await.push(params);
    }
}

#[tokio::test]
async fn get_digest_emits_mcp_progress_notifications_for_stale_feeds() {
    use rmcp::model::{ClientRequest, Request, ServerResult};
    use rmcp::service::PeerRequestOptions;
    use rmcp::ServiceExt as RmcpServiceExt;

    let feed_server = MockServer::start().await;
    let feed_titles = ["Secret Alpha Feed", "Secret Beta Feed", "Secret Gamma Feed"];
    let today = chrono::Utc::now().format("%Y-%m-%dT12:00:00Z").to_string();

    for (idx, title) in feed_titles.iter().enumerate() {
        let i = idx + 1;
        let feed_json = json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": title,
            "items": [{
                "id": format!("prog-item-{i}"),
                "title": format!("Progress Story {i}"),
                "date_published": today,
            }]
        });
        Mock::given(method("GET"))
            .and(path(format!("/feed-{i}.json")))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed_json))
            .expect(1)
            .mount(&feed_server)
            .await;
    }

    let clock = Arc::new(AtomicI64::new(chrono::Utc::now().timestamp()));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);

    let mut feed_urls = Vec::new();
    for (idx, title) in feed_titles.iter().enumerate() {
        let i = idx + 1;
        let url = format!("{}/feed-{i}.json", feed_server.uri());
        feed_urls.push(url.clone());
        service
            .create_feed(
                url,
                Some((*title).to_string()),
                vec!["progress".into()],
                None,
                false,
            )
            .await
            .unwrap();
    }

    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let recorder = RecordingProgressClient::default();
    let client = recorder.clone().serve(client_io).await.unwrap();

    // Progress notifications only fire on the blocking refresh path, so
    // opt out of the background_refresh default for this test.
    let handle = client
        .send_cancellable_request(
            ClientRequest::CallToolRequest(Request::new(
                CallToolRequestParams::new("get_digest").with_arguments(
                    json!({ "background_refresh": false })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )),
            PeerRequestOptions::no_options(),
        )
        .await
        .unwrap();
    let expected_token = handle.progress_token.clone();

    let response = handle.await_response().await.unwrap();
    let tool_result = match response {
        ServerResult::CallToolResult(res) => res,
        other => panic!("expected CallToolResult, got {other:?}"),
    };
    let digest_json = extract_tool_json(&tool_result);
    assert_eq!(digest_json["feeds_checked"], 3);
    assert_eq!(digest_json["feeds_refreshed"], 3);
    assert_eq!(digest_json["refresh_errors"], 0);
    assert_eq!(digest_json["items"].as_array().unwrap().len(), 3);

    let notifications = recorder.notifications.lock().await;
    assert_eq!(
        notifications.len(),
        3,
        "expected 3 progress notifications, got: {notifications:?}"
    );
    let progress_values: Vec<f64> = notifications.iter().map(|n| n.progress).collect();
    assert_eq!(progress_values, vec![1.0, 2.0, 3.0]);
    for n in notifications.iter() {
        assert_eq!(n.total, Some(3.0));
        assert_eq!(n.progress_token, expected_token);
        let msg = n.message.as_deref().unwrap_or_default();
        assert!(
            !msg.contains(&feed_server.uri()),
            "progress message leaked server URI: {msg}"
        );
        for url in &feed_urls {
            assert!(
                !msg.contains(url),
                "progress message leaked feed URL {url}: {msg}"
            );
        }
        for title in feed_titles {
            assert!(
                !msg.contains(title),
                "progress message leaked feed title {title}: {msg}"
            );
        }
    }

    drop(notifications);
    drop(client);
    let _ = server_handle.await;
}

#[tokio::test]
async fn get_digest_truncates_long_summaries_by_default_while_preserving_full_stored_summary() {
    let feed_server = MockServer::start().await;
    let now = chrono::Utc::now();
    let published_rfc3339 = now.to_rfc3339();

    // Build a 700-char summary containing multi-byte UTF-8 punctuation and emoji.
    let unit = "Rust 🦀 ecosystem update — async traits, zero-copy parsing, and fast builds! ";
    let mut long_summary = String::new();
    while long_summary.chars().count() < 700 {
        long_summary.push_str(unit);
    }
    let long_summary: String = long_summary.chars().take(700).collect();
    assert_eq!(long_summary.chars().count(), 700);

    let json_feed = json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Summary Cap Feed",
        "home_page_url": "https://cap.example.com/",
        "items": [
            {
                "id": "cap-item-1",
                "url": "https://cap.example.com/item-1",
                "title": "Long Summary Item",
                "summary": long_summary,
                "date_published": published_rfc3339
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/cap.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json_feed))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(now.timestamp()));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);
    let created = service
        .create_feed(
            format!("{}/cap.json", feed_server.uri()),
            None,
            vec!["cap".into()],
            None,
            true,
        )
        .await
        .unwrap();

    use rmcp::ServiceExt as RmcpServiceExt;
    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // 1. Default get_digest caps summary at <= 280 chars and appends '…'
    let default_digest = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("get_digest"))
            .await
            .unwrap(),
    );
    let default_summary = default_digest["items"][0]["item"]["summary"]
        .as_str()
        .unwrap();
    assert!(
        default_summary.chars().count() <= 280,
        "expected default summary <= 280 chars, got {} chars",
        default_summary.chars().count()
    );
    assert!(
        default_summary.ends_with('…'),
        "expected truncated summary to end with '…', got: {default_summary}"
    );

    // 2. Custom summary_max_chars: 80
    let custom_args = json!({ "summary_max_chars": 80 })
        .as_object()
        .cloned()
        .unwrap();
    let custom_digest = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("get_digest").with_arguments(custom_args))
            .await
            .unwrap(),
    );
    let custom_summary = custom_digest["items"][0]["item"]["summary"]
        .as_str()
        .unwrap();
    assert!(
        custom_summary.chars().count() <= 80,
        "expected custom summary <= 80 chars, got {} chars",
        custom_summary.chars().count()
    );
    assert!(custom_summary.ends_with('…'));

    // 3. summary_max_chars: 0 returns full 700-char summary
    let full_args = json!({ "summary_max_chars": 0 })
        .as_object()
        .cloned()
        .unwrap();
    let full_digest = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("get_digest").with_arguments(full_args))
            .await
            .unwrap(),
    );
    let full_summary = full_digest["items"][0]["item"]["summary"].as_str().unwrap();
    assert_eq!(full_summary.chars().count(), 700);
    assert_eq!(full_summary, long_summary);

    // 4. read_feed still returns the full 700-char summary stored in SQLite
    let read_args = json!({ "feed_id": created.id })
        .as_object()
        .cloned()
        .unwrap();
    let read_res = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("read_feed").with_arguments(read_args))
            .await
            .unwrap(),
    );
    let stored_summary = read_res["items"][0]["summary"].as_str().unwrap();
    assert_eq!(stored_summary.chars().count(), 700);
    assert_eq!(stored_summary, long_summary);

    drop(client);
    let _ = server_handle.await;
}

#[tokio::test]
async fn get_digest_background_refresh_returns_immediately_and_populates_cache() {
    use rmcp::ServiceExt as RmcpServiceExt;

    let feed_server = MockServer::start().await;
    let today = chrono::Utc::now().format("%Y-%m-%dT12:00:00Z").to_string();
    let feed_json = json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Slow SWR Feed",
        "items": [{
            "id": "swr-item-1",
            "title": "Background Refreshed Story",
            "date_published": today,
        }]
    });

    Mock::given(method("GET"))
        .and(path("/swr-feed.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(feed_json)
                .set_delay(Duration::from_millis(450)),
        )
        .expect(1)
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(chrono::Utc::now().timestamp()));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);
    service
        .create_feed(
            format!("{}/swr-feed.json", feed_server.uri()),
            Some("Slow SWR Feed".to_string()),
            vec!["swr".into()],
            None,
            false,
        )
        .await
        .unwrap();

    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // No background_refresh key: the default (true) must queue the refresh
    // and return immediately instead of blocking on the slow feed.
    let swr_args = json!({}).as_object().cloned().unwrap();
    let start = std::time::Instant::now();
    let immediate = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("get_digest").with_arguments(swr_args))
            .await
            .unwrap(),
    );
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(250),
        "expected default background_refresh to return in <250ms, took {elapsed:?}"
    );
    assert_eq!(immediate["stale_feeds_queued"], 1);
    assert_eq!(immediate["feeds_refreshed"], 0);
    assert_eq!(immediate["items"].as_array().unwrap().len(), 0);

    let cached_args = json!({ "refresh_stale": false })
        .as_object()
        .cloned()
        .unwrap();
    let mut populated = false;
    let poll_start = std::time::Instant::now();
    while poll_start.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let cached = extract_tool_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("get_digest").with_arguments(cached_args.clone()),
                )
                .await
                .unwrap(),
        );
        let items = cached["items"].as_array().unwrap();
        if !items.is_empty() {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0]["item"]["title"], "Background Refreshed Story");
            populated = true;
            break;
        }
    }
    assert!(
        populated,
        "expected background refresh to populate cache within 2s"
    );

    drop(client);
    let _ = server_handle.await;
}

#[tokio::test]
async fn pagination_metadata_total_and_has_more_across_digest_read_and_search() {
    use rmcp::ServiceExt as RmcpServiceExt;

    let feed_server = MockServer::start().await;
    let now = chrono::Utc::now();
    let ts = |mins_ago: i64| (now - chrono::Duration::minutes(mins_ago)).to_rfc3339();

    let feed1_json = json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Rust Wire",
        "items": [
            { "id": "r1", "title": "Rust Async 1", "summary": "pagination signal 1", "date_published": ts(10) },
            { "id": "r2", "title": "Rust Async 2", "summary": "pagination signal 2", "date_published": ts(20) },
            { "id": "r3", "title": "Rust Async 3", "summary": "pagination signal 3", "date_published": ts(30) }
        ]
    });
    let feed2_json = json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Systems Wire",
        "items": [
            { "id": "s1", "title": "Systems 1", "summary": "pagination signal 4", "date_published": ts(15) },
            { "id": "s2", "title": "Systems 2", "summary": "pagination signal 5", "date_published": ts(25) }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/rust.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed1_json))
        .mount(&feed_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/systems.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed2_json))
        .mount(&feed_server)
        .await;

    let clock = Arc::new(AtomicI64::new(now.timestamp()));
    let (service, _tel) = build_test_service(None, feed_server.uri(), false, 1024 * 1024, clock);
    let f1 = service
        .create_feed(
            format!("{}/rust.json", feed_server.uri()),
            None,
            vec!["rust".into()],
            None,
            true,
        )
        .await
        .unwrap();
    service
        .create_feed(
            format!("{}/systems.json", feed_server.uri()),
            None,
            vec!["systems".into()],
            None,
            true,
        )
        .await
        .unwrap();

    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // 1. outputSchema for get_digest, read_feed, and search_items exposes total and has_more
    let tools = client.list_tools(None).await.unwrap().tools;
    for tool_name in ["get_digest", "read_feed", "search_items"] {
        let tool = tools
            .iter()
            .find(|t| t.name == tool_name)
            .unwrap_or_else(|| panic!("missing tool {tool_name}"));
        let schema = serde_json::to_value(
            tool.output_schema
                .as_ref()
                .expect("tool must have output_schema"),
        )
        .unwrap();
        let props = schema["properties"].as_object().unwrap();
        assert!(
            props.contains_key("total"),
            "{tool_name} outputSchema missing 'total'"
        );
        assert!(
            props.contains_key("has_more"),
            "{tool_name} outputSchema missing 'has_more'"
        );
    }

    // 2. get_digest pagination: truncated page, final page, exact boundary, past-end, and tag filter
    let page1 = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("get_digest").with_arguments(
                    json!({ "limit": 3, "offset": 0, "refresh_stale": false })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(page1["items"].as_array().unwrap().len(), 3);
    assert_eq!(page1["total"], 5);
    assert_eq!(page1["has_more"], true);

    let page2 = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("get_digest").with_arguments(
                    json!({ "limit": 3, "offset": 3, "refresh_stale": false })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(page2["items"].as_array().unwrap().len(), 2);
    assert_eq!(page2["total"], 5);
    assert_eq!(page2["has_more"], false);

    let exact = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("get_digest").with_arguments(
                    json!({ "limit": 5, "offset": 0, "refresh_stale": false })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(exact["items"].as_array().unwrap().len(), 5);
    assert_eq!(exact["total"], 5);
    assert_eq!(exact["has_more"], false);

    let past_end = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("get_digest").with_arguments(
                    json!({ "limit": 3, "offset": 10, "refresh_stale": false })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(past_end["items"].as_array().unwrap().len(), 0);
    assert_eq!(past_end["total"], 5);
    assert_eq!(past_end["has_more"], false);

    let tagged = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("get_digest").with_arguments(
                    json!({ "tag": "rust", "limit": 2, "offset": 0, "refresh_stale": false })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(tagged["items"].as_array().unwrap().len(), 2);
    assert_eq!(tagged["total"], 3);
    assert_eq!(tagged["has_more"], true);

    // 3. read_feed pagination
    let read_p1 = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("read_feed").with_arguments(
                    json!({ "feed_id": f1.id, "limit": 2, "offset": 0 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(read_p1["items"].as_array().unwrap().len(), 2);
    assert_eq!(read_p1["total"], 3);
    assert_eq!(read_p1["has_more"], true);

    let read_p2 = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("read_feed").with_arguments(
                    json!({ "feed_id": f1.id, "limit": 2, "offset": 2 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(read_p2["items"].as_array().unwrap().len(), 1);
    assert_eq!(read_p2["total"], 3);
    assert_eq!(read_p2["has_more"], false);

    let read_exact = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("read_feed").with_arguments(
                    json!({ "feed_id": f1.id, "limit": 3, "offset": 0 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(read_exact["items"].as_array().unwrap().len(), 3);
    assert_eq!(read_exact["total"], 3);
    assert_eq!(read_exact["has_more"], false);

    let read_past = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("read_feed").with_arguments(
                    json!({ "feed_id": f1.id, "limit": 2, "offset": 10 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(read_past["items"].as_array().unwrap().len(), 0);
    assert_eq!(read_past["total"], 3);
    assert_eq!(read_past["has_more"], false);

    // 4. search_items pagination
    let search_p1 = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("search_items").with_arguments(
                    json!({ "query": "pagination", "limit": 2, "offset": 0 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(search_p1["count"], 2);
    assert_eq!(search_p1["total"], 5);
    assert_eq!(search_p1["has_more"], true);

    let search_p2 = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("search_items").with_arguments(
                    json!({ "query": "pagination", "limit": 2, "offset": 4 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(search_p2["count"], 1);
    assert_eq!(search_p2["total"], 5);
    assert_eq!(search_p2["has_more"], false);

    let search_exact = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("search_items").with_arguments(
                    json!({ "query": "pagination", "limit": 5, "offset": 0 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(search_exact["count"], 5);
    assert_eq!(search_exact["total"], 5);
    assert_eq!(search_exact["has_more"], false);

    let search_past = extract_tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("search_items").with_arguments(
                    json!({ "query": "pagination", "limit": 2, "offset": 10 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap(),
    );
    assert_eq!(search_past["count"], 0);
    assert_eq!(search_past["total"], 5);
    assert_eq!(search_past["has_more"], false);

    drop(client);
    let _ = server_handle.await;
}
#[tokio::test]
async fn read_feed_historical_until_skips_network_refresh_and_supports_background_refresh() {
    let mock_server = MockServer::start().await;
    let apple_server = MockServer::start().await;
    let clock = Arc::new(AtomicI64::new(1_700_000_000));

    let feed_url = format!("{}/history.xml", mock_server.uri());
    let feed_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>History Cast</title>
    <link>https://history.example.com</link>
    <item>
      <guid>hist-1</guid>
      <title>Old Episode</title>
      <pubDate>Tue, 14 Nov 2023 18:00:00 GMT</pubDate>
    </item>
  </channel>
</rss>"#;

    Mock::given(method("GET"))
        .and(path("/history.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed_xml))
        .expect(3)
        .mount(&mock_server)
        .await;

    let (svc, _tel) = build_test_service(
        None,
        apple_server.uri(),
        false,
        1_000_000,
        Arc::clone(&clock),
    );

    let feed = svc
        .create_feed(
            feed_url,
            Some("History Cast".into()),
            vec![],
            Some(60),
            true,
        )
        .await
        .unwrap();

    // Advance clock well past freshness TTL (10 hours later).
    clock.store(1_700_036_000, Ordering::SeqCst);

    // Closed historical window strictly before last_fetched_at - 3600s -> must NOT hit network.
    let hist = svc
        .read_feed_with_full_options(
            feed.id,
            10,
            0,
            None,
            Some(1_700_000_000 - 7_200),
            false,
            false,
            false,
        )
        .await
        .unwrap();
    assert!(hist.from_cache);
    assert!(!hist.not_modified);
    assert_eq!(hist.items.len(), 1);
    assert_eq!(svc.stats().await.unwrap().network.fetches, 1);

    // background_refresh=true on stale feed with cached items returns immediately from cache.
    let bg = svc
        .read_feed_with_full_options(feed.id, 10, 0, None, None, false, false, true)
        .await
        .unwrap();
    assert!(bg.from_cache);
    assert_eq!(bg.items.len(), 1);

    // Allow background task to finish cleanly.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(svc.stats().await.unwrap().network.fetches, 2);

    // Explicit force_refresh=true on a historical window STILL refreshes.
    let forced = svc
        .read_feed_with_full_options(
            feed.id,
            10,
            0,
            None,
            Some(1_700_000_000 - 7_200),
            true,
            false,
            false,
        )
        .await
        .unwrap();
    assert!(!forced.from_cache);
    assert_eq!(svc.stats().await.unwrap().network.fetches, 3);
}

#[tokio::test]
async fn tool_schemas_exclude_stray_group_digest_fields() {
    let apple_server = MockServer::start().await;
    let clock = Arc::new(AtomicI64::new(1_700_000_000));
    let (service, _tel) = build_test_service(None, apple_server.uri(), false, 1_000_000, clock);
    let server = SyndicrateServer::new(service);

    use rmcp::ServiceExt as RmcpServiceExt;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let client = ().serve(client_io).await.unwrap();
    let tools = client.list_all_tools().await.unwrap();

    let find_props = |name: &str| {
        let tool = tools.iter().find(|t| t.name == name).unwrap();
        let props = tool
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .unwrap();
        props.keys().cloned().collect::<Vec<_>>()
    };

    let stray = [
        "include_item_entities",
        "only_categories",
        "include_uncategorized",
    ];
    for tool_name in ["preview_feed", "read_feed", "get_digest"] {
        let keys = find_props(tool_name);
        for field in stray {
            assert!(
                !keys.iter().any(|k| k == field),
                "tool {tool_name} should not expose stray field {field}, got {keys:?}"
            );
        }
    }

    let read_keys = find_props("read_feed");
    assert!(
        read_keys.iter().any(|k| k == "background_refresh"),
        "read_feed should expose background_refresh, got {read_keys:?}"
    );

    let group_keys = find_props("group_digest");
    for field in stray {
        assert!(
            group_keys.iter().any(|k| k == field),
            "group_digest must keep {field}, got {group_keys:?}"
        );
    }

    drop(client);
    let _ = server_handle.await;
}
