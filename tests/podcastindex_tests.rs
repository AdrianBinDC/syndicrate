use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use serde_json::json;
use wiremock::matchers::{
    header, header_exists, method, path, query_param, query_param_is_missing,
};
use wiremock::{Mock, MockServer, ResponseTemplate};

use syndicrate::clients::apple::ApplePodcastsClient;
use syndicrate::clients::feed::ReqwestFeedFetcher;
use syndicrate::clients::podcastindex::PodcastIndexClient;
use syndicrate::clients::{FallbackPodcastDirectory, PodcastDirectory};
use syndicrate::config::Config;
use syndicrate::error::SyndicrateError;
use syndicrate::service::{Clock, SyndicrateService};
use syndicrate::store::{Store, UpdateFeedPatch};
use syndicrate::telemetry::Telemetry;

const SAMPLE_RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
  <channel>
    <title>Direct Fallback Show</title>
    <link>https://fallback.example.com</link>
    <description>Direct RSS fallback feed.</description>
    <item>
      <guid>rss-ep-1</guid>
      <title>Fallback Episode 1</title>
      <link>https://fallback.example.com/ep1</link>
      <pubDate>Tue, 08 Dec 2026 12:00:00 GMT</pubDate>
      <description><![CDATA[<p>Served from direct RSS origin.</p>]]></description>
      <enclosure url="https://cdn.fallback.example.com/ep1.mp3" length="12345" type="audio/mpeg" />
      <itunes:duration>12:34</itunes:duration>
    </item>
  </channel>
</rss>"#;

const SAMPLE_ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Systems Blog</title>
  <link href="https://systems.example.com/"/>
  <updated>2026-12-08T12:00:00Z</updated>
  <entry>
    <id>tag:systems.example.com,2026:1</id>
    <title>Zero-Copy Parsers</title>
    <link href="https://systems.example.com/zero-copy"/>
    <updated>2026-12-08T12:00:00Z</updated>
    <summary>Notes on zero-copy Rust parsing.</summary>
  </entry>
</feed>"#;

fn build_service(
    pi_base_url: Option<String>,
    apple_base_url: String,
    now_clock: Arc<AtomicI64>,
) -> (SyndicrateService, Arc<Telemetry>) {
    let mut config = Config {
        freshness_ttl_secs: 1800,
        retention_days: 30,
        enforce_ssrf_guard: false,
        apple_base_url: apple_base_url.clone(),
        user_agent: "syndicrate-test/0.1".to_string(),
        ..Config::default()
    };

    let telemetry = Arc::new(Telemetry::new(false));
    let store = Store::open_in_memory().unwrap();
    let fetcher = Arc::new(
        ReqwestFeedFetcher::new(config.user_agent.clone(), 10, 1024 * 1024, false).unwrap(),
    );

    let primary: Option<Arc<dyn PodcastDirectory>> = pi_base_url.map(|base| {
        config.podcastindex_base_url = base.clone();
        config.podcastindex_api_key = Some("test-pi-key".to_string());
        config.podcastindex_api_secret = Some("test-pi-secret".to_string());
        Arc::new(
            PodcastIndexClient::new(
                base,
                "test-pi-key".to_string(),
                "test-pi-secret".to_string(),
                config.user_agent.clone(),
                10,
            )
            .unwrap(),
        ) as Arc<dyn PodcastDirectory>
    });

    let fallback: Arc<dyn PodcastDirectory> =
        Arc::new(ApplePodcastsClient::new(apple_base_url, config.user_agent.clone(), 10).unwrap());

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
async fn search_byterm_sends_similar_and_fulltext_params() {
    let pi_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .and(query_param("q", "rust programming"))
        .and(query_param("max", "5"))
        .and(query_param("similar", "true"))
        .and(query_param("fulltext", "true"))
        .and(header("X-Auth-Key", "test-pi-key"))
        .and(header_exists("X-Auth-Date"))
        .and(header_exists("Authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feeds": [
                {
                    "id": 75075,
                    "title": "Rustacean Station",
                    "url": "https://rustacean-station.org/podcast.rss",
                    "description": "Full untruncated description of the community Rust podcast.",
                    "categories": { "102": "Technology" }
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_service(Some(pi_server.uri()), apple_server.uri(), clock);

    let resp = service
        .search_podcasts("rust programming", 5, false)
        .await
        .unwrap();
    assert_eq!(resp.provider, "podcastindex");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].podcastindex_id, Some(75075));
}

#[tokio::test]
async fn podcastindex_feed_and_episode_lookup_caches_podcasting_2_0_fields() {
    let pi_server = MockServer::start().await;
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    let feed_url = format!("{}/podcast.rss", origin_server.uri());

    // Origin RSS host must NOT be hit when PodcastIndex succeeds.
    Mock::given(method("GET"))
        .and(path("/podcast.rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SAMPLE_RSS))
        .expect(0)
        .mount(&origin_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", feed_url.as_str()))
        .and(header("X-Auth-Key", "test-pi-key"))
        .and(header_exists("Authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feed": {
                "id": 75075,
                "title": "Rustacean Station",
                "url": feed_url,
                "link": "https://rustacean-station.org",
                "description": "<p>Community <b>Rust</b> podcast &amp; interviews.</p>",
                "author": "Rust Community",
                "categories": { "102": "Technology" }
            }
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/episodes/byfeedid"))
        .and(query_param("id", "75075"))
        .and(query_param("fulltext", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "items": [
                {
                    "id": 9001,
                    "guid": "ep-200",
                    "title": "Episode 200: Podcasting 2.0",
                    "link": "https://rustacean-station.org/episode/200",
                    "description": "<p>Deep dive into <code>Option&lt;u32&gt;</code> &mdash; with transcripts!</p>",
                    "datePublished": 1796690000,
                    "enclosureUrl": "https://cdn.rustacean-station.org/ep200.mp3",
                    "enclosureType": "audio/mpeg",
                    "duration": 2460,
                    "season": 3,
                    "episode": 200,
                    "chaptersUrl": "https://cdn.rustacean-station.org/ep200.chapters.json",
                    "transcriptUrl": "https://cdn.rustacean-station.org/ep200.vtt",
                    "transcripts": [
                        {
                            "url": "https://cdn.rustacean-station.org/ep200.vtt",
                            "type": "text/vtt"
                        },
                        {
                            "url": "https://cdn.rustacean-station.org/ep200.srt",
                            "type": "application/srt"
                        }
                    ],
                    "persons": [
                        {
                            "id": 1,
                            "name": "Jon Gjengset",
                            "role": "host",
                            "group": "cast",
                            "href": "https://thesquareplanet.com",
                            "img": "https://cdn.example.com/jon.jpg"
                        },
                        {
                            "id": 2,
                            "name": "Alice Guest",
                            "role": "guest",
                            "group": "cast"
                        }
                    ]
                }
            ]
        })))
        .expect(2)
        .mount(&pi_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_service(Some(pi_server.uri()), apple_server.uri(), clock);

    let feed = service
        .create_feed(feed_url, None, vec!["podcasts".into()], None, true)
        .await
        .unwrap();

    assert_eq!(feed.title, "Rustacean Station");
    assert_eq!(feed.feed_type, "podcast");
    assert_eq!(feed.podcastindex_id, Some(75075));
    assert_eq!(
        feed.site_url.as_deref(),
        Some("https://rustacean-station.org")
    );

    let read = service
        .read_feed(feed.id, 10, 0, None, None, false)
        .await
        .unwrap();
    assert!(read.from_cache);
    assert_eq!(read.items.len(), 1);
    let ep = &read.items[0];
    assert_eq!(ep.guid, "ep-200");
    assert_eq!(ep.duration_secs, Some(2460));
    assert_eq!(ep.season, Some(3));
    assert_eq!(ep.episode_number, Some(200));
    assert_eq!(
        ep.chapters_url.as_deref(),
        Some("https://cdn.rustacean-station.org/ep200.chapters.json")
    );
    assert_eq!(ep.transcripts.len(), 2);
    assert_eq!(
        ep.transcripts[0].url,
        "https://cdn.rustacean-station.org/ep200.vtt"
    );
    assert_eq!(ep.transcripts[0].mime_type.as_deref(), Some("text/vtt"));
    assert_eq!(ep.persons.len(), 2);
    assert_eq!(ep.persons[0].name, "Jon Gjengset");
    assert_eq!(ep.persons[0].role.as_deref(), Some("host"));
    assert!(ep
        .summary
        .as_deref()
        .unwrap()
        .contains("Option<u32> — with transcripts!"));

    // Subsequent forced refresh uses cached podcastindex_id -> skips /podcasts/byfeedurl
    // (/podcasts/byfeedurl has expect(1), /episodes/byfeedid has expect(2)).
    let refreshed = service
        .read_feed(feed.id, 10, 0, None, None, true)
        .await
        .unwrap();
    assert!(!refreshed.from_cache);
    assert_eq!(refreshed.items.len(), 1);

    // Updating the feed URL resets podcastindex_id so stale ID isn't reused.
    let updated = service
        .update_feed(
            feed.id,
            UpdateFeedPatch {
                url: Some(format!("{}/other.rss", origin_server.uri())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.podcastindex_id, None);
}

#[tokio::test]
async fn unindexed_atom_feed_falls_back_to_direct_and_skips_podcastindex_on_refresh() {
    let pi_server = MockServer::start().await;
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    let feed_url = format!("{}/atom.xml", origin_server.uri());

    // PodcastIndex returns empty array when feed is not indexed (common real-world PI response).
    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", feed_url.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feed": []
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/atom.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SAMPLE_ATOM))
        .expect(2)
        .mount(&origin_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_service(Some(pi_server.uri()), apple_server.uri(), clock);

    let feed = service
        .create_feed(feed_url, None, vec!["tech".into()], None, true)
        .await
        .unwrap();
    assert_eq!(feed.feed_type, "atom");
    assert_eq!(feed.podcastindex_id, None);
    assert_eq!(feed.title, "Systems Blog");

    // Forced refresh on a known Atom feed should go directly to origin (byfeedurl expect(1)).
    let refreshed = service
        .read_feed(feed.id, 10, 0, None, None, true)
        .await
        .unwrap();
    assert_eq!(refreshed.items.len(), 1);
    assert_eq!(refreshed.items[0].title, "Zero-Copy Parsers");
}

#[tokio::test]
async fn podcastindex_error_falls_back_gracefully_to_direct_rss_fetch() {
    let pi_server = MockServer::start().await;
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    let feed_url = format!("{}/podcast.rss", origin_server.uri());

    // /podcasts/byfeedurl succeeds, but /episodes/byfeedid fails with 503.
    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feed": {
                "id": 88888,
                "title": "Direct Fallback Show",
                "url": feed_url
            }
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/episodes/byfeedid"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/podcast.rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SAMPLE_RSS))
        .expect(1)
        .mount(&origin_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_service(Some(pi_server.uri()), apple_server.uri(), clock);

    let feed = service
        .create_feed(feed_url, None, vec!["podcasts".into()], None, true)
        .await
        .unwrap();
    assert_eq!(feed.feed_type, "podcast");

    let read = service
        .read_feed(feed.id, 10, 0, None, None, false)
        .await
        .unwrap();
    assert_eq!(read.items.len(), 1);
    assert_eq!(read.items[0].title, "Fallback Episode 1");
    assert_eq!(read.items[0].duration_secs, Some(754)); // 12:34
}

fn build_pi_client(base_url: String) -> PodcastIndexClient {
    PodcastIndexClient::new(
        base_url,
        "test-pi-key".to_string(),
        "test-pi-secret".to_string(),
        "syndicrate-test/0.1".to_string(),
        10,
    )
    .unwrap()
}

#[tokio::test]
async fn lookup_feed_by_url_returns_ok_none_on_http_400() {
    let pi_server = MockServer::start().await;
    let feed_url = "https://blog.example.com/atom.xml";

    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", feed_url))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "status": "false",
            "description": "Feed not found."
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    let client = build_pi_client(pi_server.uri());
    let result = client.lookup_feed_by_url(feed_url).await.unwrap();
    assert_eq!(result, None);
}

#[tokio::test]
async fn lookup_feed_by_url_returns_ok_none_on_http_404() {
    let pi_server = MockServer::start().await;
    let feed_url = "https://unindexed.example.com/feed.xml";

    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", feed_url))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&pi_server)
        .await;

    let client = build_pi_client(pi_server.uri());
    let result = client.lookup_feed_by_url(feed_url).await.unwrap();
    assert_eq!(result, None);
}

#[tokio::test]
async fn lookup_feed_by_url_returns_provider_unavailable_on_http_503() {
    let pi_server = MockServer::start().await;
    let feed_url = "https://show.example.com/podcast.rss";

    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", feed_url))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&pi_server)
        .await;

    let client = build_pi_client(pi_server.uri());
    let err = client.lookup_feed_by_url(feed_url).await.unwrap_err();
    assert!(
        matches!(&err, SyndicrateError::ProviderUnavailable(msg) if msg.contains("503")),
        "expected ProviderUnavailable(503), got: {err:?}"
    );
}

#[tokio::test]
async fn other_statuses_and_endpoints_still_return_provider_unavailable() {
    let pi_server = MockServer::start().await;
    let feed_url = "https://show.example.com/podcast.rss";

    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", "https://auth-fail.example.com/rss"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", feed_url))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .respond_with(ResponseTemplate::new(400))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/episodes/byfeedid"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&pi_server)
        .await;

    let client = build_pi_client(pi_server.uri());

    let err_401 = client
        .lookup_feed_by_url("https://auth-fail.example.com/rss")
        .await
        .unwrap_err();
    assert!(
        matches!(&err_401, SyndicrateError::ProviderUnavailable(msg) if msg.contains("401")),
        "expected ProviderUnavailable(401), got: {err_401:?}"
    );

    let err_429 = client.lookup_feed_by_url(feed_url).await.unwrap_err();
    assert!(
        matches!(&err_429, SyndicrateError::ProviderUnavailable(msg) if msg.contains("429")),
        "expected ProviderUnavailable(429), got: {err_429:?}"
    );

    let err_search = client.search("rust", 5).await.unwrap_err();
    assert!(
        matches!(&err_search, SyndicrateError::ProviderUnavailable(msg) if msg.contains("400")),
        "expected ProviderUnavailable(400) for /search/byterm, got: {err_search:?}"
    );

    let err_episodes = client
        .fetch_episodes_by_feed_id(75075, None, 10)
        .await
        .unwrap_err();
    assert!(
        matches!(&err_episodes, SyndicrateError::ProviderUnavailable(msg) if msg.contains("404")),
        "expected ProviderUnavailable(404) for /episodes/byfeedid, got: {err_episodes:?}"
    );
}

#[tokio::test]
async fn podcastindex_subsequent_refresh_sends_incremental_since_and_purge_resets_it() {
    let pi_server = MockServer::start().await;
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    let feed_url = format!("{}/podcast.rss", origin_server.uri());
    let initial_ts = 1_796_700_000_i64;
    let expected_since = (initial_ts - 86_400).to_string();

    Mock::given(method("GET"))
        .and(path("/podcast.rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SAMPLE_RSS))
        .expect(0)
        .mount(&origin_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", feed_url.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feed": {
                "id": 75075,
                "title": "Rustacean Station",
                "url": feed_url
            }
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/episodes/byfeedid"))
        .and(query_param("id", "75075"))
        .and(query_param("fulltext", "true"))
        .and(query_param_is_missing("since"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "items": [
                {
                    "id": 9001,
                    "guid": "ep-1",
                    "title": "Episode 1",
                    "link": "https://rustacean-station.org/episode/1",
                    "datePublished": 1796600000
                }
            ]
        })))
        .expect(2)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/episodes/byfeedid"))
        .and(query_param("id", "75075"))
        .and(query_param("fulltext", "true"))
        .and(query_param("since", expected_since.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "items": [
                {
                    "id": 9002,
                    "guid": "ep-2",
                    "title": "Episode 2",
                    "link": "https://rustacean-station.org/episode/2",
                    "datePublished": 1796701000
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    let clock = Arc::new(AtomicI64::new(initial_ts));
    let (service, _tel) = build_service(
        Some(pi_server.uri()),
        apple_server.uri(),
        Arc::clone(&clock),
    );

    let feed = service
        .create_feed(feed_url, None, vec!["podcasts".into()], None, true)
        .await
        .unwrap();
    assert_eq!(feed.podcastindex_id, Some(75075));
    assert_eq!(feed.last_fetched_at, Some(initial_ts));

    // Advance clock past freshness TTL (1800s) -> stale refresh sends since = last_fetched_at - 86400.
    clock.store(initial_ts + 2000, Ordering::SeqCst);
    let refreshed = service
        .read_feed(feed.id, 10, 0, None, None, false)
        .await
        .unwrap();
    assert!(!refreshed.from_cache);
    assert_eq!(refreshed.items.len(), 2);
    let guids: Vec<&str> = refreshed.items.iter().map(|i| i.guid.as_str()).collect();
    assert!(guids.contains(&"ep-1"));
    assert!(guids.contains(&"ep-2"));

    // purge_cache(true) clears last_fetched_at -> next refresh omits `since` to repopulate full history.
    service.purge_cache(true).await.unwrap();
    let repopulated = service
        .read_feed(feed.id, 10, 0, None, None, false)
        .await
        .unwrap();
    assert!(!repopulated.from_cache);
    assert_eq!(repopulated.items.len(), 1);
    assert_eq!(repopulated.items[0].guid, "ep-1");
}

#[tokio::test]
async fn unindexed_podcast_feed_skips_podcastindex_on_subsequent_refreshes() {
    let pi_server = MockServer::start().await;
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    let feed_url = format!("{}/podcast.rss", origin_server.uri());

    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", feed_url.as_str()))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/podcast.rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SAMPLE_RSS))
        .expect(2)
        .mount(&origin_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_service(Some(pi_server.uri()), apple_server.uri(), clock);

    let feed = service
        .create_feed(feed_url, None, vec!["podcasts".into()], None, true)
        .await
        .unwrap();
    assert_eq!(feed.feed_type, "podcast");
    assert_eq!(feed.podcastindex_id, None);
    assert!(feed.last_fetched_at.is_some(), "feed: {feed:?}");

    // Forced refresh should skip /podcasts/byfeedurl (expect(1)) and refresh directly via RSS.
    let refreshed = service
        .read_feed(feed.id, 10, 0, None, None, true)
        .await
        .unwrap();
    assert!(!refreshed.from_cache);
    assert_eq!(refreshed.items.len(), 1);
    assert_eq!(refreshed.items[0].guid, "rss-ep-1");
}

#[tokio::test]
async fn direct_read_feed_bypasses_podcastindex_for_origin_rss() {
    let pi_server = MockServer::start().await;
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    let feed_url = format!("{}/podcast.rss", origin_server.uri());

    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .and(query_param("url", feed_url.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feed": {
                "id": 99100,
                "title": "Example Podcast",
                "url": feed_url,
                "link": "https://example.com",
                "description": "Example show"
            }
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    // PodcastIndex only knows about Episode 1 (crawl lag).
    Mock::given(method("GET"))
        .and(path("/episodes/byfeedid"))
        .and(query_param("id", "99100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "items": [
                {
                    "id": 1,
                    "guid": "ep-1",
                    "title": "Episode 1",
                    "datePublished": 1_796_600_000i64,
                    "enclosureUrl": "https://cdn.example.com/ep1.mp3",
                    "enclosureType": "audio/mpeg",
                    "duration": 600
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    // Origin RSS already has Episode 2.
    let origin_rss = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
  <channel>
    <title>Example Podcast</title>
    <link>https://example.com</link>
    <description>Example show</description>
    <item>
      <guid>ep-2</guid>
      <title>Episode 2</title>
      <pubDate>Sun, 13 Dec 2026 22:00:00 GMT</pubDate>
      <enclosure url="https://cdn.example.com/ep2.mp3" length="12345" type="audio/mpeg" />
    </item>
    <item>
      <guid>ep-1</guid>
      <title>Episode 1</title>
      <pubDate>Sat, 12 Dec 2026 22:00:00 GMT</pubDate>
      <enclosure url="https://cdn.example.com/ep1.mp3" length="12345" type="audio/mpeg" />
    </item>
  </channel>
</rss>"#;

    Mock::given(method("GET"))
        .and(path("/podcast.rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(origin_rss))
        .expect(1)
        .mount(&origin_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_service(Some(pi_server.uri()), apple_server.uri(), clock);

    let feed = service
        .create_feed(feed_url, None, vec!["podcasts".into()], None, true)
        .await
        .unwrap();
    assert_eq!(feed.podcastindex_id, Some(99100));

    // direct=true bypasses TTL cache AND PodcastIndex (episodes/byfeedid stays expect(1)),
    // hitting origin_server (expect(1)) and returning Episode 2 immediately.
    let refreshed = service
        .read_feed_with_options(feed.id, 10, 0, None, None, false, true)
        .await
        .unwrap();
    assert!(!refreshed.from_cache);
    assert_eq!(refreshed.items[0].guid, "ep-2");
    assert_eq!(refreshed.items[0].title, "Episode 2");
}
