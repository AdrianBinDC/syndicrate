use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use rmcp::model::CallToolRequestParams;
use rmcp::ServiceExt as RmcpServiceExt;
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use syndicrate::clients::apple::ApplePodcastsClient;
use syndicrate::clients::feed::ReqwestFeedFetcher;
use syndicrate::clients::podcastindex::PodcastIndexClient;
use syndicrate::clients::{FallbackPodcastDirectory, PodcastDirectory};
use syndicrate::config::Config;
use syndicrate::error::SyndicrateError;
use syndicrate::server::SyndicrateServer;
use syndicrate::service::{Clock, SyndicrateService};
use syndicrate::store::Store;
use syndicrate::telemetry::Telemetry;

const SAMPLE_RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
  <channel>
    <title>Preview Test Feed</title>
    <link>https://preview.example.com</link>
    <description><![CDATA[<p>Latest &mdash; episodes &amp; updates.</p>]]></description>
    <item>
      <guid>ep-old</guid>
      <title>Older Episode</title>
      <link>https://preview.example.com/old</link>
      <pubDate>Sun, 01 Nov 2026 12:00:00 GMT</pubDate>
      <description><![CDATA[<p>Older summary text.</p>]]></description>
      <enclosure url="https://cdn.preview.example.com/old.mp3" length="1000" type="audio/mpeg" />
      <itunes:duration>10:05</itunes:duration>
    </item>
    <item>
      <guid>ep-new</guid>
      <title>Newest Episode</title>
      <link>https://preview.example.com/new</link>
      <pubDate>Tue, 08 Dec 2026 12:00:00 GMT</pubDate>
      <description><![CDATA[<p>Newest summary with <code>Option&lt;u32&gt;</code> &rsquo;26.</p>]]></description>
      <enclosure url="https://cdn.preview.example.com/new.mp3" length="2000" type="audio/mpeg" />
      <itunes:duration>16:35</itunes:duration>
    </item>
  </channel>
</rss>"#;

fn build_service(
    pi_base_url: Option<String>,
    apple_base_url: String,
    enforce_ssrf: bool,
    now_clock: Arc<AtomicI64>,
) -> (SyndicrateService, Arc<Telemetry>) {
    let mut config = Config {
        freshness_ttl_secs: 1800,
        retention_days: 30,
        enforce_ssrf_guard: enforce_ssrf,
        apple_base_url: apple_base_url.clone(),
        user_agent: "syndicrate-test/0.1".to_string(),
        ..Config::default()
    };

    let telemetry = Arc::new(Telemetry::new(false));
    let store = Store::open_in_memory().unwrap();
    let fetcher = Arc::new(
        ReqwestFeedFetcher::new(config.user_agent.clone(), 10, 1024 * 1024, enforce_ssrf).unwrap(),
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
async fn preview_feed_uses_podcastindex_and_does_not_persist_to_store() {
    let pi_server = MockServer::start().await;
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    let feed_url = format!("{}/podcast.rss", origin_server.uri());

    // Origin must not be called when PodcastIndex serves the preview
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
                "id": 920666,
                "title": "Podcasting 2.0",
                "url": feed_url,
                "link": "https://podcastindex.org",
                "description": "<p>Building the future of podcasting.</p>"
            }
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/episodes/byfeedid"))
        .and(query_param("id", "920666"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "items": [
                {
                    "id": 1,
                    "guid": "pc20-ep-2",
                    "title": "Episode 275",
                    "description": "<p>Full body with chapters &amp; transcripts.</p>",
                    "datePublished": 1796690000,
                    "enclosureUrl": "https://cdn.example.com/275.mp3",
                    "enclosureType": "audio/mpeg",
                    "duration": 5400,
                    "chaptersUrl": "https://cdn.example.com/275.chapters.json",
                    "transcripts": [{"url": "https://cdn.example.com/275.vtt", "type": "text/vtt"}],
                    "persons": [{"name": "Adam Curry", "role": "host"}]
                },
                {
                    "id": 2,
                    "guid": "pc20-ep-1",
                    "title": "Episode 274",
                    "description": "<p>Earlier episode.</p>",
                    "datePublished": 1796085200,
                    "enclosureUrl": "https://cdn.example.com/274.mp3",
                    "enclosureType": "audio/mpeg",
                    "duration": 5100
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_service(Some(pi_server.uri()), apple_server.uri(), false, clock);

    let preview = service
        .preview_feed(&feed_url, 1, None, None, false)
        .await
        .unwrap();

    assert_eq!(preview.title, "Podcasting 2.0");
    assert_eq!(preview.feed_type, "podcast");
    assert_eq!(preview.provider, "podcastindex");
    assert_eq!(preview.podcastindex_id, Some(920666));
    assert_eq!(preview.total_items, 2);
    assert_eq!(preview.items.len(), 1);
    assert_eq!(preview.items[0].title, "Episode 275");
    assert_eq!(
        preview.items[0].published_at_iso.as_deref(),
        Some("2026-12-08T00:33:20Z")
    );
    assert_eq!(preview.items[0].duration_secs, Some(5400));
    assert_eq!(
        preview.items[0].chapters_url.as_deref(),
        Some("https://cdn.example.com/275.chapters.json")
    );
    assert_eq!(preview.items[0].transcripts.len(), 1);
    assert_eq!(preview.items[0].persons.len(), 1);
    // Compact by default: content_text omitted when include_content=false
    assert_eq!(preview.items[0].content_text, None);

    // Zero database persistence!
    assert!(service.list_feeds(None, None).await.unwrap().is_empty());
    let counts = service.stats().await.unwrap().store.unwrap();
    assert_eq!(counts.feeds, 0);
    assert_eq!(counts.cached_items, 0);
}

#[tokio::test]
async fn preview_feed_falls_back_to_direct_rss_honors_since_and_include_content() {
    let pi_server = MockServer::start().await;
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    let feed_url = format!("{}/feed.xml", origin_server.uri());

    // PodcastIndex returns 400 (unindexed) -> clean fallback to direct RSS
    Mock::given(method("GET"))
        .and(path("/podcasts/byfeedurl"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SAMPLE_RSS))
        .mount(&origin_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_750_000));
    let (service, _tel) = build_service(Some(pi_server.uri()), apple_server.uri(), false, clock);

    // Filter with `since` (2026-12-01T00:00:00Z = 1796083200) -> only Newest Episode matches
    let filtered = service
        .preview_feed(&feed_url, 10, Some(1_796_083_200), None, false)
        .await
        .unwrap();
    assert_eq!(filtered.provider, "direct");
    assert_eq!(filtered.feed_type, "podcast");
    assert_eq!(filtered.podcastindex_id, None);
    assert_eq!(filtered.title, "Preview Test Feed");
    assert_eq!(filtered.total_items, 1);
    assert_eq!(filtered.items.len(), 1);
    assert_eq!(filtered.items[0].guid, "ep-new");
    assert_eq!(
        filtered.items[0].published_at_iso.as_deref(),
        Some("2026-12-08T12:00:00Z")
    );
    assert_eq!(filtered.items[0].duration_secs, Some(995)); // 16:35
    assert_eq!(filtered.items[0].content_text, None);

    // Without `since`, items are sorted newest-first
    let all = service
        .preview_feed(&feed_url, 10, None, None, true)
        .await
        .unwrap();
    assert_eq!(all.total_items, 2);
    assert_eq!(all.items[0].guid, "ep-new");
    assert_eq!(all.items[1].guid, "ep-old");

    // Still zero database persistence
    assert!(service.list_feeds(None, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn preview_feed_enforces_ssrf_guard() {
    let apple_server = MockServer::start().await;
    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_service(None, apple_server.uri(), true, clock);

    let err = service
        .preview_feed("http://127.0.0.1:8091/health", 5, None, None, false)
        .await
        .unwrap_err();
    assert!(matches!(err, SyndicrateError::UnsafeUrl(_)));
    assert_eq!(service.stats().await.unwrap().security.ssrf_blocks, 1);
}

#[tokio::test]
async fn preview_feed_mcp_tool_wire_protocol_and_schema() {
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    let rich_json_feed = json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Wire Preview Blog",
        "home_page_url": "https://wire.example.com/",
        "items": [
            {
                "id": "w-1",
                "url": "https://wire.example.com/1",
                "title": "Fresh Post",
                "summary": "Short summary.",
                "content_text": "Full long body content for preview.",
                "date_published": chrono::Utc::now().to_rfc3339()
            }
        ]
    });

    Mock::given(method("GET"))
        .and(path("/feed.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(rich_json_feed))
        .mount(&origin_server)
        .await;

    let clock = Arc::new(AtomicI64::new(chrono::Utc::now().timestamp()));
    let (service, _tel) = build_service(None, apple_server.uri(), false, clock);
    let server = SyndicrateServer::new(service.clone());

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // Verify tool is advertised in tools/list with expected schema
    let tools = client.list_all_tools().await.unwrap();
    let preview_tool = tools
        .iter()
        .find(|t| t.name.as_ref() == "preview_feed")
        .expect("missing preview_feed tool");
    let schema = serde_json::to_value(preview_tool).unwrap();
    let props = &schema["inputSchema"]["properties"];
    assert!(props.get("url").is_some());
    assert!(props.get("limit").is_some());
    assert!(props.get("since").is_some());
    assert!(props.get("until").is_some());
    assert!(props.get("include_summary").is_some());
    assert!(props.get("include_content").is_some());
    assert!(props["since"]["description"]
        .as_str()
        .unwrap_or_default()
        .contains("7d"));

    // Default call omits content_text while including summary and published_at_iso
    let feed_url = format!("{}/feed.json", origin_server.uri());
    let args = json!({ "url": feed_url, "limit": 5, "since": "7d" })
        .as_object()
        .cloned()
        .unwrap();
    let res = client
        .call_tool(CallToolRequestParams::new("preview_feed").with_arguments(args))
        .await
        .unwrap();
    assert!(!res.is_error.unwrap_or(false));
    let first = serde_json::to_value(res.content.first().unwrap()).unwrap();
    let raw_text = first["text"].as_str().unwrap();
    assert!(!raw_text.contains("\n  "), "expected compact JSON output");
    let payload: serde_json::Value = serde_json::from_str(raw_text).unwrap();
    assert_eq!(payload["title"], "Wire Preview Blog");
    assert_eq!(payload["feed_type"], "json");
    assert_eq!(payload["provider"], "direct");
    assert_eq!(payload["items"].as_array().unwrap().len(), 1);
    assert!(payload["items"][0].get("content_text").is_none());
    assert_eq!(payload["items"][0]["summary"], "Short summary.");
    assert!(payload["items"][0]["published_at_iso"].as_str().is_some());

    // include_summary: false omits summary for compact headline output
    let args_headlines = json!({ "url": feed_url, "include_summary": false })
        .as_object()
        .cloned()
        .unwrap();
    let res_headlines = client
        .call_tool(CallToolRequestParams::new("preview_feed").with_arguments(args_headlines))
        .await
        .unwrap();
    assert!(!res_headlines.is_error.unwrap_or(false));
    let first_hl = serde_json::to_value(res_headlines.content.first().unwrap()).unwrap();
    let payload_hl: serde_json::Value =
        serde_json::from_str(first_hl["text"].as_str().unwrap()).unwrap();
    assert!(payload_hl["items"][0].get("summary").is_none());
    assert!(payload_hl["items"][0].get("content_text").is_none());
    assert_eq!(payload_hl["items"][0]["title"], "Fresh Post");

    // Opt-in include_content: true includes content_text
    let args_full = json!({ "url": feed_url, "include_content": true })
        .as_object()
        .cloned()
        .unwrap();
    let res_full = client
        .call_tool(CallToolRequestParams::new("preview_feed").with_arguments(args_full))
        .await
        .unwrap();
    assert!(!res_full.is_error.unwrap_or(false));
    let first_full = serde_json::to_value(res_full.content.first().unwrap()).unwrap();
    let payload_full: serde_json::Value =
        serde_json::from_str(first_full["text"].as_str().unwrap()).unwrap();
    assert!(payload_full["items"][0]["content_text"]
        .as_str()
        .unwrap_or_default()
        .contains("Full long body content"));

    // Still 0 subscriptions persisted
    assert!(service.list_feeds(None, None).await.unwrap().is_empty());

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn spawn_blocking_parse_handles_valid_and_malformed_feeds() {
    let origin_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/valid.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/rss+xml")
                .set_body_string(SAMPLE_RSS),
        )
        .mount(&origin_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/malformed.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/xml")
                .set_body_string("<rss><channel><title>broken"),
        )
        .mount(&origin_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_797_000_000));
    let (service, _tel) = build_service(None, apple_server.uri(), false, clock);

    let valid_url = format!("{}/valid.xml", origin_server.uri());
    let malformed_url = format!("{}/malformed.xml", origin_server.uri());

    // preview_feed: valid succeeds, malformed returns SyndicrateError::Parse
    let preview_ok = service
        .preview_feed(&valid_url, 5, None, None, false)
        .await
        .expect("valid feed preview should succeed");
    assert_eq!(preview_ok.items.len(), 2);

    let preview_err = service
        .preview_feed(&malformed_url, 5, None, None, false)
        .await
        .expect_err("malformed feed preview should fail");
    assert!(
        matches!(preview_err, SyndicrateError::Parse(_)),
        "expected SyndicrateError::Parse, got {preview_err:?}"
    );

    // read_feed (via create_feed + refresh_feed_internal): valid succeeds, malformed returns Parse
    let created_valid = service
        .create_feed(
            valid_url,
            Some("Valid Feed".to_string()),
            vec![],
            None,
            false,
        )
        .await
        .expect("creating valid feed should succeed");
    let read_ok = service
        .read_feed(created_valid.id, 5, 0, None, None, true)
        .await
        .expect("reading valid feed should succeed");
    assert_eq!(read_ok.items.len(), 2);

    let created_malformed = service
        .create_feed(
            malformed_url,
            Some("Malformed Feed".to_string()),
            vec![],
            None,
            false,
        )
        .await
        .expect("creating malformed feed subscription should succeed");
    let read_err = service
        .read_feed(created_malformed.id, 5, 0, None, None, true)
        .await
        .expect_err("refreshing malformed feed should fail");
    assert!(
        matches!(read_err, SyndicrateError::Parse(_)),
        "expected SyndicrateError::Parse, got {read_err:?}"
    );
}
