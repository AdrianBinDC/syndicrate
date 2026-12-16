# syndicrate Documentation

Index of architecture, repository layout, and upstream API references for `syndicrate` — a privacy-preserving Rust MCP server for RSS, Atom, JSON Feed, and podcast reading.

## Repository Layout

| Path | Purpose |
|---|---|
| `src/main.rs` | CLI entry point (`--http` Streamable HTTP or `--stdio`), config loading, background cache sweeper, optional OTLP exporter |
| `src/http.rs` | Axum Streamable HTTP server (`/mcp`, `/health`) with graceful `SIGTERM`/`SIGINT` shutdown |
| `src/server.rs` | MCP `ServerHandler`, tool router (12 tools), MCP resources (`rss://feeds`, `rss://stats`, `rss://feeds/{id}/items`, `skill://...`), Skills extension (`io.modelcontextprotocol/skills`), and `serverInfo` |
| `src/skills.rs` | SEP-2640 skill registry (`rmcp::handler::server::skill_catalog::SkillCatalog` for `SYNDICRATE_SKILLS_DIR` + compile-time embedded default skills) |
| `src/service.rs` | Core orchestration: subscription lifecycle, freshness TTL caching, PodcastIndex-first refresh with direct-RSS fallback, digests, and search |
| `src/store.rs` | SQLite persistence (WAL mode), FTS5 full-text index + triggers, search cache, retention eviction, and idempotent schema migrations |
| `src/parser.rs` | RSS / Atom / JSON Feed normalization (`feed-rs`), `MM:SS` `<itunes:duration>` parsing, safe HTML stripping, and single-pass HTML entity decoding |
| `src/security.rs` | SSRF URL/IP guard (blocks loopback, RFC1918, link-local, non-HTTP schemes) and deterministic URL redaction hashes for logs |
| `src/telemetry.rs` | Zero-PII in-memory operational counters/latencies and strictly opt-in OTLP HTTP/JSON metrics export |
| `src/ner.rs` | NER sidecar client trait (`ItemEnricher`), HTTP GLiNER client (`HttpGlinerEnricher`), schema/content hashing, and deterministic category/entity grouping engine |
| `src/config.rs` | Environment variable & `.env` configuration loader |
| `src/error.rs` | Domain error types and MCP `ErrorData` conversions |
| `src/clients/podcastindex.rs` | PodcastIndex.org API client (SHA-1 auth, `/search/byterm`, `/podcasts/byfeedurl`, `/episodes/byfeedid`) |
| `src/clients/apple.rs` | Apple iTunes Search API fallback client for podcast discovery |
| `src/clients/feed.rs` | Direct HTTP feed fetcher (`reqwest`, rustls, response size cap, conditional `ETag`/`Last-Modified`, SSRF checks on redirects) |
| `tests/integration_tests.rs` | Core end-to-end mocked tests (`wiremock` + in-memory SQLite, zero live network calls) |
| `tests/ner_grouping_tests.rs` | Mocked `group_digest` end-to-end tests (mock `ItemEnricher` + in-memory SQLite, zero live network calls) |
| `tests/podcastindex_tests.rs` | Mocked PodcastIndex feed/episode lookup, Podcasting 2.0 metadata, and fallback tests |
| `tests/search_fallback_tests.rs` | Mocked PodcastIndex + Apple sparse-search supplement and deduplication tests |
| `tests/preview_feed_tests.rs` | Mocked read-only `preview_feed` tests (PodcastIndex, direct RSS/JSON fallback, SSRF, MCP wire schema) |
| `tests/skills_tests.rs` | End-to-end duplex MCP tests for SEP-2640 Skills extension (`skills/list`, `skills/get`, `resources/read`, `resources/directory/read`, and traversal guards) |
| `sidecar/` | `syndicrate-ner` crate: standalone GLiNER2.5 NER sidecar service (`gliner-rs` + Candle, axum HTTP API, CPU and CUDA Dockerfiles) |

## Architecture (UML)

### Component & Trait Structure

```mermaid
classDiagram
    class McpClient["MCP Client (Hermes / Claude / Cursor)"]
    class HttpTransport["Streamable HTTP (src/http.rs)"]
    class SyndicrateServer["SyndicrateServer (src/server.rs)"]
    class SyndicrateService["SyndicrateService (src/service.rs)"]
    class Store["Store (SQLite + FTS5)"]
    class Telemetry["Telemetry (Local + Optional OTLP)"]
    class PodcastDirectory {
        <<trait>>
        +search(query, max_results)
        +lookup_feed_by_url(url)
        +fetch_episodes_by_feed_id(feed_id, since, max)
    }
    class FallbackPodcastDirectory
    class PodcastIndexClient["PodcastIndexClient (Primary)"]
    class ApplePodcastsClient["ApplePodcastsClient (Fallback)"]
    class FeedFetcher {
        <<trait>>
        +fetch(url, etag, last_modified)
    }
    class ReqwestFeedFetcher["ReqwestFeedFetcher + SSRF Guard"]
    class FeedParser["Parser (feed-rs + HTML/Entity Cleaner)"]

    McpClient --> HttpTransport : JSON-RPC /mcp
    HttpTransport --> SyndicrateServer : rmcp Service
    SyndicrateServer --> SyndicrateService : 14 tools + 3 resources
    SyndicrateService --> Store : feeds, items, FTS5, search_cache
    SyndicrateService --> Telemetry : zero-PII counters & latencies
    SyndicrateService --> PodcastDirectory
    SyndicrateService --> FeedFetcher
    SyndicrateService --> FeedParser
    PodcastDirectory <|.. FallbackPodcastDirectory
    PodcastDirectory <|.. PodcastIndexClient
    PodcastDirectory <|.. ApplePodcastsClient
    FallbackPodcastDirectory o-- PodcastIndexClient : primary (optional)
    FallbackPodcastDirectory o-- ApplePodcastsClient : fallback
    FeedFetcher <|.. ReqwestFeedFetcher
```

### Feed Refresh Sequence (`read_feed`)

```mermaid
sequenceDiagram
    actor Client as MCP Client
    participant Svc as SyndicrateService
    participant DB as SQLite Store
    participant PI as PodcastIndex API
    participant Origin as Feed Host (RSS/Atom/JSON)

    Client->>Svc: read_feed(feed_id, limit, offset, force_refresh)
    Svc->>DB: get_feed(feed_id)
    alt Fresh within TTL and not force_refresh
        Svc->>DB: list_items(feed_id, limit, offset)
        DB-->>Client: Cached items (from_cache: true)
    else Stale or force_refresh
        opt PodcastIndex configured and feed not known non-podcast
            opt No cached podcastindex_id
                Svc->>PI: GET /podcasts/byfeedurl?url=...
                PI-->>Svc: podcastindex_id + metadata (or empty)
            end
            opt podcastindex_id found
                Svc->>PI: GET /episodes/byfeedid?id=...&fulltext=true
                PI-->>Svc: Episodes + Podcasting 2.0 metadata
                Svc->>DB: record_fetch_metadata + upsert_items
                DB-->>Client: Fresh items (PodcastIndex)
            end
        end
        alt Not in PodcastIndex or PodcastIndex error
            Svc->>Origin: Conditional GET (If-None-Match / If-Modified-Since)
            alt HTTP 304 Not Modified
                Origin-->>Svc: 304 Not Modified
                Svc->>DB: Touch last_fetched_at
                DB-->>Client: Cached items (not_modified: true)
            else HTTP 200 OK
                Origin-->>Svc: Feed XML / JSON body
                Svc->>DB: parse_feed + record_fetch_metadata + upsert_items
                DB-->>Client: Fresh items (direct)
            else Network error with existing cache
                Svc->>DB: list_items (stale fallback)
                DB-->>Client: Stale cached items (stale_fallback: true)
            end
        end
    end
```

### NER Sidecar (`group_digest`)

The optional GLiNER2.5 NER sidecar (`sidecar/`, deployed via the `ner-cpu` / `ner-gpu` Docker Compose profiles) keeps the core binary ML-free: `syndicrate` calls it over HTTP on the internal `syndicrate-net` network (alias `ner`, port 8090, no published host ports).

```mermaid
sequenceDiagram
    actor Client as MCP Client
    participant Svc as SyndicrateService
    participant DB as SQLite Store
    participant NER as syndicrate-ner Sidecar

    Client->>Svc: group_digest(tag, since, categories?, entity_types?, ...)
    alt SYNDICRATE_NER_URL not configured
        Svc-->>Client: Error "NER sidecar is not configured"
    else Sidecar configured
        Svc->>DB: digest items (stale feeds refreshed per refresh_stale)
        Svc->>Svc: schema hash + per-item content hashes
        Svc->>DB: get_item_analyses (cache lookup by schema + content hash)
        opt Cache misses
            Svc->>NER: POST /v1/analyze (batched texts, optional Bearer token)
            NER-->>Svc: per-item categories + entities
            Svc->>DB: upsert_item_analyses
        end
        Svc->>Svc: deterministic grouping (category buckets or entity clusters)
        Svc-->>Client: groups with label, grouping_basis, item_count, top_entities, items
    end
```

- **Category mode:** pass `categories` (zero-shot labels) — items are bucketed by best-matching category; items below `classification_threshold` (default `0.35`) fall into `"Uncategorized"`.
- **Entity mode:** omit `categories` — items are clustered by shared extracted entities (`organization`, `product`, `technology`, `person` by default; `threshold` default `0.45`).
- **Analysis caching:** results are cached in SQLite keyed by schema hash + content hash, so unchanged content is never re-analyzed.
- **Privacy:** only aggregate counts, durations, and `is_error` are logged; entity text and category labels never reach logs or telemetry.

## Data Flow Overview

1. **Podcast Discovery (`search_podcasts`):** Checks local SQLite `search_cache` → queries PodcastIndex `/search/byterm` (`similar=true`, `fulltext=true`) when credentials are set → automatically falls back to Apple iTunes Search API if credentials are absent or PodcastIndex fails.
2. **Feed Subscriptions & Refresh (`create_feed`, `read_feed`, `get_digest`):**
   - Validates URLs against SSRF rules before any outbound request.
   - Serves cached SQLite items immediately when within `freshness_ttl_secs`, returning compact JSON with both Unix epoch `published_at` and RFC3339 UTC `published_at_iso` timestamps (`since`/`until` accept RFC3339 with timezone offsets, `YYYY-MM-DD`, Unix seconds, or relative windows like `24h`/`7d`).
   - Reading tools (`get_digest`, `read_feed`, `search_items`, `preview_feed`) omit full `content_text` by default (`include_content=true` opts in) and support `include_summary=false` for compact headline/link/timestamp listings.
   - `get_digest` refreshes stale feeds concurrently (bounded semaphore) rather than serially.
   - On refresh, indexed podcasts use PodcastIndex `/podcasts/byfeedurl` → `/episodes/byfeedid` (capturing Podcasting 2.0 transcripts, chapters, persons, season/episode numbers) and cache `podcastindex_id`.
   - Unindexed feeds (blogs, news, Atom, JSON Feed) or PodcastIndex errors fall back automatically to direct HTTP fetch with conditional `ETag` / `If-Modified-Since` (`304 Not Modified`) and stale-cache fallback on transient outages.
3. **NER Grouping (`group_digest`):** Builds a digest window, then classifies/clusters items via the optional GLiNER2.5 sidecar (`SYNDICRATE_NER_URL`). Analyses are cached in SQLite by schema + content hash; grouping is deterministic (category buckets or entity clusters). Errors when the sidecar is not configured; all other tools are unaffected.
4. **Privacy Model:** Logs never emit feed URLs, titles, search queries, or API secrets (URLs are logged only as `url#<sha256-prefix>`, and tool-call `INFO` logs record strictly `tool`, `duration_ms`, `payload_bytes`, and `is_error`). Telemetry is strictly aggregate and local unless `SYNDICRATE_OTLP_ENDPOINT` is explicitly configured.

## Upstream API Specifications

- **[PodcastIndex.org API v1.0 OpenAPI Spec](api/podcastindex-openapi.yaml)** — vendored from [Podcastindex-org/docs-api](https://github.com/Podcastindex-org/docs-api) (`docs/pi_api.yaml`). Used as the authoritative schema reference for `/search/byterm`, `/podcasts/byfeedurl`, and `/episodes/byfeedid` (including Podcasting 2.0 `transcripts`, `chaptersUrl`, and `persons` fields).
