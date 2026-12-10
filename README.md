# 📻 syndicrate

**A fast, privacy-preserving Rust MCP server that gives your AI agent superpowers over RSS, Atom, JSON Feeds, and podcasts** — powered by PodcastIndex, automatic Apple fallback, and local SQLite FTS5 caching.

## ✨ Why syndicrate

- 📡 **Universal feed reader** — Reads RSS, Atom, JSON Feed, and podcast feeds into clean, normalized JSON with safe HTML stripping and entity decoding.
- 🎙️ **Podcast discovery & Podcasting 2.0** — Searches [PodcastIndex.org](https://podcastindex.org/) first and automatically falls back to (or supplements sparse results from) the Apple iTunes Search API. Surfaces Podcasting 2.0 transcripts, chapters, hosts/guests (`persons`), season/episode numbers, and accurate durations.
- ⚡ **Cache-first speed with SQLite + FTS5** — Serves fresh reads straight from local SQLite (WAL mode) within your TTL, saves bandwidth with conditional `ETag`/`Last-Modified` (`304 Not Modified`), refreshes stale digest feeds concurrently, falls back to stale cache during upstream outages, and runs instant full-text search across every cached article and episode.
- 🤖 **Built for AI agents & lean context windows** — Keeps payloads compact by default (`content_text` is opt-in, `include_summary=false` gives headline-only scans), includes RFC3339 `published_at_iso` timestamps, understands flexible `since`/`until` bounds (`24h`, `7d`, `YYYY-MM-DD`, RFC3339 with offsets, Unix seconds), and lets agents inspect feeds with zero-write `preview_feed` before subscribing.
- 🔒 **Privacy-first & SSRF-hardened by default** — Blocks loopback, private RFC1918, CGNAT, link-local, `.local`/`.internal`, and non-HTTP schemes (including across redirects), caps response sizes, redacts URLs to `url#<sha256>` in logs, and never logs feed titles, search queries, or API secrets. Telemetry stays strictly local and aggregate unless you explicitly enable OTLP export.
- 🔌 **Run anywhere** — Ships as a single Rust binary or slim Docker image with both `stdio` and Streamable HTTP (`/mcp` + `/health`) transports and graceful shutdown.

## 🧭 How It Works

```mermaid
flowchart LR
    Agent["🤖 AI Agent<br/>(Cursor / Claude / Hermes)"]
    Server["📻 syndicrate<br/>MCP (stdio or HTTP)"]
    Cache[("⚡ SQLite + FTS5<br/>Cache & Search")]
    PI["🎙️ PodcastIndex<br/>(Primary + 2.0 Metadata)"]
    Apple["🍎 Apple iTunes<br/>(Auto Fallback)"]
    Feeds["📡 RSS / Atom / JSON<br/>(SSRF-Guarded + 304)"]

    Agent <-->|12 Tools & 3 Resources| Server
    Server <--> Cache
    Server -->|Discover & Episodes| PI
    PI -.->|Fallback / Supplement| Apple
    Server -->|Conditional GET| Feeds
```

For full UML and `read_feed` sequence diagrams, see [docs/README.md](docs/README.md).

## 💬 What You Can Ask Your Agent

- *"Find tech podcasts like Hard Fork or Rustacean Station, preview their latest episodes, and subscribe to the best ones under the `tech` tag."*
- *"Give me a compact digest of everything published across my `rust` and `engineering` feeds in the last 48 hours."*
- *"Search my cached articles and episodes for SQLite FTS5 or WebAssembly."*
- *"Show me feed telemetry — how are my cache hit ratio and 304 savings looking?"*

## 🧰 MCP Capabilities at a Glance

### Tools (12)

| Category | Tools | What They Do |
|---|---|---|
| 🔍 **Discover & Preview** | `search_podcasts`, `preview_feed` | Search podcasts (PodcastIndex + Apple fallback) and inspect any feed URL without subscribing or writing to SQLite |
| 🗂️ **Subscriptions** | `create_feed`, `list_feeds`, `get_feed`, `update_feed`, `delete_feed` | Subscribe, tag, filter, configure per-feed TTLs, and unsubscribe cleanly |
| 📰 **Read & Search** | `read_feed`, `get_digest`, `search_items` | Cache-first paginated reads, concurrent multi-feed digests, and SQLite FTS5 full-text search |
| 🧹 **Cache & Telemetry** | `purge_cache`, `get_stats` | Evict expired or all cached items/validators and inspect zero-PII aggregate metrics |

### Resources (3)

- `rss://feeds` — All subscribed feeds and tags
- `rss://stats` — Privacy-preserving aggregate telemetry snapshot
- `rss://feeds/{id}/items` — Recent cached items/episodes for a subscribed feed

## 🚀 Quickstart

```bash
cp .env.example .env
# Optional: add PODCASTINDEX_API_KEY and PODCASTINDEX_API_SECRET
# (Works out of the box with zero keys via Apple iTunes Search fallback)
```

### Streamable HTTP via Docker Compose (Recommended)

```bash
docker compose up -d --build
curl -fsS http://127.0.0.1:8088/health
```

Your MCP endpoint is ready at `http://127.0.0.1:8088/mcp` with persistent SQLite storage in the `syndicrate-data` Docker volume.

### stdio via Docker

```bash
docker build -t syndicrate:latest .
docker run -i --rm --env-file .env -v syndicrate-data:/data syndicrate:latest
```

👉 Need native Cargo build steps, MCP client JSON configs (Cursor, Claude, Hermes), environment variable details, or troubleshooting? See **[AGENTS.md](AGENTS.md)**.

## 🧪 Testing

All tests run against mocked HTTP servers (`wiremock`) and in-memory SQLite with zero live network calls:

```bash
cargo test --all-targets
```

## 📚 Dive Deeper

- 🛠️ **[Setup & Agent Guide (`AGENTS.md`)](AGENTS.md)** — Full setup walkthrough (Docker & Cargo), MCP client configuration snippets, environment variable reference, verification checklist, and troubleshooting.
- 🗺️ **[Architecture & Codebase Map (`docs/README.md`)](docs/README.md)** — Component UML, `read_feed` refresh sequence diagram, data flow, and repository layout.
- ⚙️ **[Environment Template (`.env.example`)](.env.example)** — All configurable environment variables with defaults.
- 📑 **[PodcastIndex OpenAPI Spec (`docs/api/podcastindex-openapi.yaml`)](docs/api/podcastindex-openapi.yaml)** — Vendored upstream API schema reference.

## 📄 License

MIT — see [LICENSE](LICENSE).
