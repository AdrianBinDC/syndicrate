use std::sync::Arc;

use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use syndicrate::clients::apple::ApplePodcastsClient;
use syndicrate::clients::podcastindex::PodcastIndexClient;
use syndicrate::clients::{FallbackPodcastDirectory, PodcastDirectory};
use syndicrate::telemetry::Telemetry;

fn build_directory(
    pi_url: String,
    apple_url: String,
) -> (FallbackPodcastDirectory, Arc<Telemetry>) {
    let telemetry = Arc::new(Telemetry::new(false));
    let primary: Arc<dyn PodcastDirectory> = Arc::new(
        PodcastIndexClient::new(
            pi_url,
            "test-pi-key".to_string(),
            "test-pi-secret".to_string(),
            "syndicrate-test/0.1".to_string(),
            5,
        )
        .unwrap(),
    );
    let fallback: Arc<dyn PodcastDirectory> = Arc::new(
        ApplePodcastsClient::new(apple_url, "syndicrate-test/0.1".to_string(), 5).unwrap(),
    );
    let directory = FallbackPodcastDirectory::new(Some(primary), fallback, Arc::clone(&telemetry));
    (directory, telemetry)
}

#[tokio::test]
async fn sparse_primary_supplemented_by_apple_deduplicates_and_records_telemetry() {
    let pi_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .and(query_param("q", "rust"))
        .and(query_param("max", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feeds": [
                {
                    "id": 4242,
                    "title": "Rustacean Station",
                    "url": "https://rustacean-station.org/podcast.rss",
                    "author": "Rust Community"
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("media", "podcast"))
        .and(query_param("entity", "podcast"))
        .and(query_param("term", "rust"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resultCount": 3,
            "results": [
                {
                    "collectionId": 1476444625,
                    "collectionName": "Rustacean Station (Apple Duplicate)",
                    "artistName": "Rust Community",
                    "feedUrl": "  HTTPS://RUSTACEAN-STATION.ORG/podcast.rss/  "
                },
                {
                    "collectionId": 999888,
                    "collectionName": "Oxide and Friends",
                    "artistName": "Oxide Computer",
                    "feedUrl": "https://feeds.transistor.fm/oxide-and-friends"
                },
                {
                    "collectionId": 777666,
                    "collectionName": "New Rustacean",
                    "artistName": "Chris Krycho",
                    "feedUrl": "https://newrustacean.com/feed.xml"
                }
            ]
        })))
        .expect(1)
        .mount(&apple_server)
        .await;

    let (directory, telemetry) = build_directory(pi_server.uri(), apple_server.uri());
    let resp = directory.search("rust", 5).await.unwrap();

    assert_eq!(resp.provider, "podcastindex+apple");
    assert!(resp.fallback_used);
    assert_eq!(resp.results.len(), 3);
    assert_eq!(resp.results[0].title, "Rustacean Station");
    assert_eq!(resp.results[0].podcastindex_id, Some(4242));
    assert_eq!(resp.results[1].title, "Oxide and Friends");
    assert_eq!(resp.results[1].itunes_id, Some(999888));
    assert_eq!(resp.results[2].title, "New Rustacean");
    assert_eq!(resp.results[2].itunes_id, Some(777666));

    let snap = telemetry.snapshot(None);
    assert_eq!(snap.providers.get("podcastindex"), Some(&1));
    assert_eq!(snap.providers.get("apple"), Some(&1));
    assert_eq!(snap.network.provider_fallbacks, 1);
}

#[tokio::test]
async fn empty_primary_filled_by_apple_sets_apple_provider() {
    let pi_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .and(query_param("q", "obscure-topic"))
        .and(query_param("max", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feeds": []
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("media", "podcast"))
        .and(query_param("entity", "podcast"))
        .and(query_param("term", "obscure-topic"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resultCount": 2,
            "results": [
                {
                    "collectionId": 1001,
                    "collectionName": "Apple Podcast One",
                    "feedUrl": "https://example.com/one.rss"
                },
                {
                    "collectionId": 1002,
                    "collectionName": "Apple Podcast Two",
                    "feedUrl": "https://example.com/two.rss"
                }
            ]
        })))
        .expect(1)
        .mount(&apple_server)
        .await;

    let (directory, telemetry) = build_directory(pi_server.uri(), apple_server.uri());
    let resp = directory.search("obscure-topic", 5).await.unwrap();

    assert_eq!(resp.provider, "apple");
    assert!(resp.fallback_used);
    assert_eq!(resp.results.len(), 2);
    assert_eq!(resp.results[0].title, "Apple Podcast One");
    assert_eq!(resp.results[1].title, "Apple Podcast Two");

    let snap = telemetry.snapshot(None);
    assert_eq!(snap.providers.get("podcastindex"), Some(&1));
    assert_eq!(snap.providers.get("apple"), Some(&1));
    assert_eq!(snap.network.provider_fallbacks, 1);
}

#[tokio::test]
async fn full_primary_does_not_call_apple() {
    let pi_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .and(query_param("q", "systems"))
        .and(query_param("max", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feeds": [
                {
                    "id": 1,
                    "title": "Systems Cast",
                    "url": "https://example.com/systems.rss"
                },
                {
                    "id": 2,
                    "title": "Kernel Cast",
                    "url": "https://example.com/kernel.rss"
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resultCount": 1,
            "results": [
                {
                    "collectionId": 555,
                    "collectionName": "Should Not Be Called",
                    "feedUrl": "https://example.com/unused.rss"
                }
            ]
        })))
        .expect(0)
        .mount(&apple_server)
        .await;

    let (directory, telemetry) = build_directory(pi_server.uri(), apple_server.uri());
    let resp = directory.search("systems", 2).await.unwrap();

    assert_eq!(resp.provider, "podcastindex");
    assert!(!resp.fallback_used);
    assert_eq!(resp.results.len(), 2);

    let snap = telemetry.snapshot(None);
    assert_eq!(snap.providers.get("podcastindex"), Some(&1));
    assert_eq!(snap.providers.get("apple"), None);
    assert_eq!(snap.network.provider_fallbacks, 0);
}

#[tokio::test]
async fn apple_failure_during_sparse_supplement_is_non_fatal() {
    let pi_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .and(query_param("q", "rust"))
        .and(query_param("max", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feeds": [
                {
                    "id": 4242,
                    "title": "Rustacean Station",
                    "url": "https://rustacean-station.org/podcast.rss"
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&apple_server)
        .await;

    let (directory, telemetry) = build_directory(pi_server.uri(), apple_server.uri());
    let resp = directory.search("rust", 5).await.unwrap();

    assert_eq!(resp.provider, "podcastindex");
    assert!(!resp.fallback_used);
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].title, "Rustacean Station");

    let snap = telemetry.snapshot(None);
    assert_eq!(snap.providers.get("podcastindex"), Some(&1));
    assert_eq!(snap.providers.get("apple"), None);
    assert_eq!(snap.network.provider_fallbacks, 0);
}

#[tokio::test]
async fn sparse_primary_supplement_caps_results_at_max_results_and_ignores_duplicate_only_apple() {
    let pi_server = MockServer::start().await;
    let apple_server = MockServer::start().await;

    // Case A: max_results = 3, primary returns 1, Apple returns 1 duplicate + 3 unique -> capped at 3
    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .and(query_param("q", "cap-test"))
        .and(query_param("max", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feeds": [
                {
                    "id": 10,
                    "title": "Primary Feed",
                    "url": "https://example.com/primary.rss"
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("term", "cap-test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resultCount": 4,
            "results": [
                {
                    "collectionId": 1,
                    "collectionName": "Primary Dup",
                    "feedUrl": "https://example.com/primary.rss"
                },
                {
                    "collectionId": 2,
                    "collectionName": "Apple One",
                    "feedUrl": "https://example.com/apple-1.rss"
                },
                {
                    "collectionId": 3,
                    "collectionName": "Apple Two",
                    "feedUrl": "https://example.com/apple-2.rss"
                },
                {
                    "collectionId": 4,
                    "collectionName": "Apple Three Overflow",
                    "feedUrl": "https://example.com/apple-3.rss"
                }
            ]
        })))
        .expect(1)
        .mount(&apple_server)
        .await;

    let (directory, _telemetry) = build_directory(pi_server.uri(), apple_server.uri());
    let capped = directory.search("cap-test", 3).await.unwrap();
    assert_eq!(capped.provider, "podcastindex+apple");
    assert!(capped.fallback_used);
    assert_eq!(capped.results.len(), 3);
    assert_eq!(capped.results[0].title, "Primary Feed");
    assert_eq!(capped.results[1].title, "Apple One");
    assert_eq!(capped.results[2].title, "Apple Two");

    // Case B: Apple returns only a duplicate of primary -> stays provider="podcastindex", fallback_used=false
    Mock::given(method("GET"))
        .and(path("/search/byterm"))
        .and(query_param("q", "dup-only"))
        .and(query_param("max", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "true",
            "feeds": [
                {
                    "id": 20,
                    "title": "Only Feed",
                    "url": "https://example.com/only.rss"
                }
            ]
        })))
        .expect(1)
        .mount(&pi_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("term", "dup-only"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resultCount": 1,
            "results": [
                {
                    "collectionId": 20,
                    "collectionName": "Only Feed Dup",
                    "feedUrl": "HTTPS://EXAMPLE.COM/ONLY.RSS/"
                }
            ]
        })))
        .expect(1)
        .mount(&apple_server)
        .await;

    let (directory_b, telemetry_b) = build_directory(pi_server.uri(), apple_server.uri());
    let dup_only = directory_b.search("dup-only", 5).await.unwrap();
    assert_eq!(dup_only.provider, "podcastindex");
    assert!(!dup_only.fallback_used);
    assert_eq!(dup_only.results.len(), 1);
    let snap_b = telemetry_b.snapshot(None);
    assert_eq!(snap_b.providers.get("podcastindex"), Some(&1));
    assert_eq!(snap_b.providers.get("apple"), None);
    assert_eq!(snap_b.network.provider_fallbacks, 0);
}
