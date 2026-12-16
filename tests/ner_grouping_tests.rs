use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use rmcp::model::CallToolRequestParams;
use rmcp::ServiceExt;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use syndicrate::clients::apple::ApplePodcastsClient;
use syndicrate::clients::feed::ReqwestFeedFetcher;
use syndicrate::clients::{FallbackPodcastDirectory, PodcastDirectory};
use syndicrate::config::Config;
use syndicrate::ner::HttpGlinerEnricher;
use syndicrate::server::SyndicrateServer;
use syndicrate::service::{Clock, SyndicrateService};
use syndicrate::store::Store;
use syndicrate::telemetry::Telemetry;

const RSS_FEED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Test Feed</title>
    <link>https://test.example.com</link>
    <description>Test feed for NER grouping tests</description>
    <item>
      <guid>ner-001</guid>
      <title>NVIDIA unveils GB10 superchip</title>
      <link>https://test.example.com/1</link>
      <pubDate>Tue, 09 Dec 2026 10:00:00 GMT</pubDate>
      <description><![CDATA[NVIDIA announced the GB10 at its annual conference.]]></description>
    </item>
    <item>
      <guid>ner-002</guid>
      <title>NVIDIA stock rises on AI demand</title>
      <link>https://test.example.com/2</link>
      <pubDate>Tue, 09 Dec 2026 11:00:00 GMT</pubDate>
      <description><![CDATA[NVIDIA shares climbed on strong AI chip demand.]]></description>
    </item>
    <item>
      <guid>ner-003</guid>
      <title>Rust 1.100 released with async improvements</title>
      <link>https://test.example.com/3</link>
      <pubDate>Tue, 09 Dec 2026 12:00:00 GMT</pubDate>
      <description><![CDATA[Rust 1.100 ships with enhanced async/await support.]]></description>
    </item>
  </channel>
</rss>"#;

fn build_test_service(
    apple_url: String,
    now_clock: Arc<AtomicI64>,
) -> (SyndicrateService, Arc<Telemetry>) {
    let config = Config {
        enforce_ssrf_guard: false,
        max_response_bytes: 1024 * 1024,
        freshness_ttl_secs: 1800,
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

    let fallback: Arc<dyn PodcastDirectory> =
        Arc::new(ApplePodcastsClient::new(apple_url, config.user_agent.clone(), 5).unwrap());

    let directory = Arc::new(FallbackPodcastDirectory::new(
        None,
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

async fn seed_feed(service: &SyndicrateService, feed_url: &str) {
    service
        .create_feed(
            feed_url.to_string(),
            None,
            vec!["test".to_string()],
            None,
            true,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn dynamic_single_label_categories_grouping_with_uncategorized_and_cache_hit() {
    let ner_server = MockServer::start().await;
    let feed_server = MockServer::start().await;

    // Mock the feed fetch.
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_FEED))
        .mount(&feed_server)
        .await;

    // Mock the NER sidecar analyze endpoint (first call).
    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "fastino/gliner2.5-multi-v1",
            "device": "cpu",
            "duration_ms": 42,
            "results": [
                {
                    "categories": [{"label": "AI & Hardware", "confidence": 0.94}],
                    "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.98}]
                },
                {
                    "categories": [{"label": "AI & Hardware", "confidence": 0.91}],
                    "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.95}]
                },
                {
                    "categories": [],
                    "entities": [{"text": "Rust", "label": "technology", "confidence": 0.92}]
                }
            ]
        })))
        .expect(1)
        .mount(&ner_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));

    let enricher = HttpGlinerEnricher::new(ner_server.uri(), None, 5).unwrap();
    let service = service.with_enricher(Arc::new(enricher));

    let feed_url = format!("{}/feed.xml", feed_server.uri());
    seed_feed(&service, &feed_url).await;

    // First call: should hit the sidecar.
    let req = syndicrate::service::GroupDigestRequest {
        tag: None,
        feed_type: None,
        since: None,
        until: None,
        limit: 50,
        offset: 0,
        categories: Some(vec!["AI & Hardware".to_string(), "Security".to_string()]),
        multi_label: false,
        entity_types: None,
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };

    let resp = service.group_digest(req).await.unwrap();
    assert_eq!(resp.grouping_mode, "category");
    assert_eq!(resp.model, "fastino/gliner2.5-multi-v1");
    assert_eq!(resp.items_analyzed, 3);
    assert_eq!(resp.analysis_cache_hits, 0);

    // Should have "AI & Hardware" group and "Uncategorized" group.
    let labels: Vec<&str> = resp.groups.iter().map(|g| g.label.as_str()).collect();
    assert!(labels.contains(&"AI & Hardware"));
    assert!(labels.contains(&"Uncategorized"));

    // Verify top_entities aggregation for "AI & Hardware" group.
    let ai_group = resp
        .groups
        .iter()
        .find(|g| g.label == "AI & Hardware")
        .unwrap();
    assert_eq!(ai_group.top_entities.len(), 1);
    assert_eq!(ai_group.top_entities[0].text, "NVIDIA");
    assert_eq!(ai_group.top_entities[0].label, "organization");
    assert_eq!(ai_group.top_entities[0].count, 2);

    // Second call: should hit the cache (wiremock .expect(1) means no more calls allowed).
    let req2 = syndicrate::service::GroupDigestRequest {
        tag: None,
        feed_type: None,
        since: None,
        until: None,
        limit: 50,
        offset: 0,
        categories: Some(vec!["AI & Hardware".to_string(), "Security".to_string()]),
        multi_label: false,
        entity_types: None,
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };

    let resp2 = service.group_digest(req2).await.unwrap();
    assert_eq!(resp2.analysis_cache_hits, 3);
    assert_eq!(resp2.items_analyzed, 0);
}

#[tokio::test]
async fn changing_categories_triggers_new_schema_hash_without_clobbering_cache() {
    let ner_server1 = MockServer::start().await;
    let ner_server2 = MockServer::start().await;
    let feed_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_FEED))
        .mount(&feed_server)
        .await;

    // First schema: categories ["AI"].
    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "m1",
            "device": "cpu",
            "duration_ms": 10,
            "results": [
                {"categories": [{"label": "AI", "confidence": 0.9}], "entities": []},
                {"categories": [{"label": "AI", "confidence": 0.8}], "entities": []},
                {"categories": [], "entities": []}
            ]
        })))
        .expect(1)
        .mount(&ner_server1)
        .await;

    // Second schema: categories ["Security"] — different schema_hash, so cache miss.
    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "m2",
            "device": "cpu",
            "duration_ms": 10,
            "results": [
                {"categories": [{"label": "Security", "confidence": 0.7}], "entities": []},
                {"categories": [], "entities": []},
                {"categories": [], "entities": []}
            ]
        })))
        .expect(1)
        .mount(&ner_server2)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));

    let feed_url = format!("{}/feed.xml", feed_server.uri());
    seed_feed(&service, &feed_url).await;

    // First call with categories ["AI"] using ner_server1.
    let enricher1 = HttpGlinerEnricher::new(ner_server1.uri(), None, 5).unwrap();
    let service1 = service.clone().with_enricher(Arc::new(enricher1));

    let req1 = syndicrate::service::GroupDigestRequest {
        tag: None,
        feed_type: None,
        since: None,
        until: None,
        limit: 50,
        offset: 0,
        categories: Some(vec!["AI".to_string()]),
        multi_label: false,
        entity_types: None,
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };
    let resp1 = service1.group_digest(req1).await.unwrap();
    assert_eq!(resp1.items_analyzed, 3);

    // Second call with categories ["Security"] using ner_server2 — different schema, should miss cache.
    let enricher2 = HttpGlinerEnricher::new(ner_server2.uri(), None, 5).unwrap();
    let service2 = service.clone().with_enricher(Arc::new(enricher2));

    let req2 = syndicrate::service::GroupDigestRequest {
        tag: None,
        feed_type: None,
        since: None,
        until: None,
        limit: 50,
        offset: 0,
        categories: Some(vec!["Security".to_string()]),
        multi_label: false,
        entity_types: None,
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };
    let resp2 = service2.group_digest(req2).await.unwrap();
    assert_eq!(resp2.items_analyzed, 3);
    assert_eq!(resp2.analysis_cache_hits, 0);

    // Third call with original categories ["AI"] using ner_server1 — should hit cache from first call.
    let req3 = syndicrate::service::GroupDigestRequest {
        tag: None,
        feed_type: None,
        since: None,
        until: None,
        limit: 50,
        offset: 0,
        categories: Some(vec!["AI".to_string()]),
        multi_label: false,
        entity_types: None,
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };
    let resp3 = service1.group_digest(req3).await.unwrap();
    assert_eq!(resp3.items_analyzed, 0);
    assert_eq!(resp3.analysis_cache_hits, 3);
}

#[tokio::test]
async fn multi_label_places_item_in_multiple_buckets() {
    let ner_server = MockServer::start().await;
    let feed_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_FEED))
        .mount(&feed_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "m",
            "device": "cpu",
            "duration_ms": 10,
            "results": [
                {
                    "categories": [
                        {"label": "AI", "confidence": 0.9},
                        {"label": "Hardware", "confidence": 0.7}
                    ],
                    "entities": []
                },
                {"categories": [{"label": "AI", "confidence": 0.8}], "entities": []},
                {"categories": [], "entities": []}
            ]
        })))
        .expect(1)
        .mount(&ner_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));

    let enricher = HttpGlinerEnricher::new(ner_server.uri(), None, 5).unwrap();
    let service = service.with_enricher(Arc::new(enricher));

    let feed_url = format!("{}/feed.xml", feed_server.uri());
    seed_feed(&service, &feed_url).await;

    let req = syndicrate::service::GroupDigestRequest {
        tag: None,
        feed_type: None,
        since: None,
        until: None,
        limit: 50,
        offset: 0,
        categories: Some(vec!["AI".to_string(), "Hardware".to_string()]),
        multi_label: true,
        entity_types: None,
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };

    let resp = service.group_digest(req).await.unwrap();
    let labels: Vec<&str> = resp.groups.iter().map(|g| g.label.as_str()).collect();

    // First item should be in both "AI" and "Hardware" buckets.
    assert!(labels.contains(&"AI"));
    assert!(labels.contains(&"Hardware"));

    // Find the AI group and check it has 2 items (first item + second item).
    let ai_group = resp.groups.iter().find(|g| g.label == "AI").unwrap();
    assert_eq!(ai_group.item_count, 2);

    // Hardware group should have 1 item.
    let hw_group = resp.groups.iter().find(|g| g.label == "Hardware").unwrap();
    assert_eq!(hw_group.item_count, 1);
}

#[tokio::test]
async fn omitting_categories_runs_entity_driven_clustering_with_other() {
    let ner_server = MockServer::start().await;
    let feed_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_FEED))
        .mount(&feed_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "m",
            "device": "cpu",
            "duration_ms": 10,
            "results": [
                {
                    "categories": [],
                    "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.95}]
                },
                {
                    "categories": [],
                    "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.90}]
                },
                {
                    "categories": [],
                    "entities": [{"text": "Rust", "label": "technology", "confidence": 0.92}]
                }
            ]
        })))
        .expect(1)
        .mount(&ner_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));

    let enricher = HttpGlinerEnricher::new(ner_server.uri(), None, 5).unwrap();
    let service = service.with_enricher(Arc::new(enricher));

    let feed_url = format!("{}/feed.xml", feed_server.uri());
    seed_feed(&service, &feed_url).await;

    let req = syndicrate::service::GroupDigestRequest {
        tag: None,
        feed_type: None,
        since: None,
        until: None,
        limit: 50,
        offset: 0,
        categories: None, // Omit categories for entity clustering.
        multi_label: false,
        entity_types: Some(vec!["organization".to_string(), "technology".to_string()]),
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };

    let resp = service.group_digest(req).await.unwrap();
    assert_eq!(resp.grouping_mode, "entity");

    // Should have "NVIDIA" cluster (2 items) and "Other" (1 item for Rust singleton).
    let labels: Vec<&str> = resp.groups.iter().map(|g| g.label.as_str()).collect();
    assert!(labels.contains(&"NVIDIA"));
    assert!(labels.contains(&"Other"));

    let nvidia_group = resp.groups.iter().find(|g| g.label == "NVIDIA").unwrap();
    assert_eq!(nvidia_group.item_count, 2);
    assert_eq!(nvidia_group.grouping_basis, "entity");

    let other_group = resp.groups.iter().find(|g| g.label == "Other").unwrap();
    assert_eq!(other_group.item_count, 1);
}

#[tokio::test]
async fn unconfigured_ner_url_returns_actionable_error() {
    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));

    // No enricher attached — should return ProviderUnavailable.
    let req = syndicrate::service::GroupDigestRequest {
        tag: None,
        feed_type: None,
        since: None,
        until: None,
        limit: 50,
        offset: 0,
        categories: Some(vec!["AI".to_string()]),
        multi_label: false,
        entity_types: None,
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };

    let err = service.group_digest(req).await.unwrap_err();
    let err_msg = format!("{err:?}");
    assert!(
        err_msg.contains("NER sidecar is not configured"),
        "expected actionable error, got: {err_msg}"
    );
    assert!(
        err_msg.contains("SYNDICRATE_NER_URL"),
        "expected env var hint, got: {err_msg}"
    );
}

#[tokio::test]
async fn duplex_mcp_group_digest_verifies_output_schema_and_telemetry() {
    let ner_server = MockServer::start().await;
    let feed_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_FEED))
        .mount(&feed_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "m",
            "device": "cpu",
            "duration_ms": 10,
            "results": [
                {"categories": [{"label": "AI", "confidence": 0.9}], "entities": []},
                {"categories": [{"label": "AI", "confidence": 0.8}], "entities": []},
                {"categories": [], "entities": []}
            ]
        })))
        .expect(1)
        .mount(&ner_server)
        .await;

    // Use a clock that's after the feed items (Dec 9, 2026 12:00:00 GMT = 1796817600).
    let clock = Arc::new(AtomicI64::new(1_796_900_000)); // Dec 11, 2026, well within 24h of Dec 9 items.
    let (service, telemetry) =
        build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));

    let enricher = HttpGlinerEnricher::new(ner_server.uri(), None, 5).unwrap();
    let service = service.with_enricher(Arc::new(enricher));

    let feed_url = format!("{}/feed.xml", feed_server.uri());
    seed_feed(&service, &feed_url).await;

    // Check that items were actually fetched.
    let digest_check = service
        .get_digest_filtered(None, None, None, None, 10, 0, false, false, None)
        .await
        .unwrap();
    eprintln!(
        "Digest check: total={}, items={}",
        digest_check.total,
        digest_check.items.len()
    );

    // Set up duplex MCP client.
    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // Call group_digest via MCP.
    let args = json!({
        "categories": ["AI"],
        "include_summary": false,
        "summary_max_chars": 100,
        "since": "7d"  // Use a wider window to ensure items are found.
    })
    .as_object()
    .cloned()
    .unwrap();
    let call_result = client
        .call_tool(CallToolRequestParams::new("group_digest").with_arguments(args))
        .await
        .unwrap();

    // Verify the response has the expected structure.
    eprintln!("call_result.is_error: {:?}", call_result.is_error);
    let content = call_result.content.first().unwrap();
    let text = content.as_text().unwrap().text.as_str();
    eprintln!("response text: {text}");
    let parsed: serde_json::Value = serde_json::from_str(text).unwrap();

    // Verify output schema fields.
    assert!(parsed.get("grouping_mode").is_some());
    assert!(parsed.get("model").is_some());
    assert!(parsed.get("groups").is_some());
    assert!(parsed.get("items_analyzed").is_some());
    assert!(parsed.get("analysis_cache_hits").is_some());

    // Verify include_summary=false stripped summaries.
    let groups = parsed["groups"].as_array().unwrap();
    for group in groups {
        let items = group["items"].as_array().unwrap();
        for item in items {
            assert!(
                item["item"]["summary"].is_null(),
                "summary should be null when include_summary=false"
            );
        }
    }

    // Verify zero-PII ner counters in telemetry (check directly, not via MCP).
    let snapshot = telemetry.snapshot(None);
    let ner = &snapshot.ner;
    eprintln!(
        "NER telemetry: enabled={}, batches={}, items_analyzed={}, cache_hits={}, errors={}",
        ner.enabled, ner.batches, ner.items_analyzed, ner.cache_hits, ner.errors
    );
    assert!(!ner.enabled); // Not enabled via telemetry in this test.
    assert!(
        ner.batches >= 1,
        "expected batches >= 1, got {}",
        ner.batches
    );
    assert!(
        ner.items_analyzed >= 1,
        "expected items_analyzed >= 1, got {}",
        ner.items_analyzed
    );
    assert_eq!(ner.errors, 0);

    let _ = client.cancel().await;
    let _ = server_handle.await;
}
