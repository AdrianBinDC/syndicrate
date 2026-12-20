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
      <description><![CDATA[NVIDIA announced the GB10 Blackwell desktop AI superchip at its annual developer conference with unified memory architecture.]]></description>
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
async fn reject_category_items_fall_into_uncategorized_not_a_topic_bucket() {
    let ner_server = MockServer::start().await;
    let feed_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_FEED))
        .mount(&feed_server)
        .await;

    // Digest is newest-first, so sidecar results map: [0]->ner-003, [1]->ner-002, [2]->ner-001.
    // ner-001 is off-topic and gets only the reserved reject label; the others get real topics.
    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "fastino/gliner2.5-multi-v1",
            "device": "cpu",
            "duration_ms": 42,
            "results": [
                {
                    "categories": [{"label": "Security", "confidence": 0.9}],
                    "entities": []
                },
                {
                    "categories": [{"label": "AI & Hardware", "confidence": 0.94}],
                    "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.95}]
                },
                {
                    "categories": [{"label": syndicrate::ner::REJECT_CATEGORY, "confidence": 0.97}],
                    "entities": []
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
    assert_eq!(resp.items_analyzed, 3);

    // The reserved reject label must never surface as a group label.
    let labels: Vec<&str> = resp.groups.iter().map(|g| g.label.as_str()).collect();
    assert!(!labels.contains(&syndicrate::ner::REJECT_CATEGORY));

    // The item that only matched the reject label lands in Uncategorized.
    let uncategorized = resp
        .groups
        .iter()
        .find(|g| g.label == "Uncategorized")
        .expect("Uncategorized group");
    assert_eq!(uncategorized.item_count, 1);
    assert_eq!(uncategorized.items[0].item.guid, "ner-001");

    // Real topics still route to their own buckets.
    let ai = resp
        .groups
        .iter()
        .find(|g| g.label == "AI & Hardware")
        .expect("AI & Hardware group");
    assert_eq!(ai.item_count, 1);
    assert_eq!(ai.items[0].item.guid, "ner-002");

    let security = resp
        .groups
        .iter()
        .find(|g| g.label == "Security")
        .expect("Security group");
    assert_eq!(security.item_count, 1);
    assert_eq!(security.items[0].item.guid, "ner-003");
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
                {
                    "categories": [{"label": "AI", "confidence": 0.9}],
                    "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.95}]
                },
                {
                    "categories": [{"label": "AI", "confidence": 0.8}],
                    "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.90}]
                },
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
                {
                    "categories": [{"label": "AI", "confidence": 0.9}],
                    "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.95}]
                },
                {
                    "categories": [{"label": "AI", "confidence": 0.8}],
                    "entities": [{"text": "NVIDIA", "label": "organization", "confidence": 0.90}]
                },
                {"categories": [], "entities": []}
            ]
        })))
        .expect(1)
        .mount(&ner_server)
        .await;

    // Use a clock after the feed items (Dec 9, 2026 12:00:00 GMT = 1796817600).
    let clock = Arc::new(AtomicI64::new(1_796_900_000));
    let (service, telemetry) =
        build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));
    telemetry.set_ner_enabled(true);

    let enricher = HttpGlinerEnricher::new(ner_server.uri(), None, 5).unwrap();
    let service = service.with_enricher(Arc::new(enricher));

    let feed_url = format!("{}/feed.xml", feed_server.uri());
    seed_feed(&service, &feed_url).await;

    // Set up duplex MCP client.
    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // Verify group_digest exposes an object-rooted outputSchema in tools/list.
    let tools = client.list_all_tools().await.unwrap();
    let group_tool = tools
        .iter()
        .find(|t| t.name == "group_digest")
        .expect("group_digest must be registered");
    let schema = group_tool
        .output_schema
        .as_ref()
        .expect("group_digest must expose outputSchema");
    assert_eq!(schema.get("type"), Some(&json!("object")));

    // Call 1 (cold cache): verify summary_max_chars truncation & structuredContent.
    let args1 = json!({
        "categories": ["AI"],
        "include_summary": true,
        "summary_max_chars": 40,
        "since": "2026-12-01"
    })
    .as_object()
    .cloned()
    .unwrap();
    let call_result1 = client
        .call_tool(CallToolRequestParams::new("group_digest").with_arguments(args1))
        .await
        .unwrap();
    assert_ne!(call_result1.is_error, Some(true));
    assert!(call_result1.structured_content.is_some());

    let text1 = call_result1
        .content
        .first()
        .unwrap()
        .as_text()
        .unwrap()
        .text
        .as_str();
    let parsed1: serde_json::Value = serde_json::from_str(text1).unwrap();
    assert_eq!(parsed1["grouping_mode"], "category");
    assert_eq!(parsed1["model"], "m");
    assert_eq!(parsed1["items_analyzed"], 3);
    assert_eq!(parsed1["analysis_cache_hits"], 0);
    let groups1 = parsed1["groups"].as_array().unwrap();
    assert!(!groups1.is_empty());

    let mut found_truncated = false;
    for group in groups1 {
        for item in group["items"].as_array().unwrap() {
            assert!(
                item.get("entities").is_none(),
                "per-item entities should be omitted by default (include_item_entities=false)"
            );
            if let Some(summary) = item["item"]["summary"].as_str() {
                assert!(summary.chars().count() <= 40);
                if summary.ends_with('…') {
                    found_truncated = true;
                }
            }
        }
    }
    assert!(
        found_truncated,
        "expected long summary to be truncated to <= 40 chars"
    );

    // Call 2 (warm cache): include_summary=false strips summaries and include_item_entities=true
    // opts in to per-item entity arrays while keeping group top_entities and model.
    let args2 = json!({
        "categories": ["AI"],
        "include_summary": false,
        "include_item_entities": true,
        "since": "2026-12-01"
    })
    .as_object()
    .cloned()
    .unwrap();
    let call_result2 = client
        .call_tool(CallToolRequestParams::new("group_digest").with_arguments(args2))
        .await
        .unwrap();
    assert_ne!(call_result2.is_error, Some(true));
    let text2 = call_result2
        .content
        .first()
        .unwrap()
        .as_text()
        .unwrap()
        .text
        .as_str();
    let parsed2: serde_json::Value = serde_json::from_str(text2).unwrap();
    assert_eq!(parsed2["model"], "m");
    assert_eq!(parsed2["items_analyzed"], 0);
    assert_eq!(parsed2["analysis_cache_hits"], 3);
    let groups2 = parsed2["groups"].as_array().unwrap();
    assert!(!groups2.is_empty());
    let ai_group2 = groups2.iter().find(|g| g["label"] == "AI").unwrap();
    assert_eq!(ai_group2["top_entities"][0]["text"], "NVIDIA");
    assert_eq!(ai_group2["top_entities"][0]["count"], 2);
    assert!(
        !ai_group2["items"][0]["entities"]
            .as_array()
            .unwrap()
            .is_empty(),
        "per-item entities should be present when include_item_entities=true"
    );
    for group in groups2 {
        for item in group["items"].as_array().unwrap() {
            assert!(
                item["item"]["summary"].is_null(),
                "summary should be null when include_summary=false"
            );
        }
    }

    // Call 3: verify zero-PII ner counters via MCP get_stats.
    let stats_result = client
        .call_tool(CallToolRequestParams::new("get_stats"))
        .await
        .unwrap();
    assert_ne!(stats_result.is_error, Some(true));
    let stats_text = stats_result
        .content
        .first()
        .unwrap()
        .as_text()
        .unwrap()
        .text
        .as_str();
    let stats: serde_json::Value = serde_json::from_str(stats_text).unwrap();
    assert_eq!(stats["ner"]["enabled"], true);
    // Only the 1 cold sidecar call counts toward batches (warm cache hit does not dilute avg_batch_ms).
    assert_eq!(stats["ner"]["batches"], 1);
    assert_eq!(stats["ner"]["items_analyzed"], 3);
    assert_eq!(stats["ner"]["cache_hits"], 3);
    assert_eq!(stats["ner"]["errors"], 0);
    assert_eq!(stats["store"]["cached_analyses"], 3);
    assert!(!stats_text.contains("NVIDIA"));
    assert!(!stats_text.contains("GB10"));

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn sidecar_error_increments_ner_error_telemetry() {
    let ner_server = MockServer::start().await;
    let feed_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_FEED))
        .mount(&feed_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&ner_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, telemetry) =
        build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));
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
        categories: Some(vec!["AI".to_string()]),
        multi_label: false,
        entity_types: None,
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };

    let err = service.group_digest(req).await.unwrap_err();
    assert!(matches!(
        err,
        syndicrate::error::SyndicrateError::ProviderUnavailable(_)
    ));

    let snap = telemetry.snapshot(None);
    assert_eq!(snap.ner.batches, 1);
    assert_eq!(snap.ner.errors, 1);
    assert_eq!(snap.ner.items_analyzed, 3);
}

#[tokio::test]
async fn invalid_inputs_rejected_locally_without_calling_sidecar() {
    let ner_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&ner_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, _tel) = build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));
    let enricher = HttpGlinerEnricher::new(ner_server.uri(), None, 5).unwrap();
    let service = service.with_enricher(Arc::new(enricher));

    let base_req = || syndicrate::service::GroupDigestRequest {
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

    let mut bad_threshold = base_req();
    bad_threshold.threshold = Some(0.0);
    assert!(matches!(
        service.group_digest(bad_threshold).await.unwrap_err(),
        syndicrate::error::SyndicrateError::InvalidInput(_)
    ));

    let mut bad_cls_threshold = base_req();
    bad_cls_threshold.classification_threshold = Some(1.5);
    assert!(matches!(
        service.group_digest(bad_cls_threshold).await.unwrap_err(),
        syndicrate::error::SyndicrateError::InvalidInput(_)
    ));

    let mut too_many_cats = base_req();
    too_many_cats.categories = Some((0..33).map(|i| format!("Cat{i}")).collect());
    assert!(matches!(
        service.group_digest(too_many_cats).await.unwrap_err(),
        syndicrate::error::SyndicrateError::InvalidInput(_)
    ));

    let mut too_many_entities = base_req();
    too_many_entities.entity_types = Some((0..17).map(|i| format!("ent{i}")).collect());
    assert!(matches!(
        service.group_digest(too_many_entities).await.unwrap_err(),
        syndicrate::error::SyndicrateError::InvalidInput(_)
    ));
}

#[tokio::test]
async fn mismatched_sidecar_result_length_errors_and_does_not_cache() {
    let ner_server = MockServer::start().await;
    let feed_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_FEED))
        .mount(&feed_server)
        .await;

    // Return 1 result for 3 items -> violates Section 1.1 invariant.
    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "m",
            "device": "cpu",
            "duration_ms": 5,
            "results": [{"categories": [], "entities": []}]
        })))
        .expect(1)
        .mount(&ner_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_700_000));
    let (service, telemetry) =
        build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));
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
        categories: Some(vec!["AI".to_string()]),
        multi_label: false,
        entity_types: None,
        threshold: None,
        classification_threshold: None,
        refresh_stale: false,
        background_refresh: false,
    };

    let err = service.group_digest(req).await.unwrap_err();
    assert!(matches!(
        err,
        syndicrate::error::SyndicrateError::ProviderUnavailable(_)
    ));
    assert_eq!(telemetry.snapshot(None).ner.errors, 1);
    assert_eq!(
        service
            .stats()
            .await
            .unwrap()
            .store
            .unwrap()
            .cached_analyses,
        0
    );
}

#[tokio::test]
async fn group_digest_preserves_newest_first_order_and_model_on_cache_hit() {
    let ner_server = MockServer::start().await;
    let feed_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_FEED))
        .mount(&feed_server)
        .await;

    // Digest returns items newest-first: ner-003 (12:00), ner-002 (11:00), ner-001 (10:00).
    Mock::given(method("POST"))
        .and(path("/v1/analyze"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "fastino/gliner2.5-multi-v1",
            "device": "cpu",
            "duration_ms": 10,
            "results": [
                {"categories": [], "entities": []},
                {"categories": [{"label": "AI", "confidence": 0.9}], "entities": []},
                {"categories": [{"label": "AI", "confidence": 0.9}], "entities": []}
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

    let make_req = || syndicrate::service::GroupDigestRequest {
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

    let resp1 = service.group_digest(make_req()).await.unwrap();
    let ai1 = resp1.groups.iter().find(|g| g.label == "AI").unwrap();
    assert_eq!(ai1.items[0].item.guid, "ner-002");
    assert_eq!(ai1.items[1].item.guid, "ner-001");

    // Second call (100% cache hit) must preserve newest-first order and model name.
    let resp2 = service.group_digest(make_req()).await.unwrap();
    assert_eq!(resp2.model, "fastino/gliner2.5-multi-v1");
    assert_eq!(resp2.analysis_cache_hits, 3);
    let ai2 = resp2.groups.iter().find(|g| g.label == "AI").unwrap();
    assert_eq!(ai2.items[0].item.guid, "ner-002");
    assert_eq!(ai2.items[1].item.guid, "ner-001");
}

#[tokio::test]
async fn duplex_mcp_group_digest_only_categories_and_exclude_uncategorized() {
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
                {"categories": [{"label": "Politics", "confidence": 0.9}], "entities": []},
                {"categories": [{"label": "Tech", "confidence": 0.85}], "entities": []},
                {"categories": [], "entities": []}
            ]
        })))
        .expect(1)
        .mount(&ner_server)
        .await;

    let clock = Arc::new(AtomicI64::new(1_796_900_000));
    let (service, _tel) = build_test_service("http://127.0.0.1:1".to_string(), Arc::clone(&clock));
    let enricher = HttpGlinerEnricher::new(ner_server.uri(), None, 5).unwrap();
    let service = service.with_enricher(Arc::new(enricher));

    let feed_url = format!("{}/feed.xml", feed_server.uri());
    seed_feed(&service, &feed_url).await;

    let server = SyndicrateServer::new(service);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.unwrap();

    // Call 1 (cold): only_categories=["politics"] (case-insensitive) returns only Politics.
    let args1 = json!({
        "categories": ["Politics", "Tech"],
        "only_categories": ["politics"],
        "since": "2026-12-01"
    })
    .as_object()
    .cloned()
    .unwrap();
    let res1 = client
        .call_tool(CallToolRequestParams::new("group_digest").with_arguments(args1))
        .await
        .unwrap();
    assert_ne!(res1.is_error, Some(true));
    let parsed1: serde_json::Value = serde_json::from_str(
        res1.content
            .first()
            .unwrap()
            .as_text()
            .unwrap()
            .text
            .as_str(),
    )
    .unwrap();
    assert_eq!(parsed1["items_analyzed"], 3);
    let groups1 = parsed1["groups"].as_array().unwrap();
    assert_eq!(groups1.len(), 1);
    assert_eq!(groups1[0]["label"], "Politics");

    // Call 2 (warm cache): slice only_categories=["Tech"] without re-calling sidecar.
    let args2 = json!({
        "categories": ["Politics", "Tech"],
        "only_categories": ["Tech"],
        "since": "2026-12-01"
    })
    .as_object()
    .cloned()
    .unwrap();
    let res2 = client
        .call_tool(CallToolRequestParams::new("group_digest").with_arguments(args2))
        .await
        .unwrap();
    let parsed2: serde_json::Value = serde_json::from_str(
        res2.content
            .first()
            .unwrap()
            .as_text()
            .unwrap()
            .text
            .as_str(),
    )
    .unwrap();
    assert_eq!(parsed2["items_analyzed"], 0);
    assert_eq!(parsed2["analysis_cache_hits"], 3);
    let groups2 = parsed2["groups"].as_array().unwrap();
    assert_eq!(groups2.len(), 1);
    assert_eq!(groups2[0]["label"], "Tech");

    // Call 3 (warm cache): include_uncategorized=false drops Uncategorized, keeps Politics & Tech.
    let args3 = json!({
        "categories": ["Politics", "Tech"],
        "include_uncategorized": false,
        "since": "2026-12-01"
    })
    .as_object()
    .cloned()
    .unwrap();
    let res3 = client
        .call_tool(CallToolRequestParams::new("group_digest").with_arguments(args3))
        .await
        .unwrap();
    let parsed3: serde_json::Value = serde_json::from_str(
        res3.content
            .first()
            .unwrap()
            .as_text()
            .unwrap()
            .text
            .as_str(),
    )
    .unwrap();
    assert_eq!(parsed3["items_analyzed"], 0);
    let labels3: Vec<&str> = parsed3["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels3.len(), 2);
    assert!(!labels3.contains(&"Uncategorized"));

    let _ = client.cancel().await;
    let _ = server_handle.await;
}
