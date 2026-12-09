# syndicrate Documentation

Index of architecture, repository layout, and upstream API references for `syndicrate` — a privacy-preserving Rust MCP server for RSS, Atom, JSON Feed, and podcast reading.

## Repository Layout

| Path | Purpose |
|---|---|
| `src/main.rs` | CLI entry point (`--http` Streamable HTTP or `--stdio`), config loading, background cache sweeper, optional OTLP exporter |
| `src/http.rs` | Axum Streamable HTTP server (`/mcp`, `/health`) with graceful `SIGTERM`/`SIGINT` shutdown |
| `src/server.rs` | MCP `ServerHandler`, tool router (11 tools), MCP resources (`rss://feeds`, `rss://stats`, `rss://feeds/{id}/items`), and `serverInfo` |
| `src/service.rs` | Core orchestration: subscription lifecycle, freshness TTL caching, PodcastIndex-first refresh with direct-RSS fallback, digests, and search |
| `src/store.rs` | SQLite persistence (WAL mode), FTS5 full-text index + triggers, search cache, retention eviction, and idempotent schema migrations |
| `src/parser.rs` | RSS / Atom / JSON Feed normalization (`feed-rs`), `MM:SS` `<itunes:duration>` parsing, safe HTML stripping, and single-pass HTML entity decoding |
| `src/security.rs` | SSRF URL/IP guard (blocks loopback, RFC1918, link-local, non-HTTP schemes) and deterministic URL redaction hashes for logs |
| `src/telemetry.rs` | Zero-PII in-memory operational counters/latencies and strictly opt-in OTLP HTTP/JSON metrics export |
| `src/config.rs` | Environment variable & `.env` configuration loader |
| `src/error.rs` | Domain error types and MCP `ErrorData` conversions |
| `src/clients/podcastindex.rs` | PodcastIndex.org API client (SHA-1 auth, `/search/byterm`, `/podcasts/byfeedurl`, `/episodes/byfeedid`) |
| `src/clients/apple.rs` | Apple iTunes Search API fallback client for podcast discovery |
| `src/clients/feed.rs` | Direct HTTP feed fetcher (`reqwest`, rustls, response size cap, conditional `ETag`/`Last-Modified`, SSRF checks on redirects) |
| `tests/integration_tests.rs` | Core end-to-end mocked tests (`wiremock` + in-memory SQLite, zero live network calls) |
| `tests/podcastindex_tests.rs` | Mocked PodcastIndex feed/episode lookup, Podcasting 2.0 metadata, and fallback tests |

## Data Flow Overview

1. **Podcast Discovery (`search_podcasts`):** Checks local SQLite `search_cache` → queries PodcastIndex `/search/byterm` (`similar=true`, `fulltext=true`) when credentials are set → automatically falls back to Apple iTunes Search API if credentials are absent or PodcastIndex fails.
2. **Feed Subscriptions & Refresh (`create_feed`, `read_feed`, `get_digest`):**
   - Validates URLs against SSRF rules before any outbound request.
   - Serves cached SQLite items immediately when within `freshness_ttl_secs`.
   - On refresh, indexed podcasts use PodcastIndex `/podcasts/byfeedurl` → `/episodes/byfeedid` (capturing Podcasting 2.0 transcripts, chapters, persons, season/episode numbers) and cache `podcastindex_id`.
   - Unindexed feeds (blogs, news, Atom, JSON Feed) or PodcastIndex errors fall back automatically to direct HTTP fetch with conditional `ETag` / `If-Modified-Since` (`304 Not Modified`) and stale-cache fallback on transient outages.
3. **Privacy Model:** Logs never emit feed URLs, titles, search queries, or API secrets (URLs are logged only as `url#<sha256-prefix>`). Telemetry is strictly aggregate and local unless `SYNDICRATE_OTLP_ENDPOINT` is explicitly configured.

## Upstream API Specifications

- **[PodcastIndex.org API v1.0 OpenAPI Spec](api/podcastindex-openapi.yaml)** — vendored from [Podcastindex-org/docs-api](https://github.com/Podcastindex-org/docs-api) (`docs/pi_api.yaml`). Used as the authoritative schema reference for `/search/byterm`, `/podcasts/byfeedurl`, and `/episodes/byfeedid` (including Podcasting 2.0 `transcripts`, `chaptersUrl`, and `persons` fields).
