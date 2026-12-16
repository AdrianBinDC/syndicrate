# AGENTS.md — Setting Up and Working With `syndicrate`

This guide explains how to install, configure, run, connect, and verify `syndicrate` — whether you are setting it up yourself or asking an AI coding agent to configure it for you.

`syndicrate` is a privacy-preserving Rust MCP server for RSS, Atom, JSON Feed, and podcast reading with PodcastIndex primary search, automatic Apple iTunes fallback, and local SQLite + FTS5 caching.

## Prerequisites

Choose one runtime path:

- **Docker (Recommended):** Docker Engine + Docker Compose. No Rust toolchain required.
- **Native Binary:** Rust `>= 1.89` and Cargo. SQLite is bundled via `rusqlite`, so no system `libsqlite3` package is required.
- **Optional PodcastIndex API Keys:** Free keys from [api.podcastindex.org](https://api.podcastindex.org/) unlock PodcastIndex search and Podcasting 2.0 metadata (transcripts, chapters, persons, season/episode numbers). If omitted, `syndicrate` works out of the box using the Apple iTunes Search API for podcast discovery and direct HTTP fetching for feeds.

## Step 1 — Configure Environment

Copy the template environment file at the repository root:

```bash
cp .env.example .env
```

If you have PodcastIndex credentials, add them to `.env`:

```env
PODCASTINDEX_API_KEY=your-key
PODCASTINDEX_API_SECRET=your-secret
```

### Configuration Reference

All settings are loaded from environment variables (and `.env` via `dotenvy`; existing process environment variables take precedence over `.env`).

| Variable | Default | Purpose |
|---|---|---|
| `PODCASTINDEX_API_KEY` | *(unset)* | Optional PodcastIndex.org API key (falls back to Apple if unset) |
| `PODCASTINDEX_API_KEY_FILE` | *(unset)* | Optional path to a file containing the PodcastIndex API key (takes precedence over `PODCASTINDEX_API_KEY`) |
| `PODCASTINDEX_API_SECRET` | *(unset)* | Optional PodcastIndex.org API secret |
| `PODCASTINDEX_API_SECRET_FILE` | *(unset)* | Optional path to a file containing the PodcastIndex API secret (takes precedence over `PODCASTINDEX_API_SECRET`) |
| `SYNDICRATE_DB_PATH` | `./syndicrate.db` (`/data/syndicrate.db` in Docker) | Path to the SQLite database file |
| `SYNDICRATE_TRANSPORT` | `stdio` | Default transport (`stdio` or `http`); overridden by `--stdio` / `--http` CLI flags |
| `SYNDICRATE_BIND` | `127.0.0.1:8088` (`0.0.0.0:8088` in Docker) | Bind address for Streamable HTTP mode (also `--bind`) |
| `SYNDICRATE_HOST_PORT` | `8088` | Host loopback port published by `docker-compose.yml` (`127.0.0.1:<port>`) |
| `SYNDICRATE_HTTP_TOKEN` | *(unset)* | Optional bearer token protecting `/mcp` in Streamable HTTP mode (`/health` remains unauthenticated) |
| `SYNDICRATE_HTTP_TOKEN_FILE` | *(unset)* | Optional path to a file containing the HTTP bearer token (takes precedence over `SYNDICRATE_HTTP_TOKEN`) |
| `SYNDICRATE_FRESHNESS_TTL_SECS` | `1800` | Seconds a cached feed is treated as fresh before issuing a conditional GET |
| `SYNDICRATE_RETENTION_DAYS` | `30` | Days cached items and search responses are retained before eviction (min `1`) |
| `SYNDICRATE_SWEEP_INTERVAL_SECS` | `3600` | Background cache eviction sweep interval in seconds (min `60`) |
| `SYNDICRATE_HTTP_TIMEOUT_SECS` | `20` | Outbound HTTP request timeout in seconds (min `1`) |
| `SYNDICRATE_MAX_RESPONSE_BYTES` | `10485760` | Maximum allowed feed response size in bytes (10 MiB; min `1024`) |
| `SYNDICRATE_USER_AGENT` | `syndicrate/<version> (+https://github.com/AdrianBinDC/syndicrate)` | Outbound HTTP `User-Agent` header |
| `RUST_LOG` | `syndicrate=info,warn` | Tracing log filter (written exclusively to `stderr`, never `stdout`) |
| `SYNDICRATE_LOG_FORMAT` | `compact` (`json` in `docker-compose.yml`) | Log output format: `compact` or `json` |
| `SYNDICRATE_OTLP_ENDPOINT` | *(unset)* | Opt-in OTLP/HTTP JSON metrics endpoint (off by default; zero phoning home) |
| `SYNDICRATE_OTLP_EXPORT_INTERVAL_SECS` | `60` | OTLP export interval in seconds when `SYNDICRATE_OTLP_ENDPOINT` is set (min `10`) |
| `SYNDICRATE_ALLOW_PRIVATE_NETWORKS` | *(unset / SSRF guard ON)* | Set to `true` only in local dev/testing to allow loopback/private network feed URLs |
| `SYNDICRATE_NER_URL` | *(unset)* | Optional base URL of the GLiNER2.5 NER sidecar (e.g. `http://ner:8090` in Docker Compose); enables the `group_digest` tool |
| `SYNDICRATE_NER_TOKEN` | *(unset)* | Optional bearer token sent to the NER sidecar (must match the sidecar's own `SYNDICRATE_NER_TOKEN`) |
| `SYNDICRATE_NER_TOKEN_FILE` | *(unset)* | Optional path to a file containing the sidecar bearer token (takes precedence over `SYNDICRATE_NER_TOKEN`) |
| `SYNDICRATE_NER_TIMEOUT_SECS` | `30` | Outbound request timeout for NER sidecar calls in seconds (min `1`) |
| `SYNDICRATE_NER_MODEL_VARIANT` | `multi` | *(sidecar)* GLiNER2.5 model variant: `multi`, `base`, or `small` |
| `SYNDICRATE_NER_BATCH_SIZE` | `16` (`32` GPU) | *(sidecar)* Micro-batch size for GLiNER2.5 inference |
| `SYNDICRATE_NER_MAX_WORDS` | `256` | *(sidecar)* Maximum words per text sent to the model |
| `SYNDICRATE_NER_MAX_QUEUED` | `8` | *(sidecar)* Maximum queued requests before `429 Too Many Requests` |
| `SYNDICRATE_CUDA_COMPUTE_CAP` | `121` | *(sidecar build)* CUDA compute capability passed to `sidecar/Dockerfile.cuda` (default `121` = DGX Spark GB10) |
| `SYNDICRATE_SKILLS_DIR` | *(unset / built-in embedded)* | Optional directory path to load MCP skills (`io.modelcontextprotocol/skills`) from disk instead of the compile-time embedded defaults (`/usr/share/syndicrate/skills` in Docker) |

## Step 2 — Build and Run

Pick the transport mode that best fits your MCP client.

### Option A — Streamable HTTP via Docker Compose (Recommended)

Best for always-on local service shared across multiple MCP clients (Cursor, Claude, Hermes, etc.):

```bash
docker compose up -d --build
```

- Exposes `http://127.0.0.1:8088/mcp` (MCP Streamable HTTP) and `http://127.0.0.1:8088/health`.
- Binds strictly to `127.0.0.1` on the host. Change the host port with `SYNDICRATE_HOST_PORT` if `8088` is in use.
- Persists SQLite data in the `syndicrate-data` Docker volume (`/data/syndicrate.db`).
- Stop cleanly with `docker compose down` (handles `SIGTERM` gracefully).

### Option B — `stdio` via Docker

Best when your MCP client manages the server lifecycle on demand:

```bash
docker build -t syndicrate:latest .
docker run -i --rm --env-file .env -v syndicrate-data:/data syndicrate:latest
```

### Option C — Native Binary via Cargo

Build the release binary:

```bash
cargo build --release
```

Run in `stdio` mode (default):

```bash
./target/release/syndicrate --stdio
```

Or run in Streamable HTTP mode:

```bash
./target/release/syndicrate --http --bind 127.0.0.1:8088
```

### Option D — NER Sidecar via Docker Compose Profiles (Optional)

The `group_digest` tool can classify and cluster digest items with a GLiNER2.5 NER sidecar (`syndicrate-ner`, a separate crate in `sidecar/`). The sidecar is opt-in via Docker Compose profiles, joins the internal `syndicrate-net` network under the alias `ner`, and publishes no host ports:

```bash
# Persist SYNDICRATE_NER_URL in .env so future restarts keep NER enabled:
echo 'SYNDICRATE_NER_URL=http://ner:8090' >> .env

# CPU-only sidecar (enable alongside the main service)
docker compose --profile ner-cpu up -d --build

# CUDA sidecar (requires the NVIDIA Container Toolkit; DGX Spark GB10 = compute capability 121)
docker compose --profile ner-gpu up -d --build
```

- The first start downloads the GLiNER2.5 model into the persistent `syndicrate-ner-models` volume (cached across restarts; `start_period` allows time for the download).
- Set `SYNDICRATE_NER_TOKEN` in `.env` to require a bearer token on sidecar calls — `docker-compose.yml` passes the same value to both services.
- `SYNDICRATE_NER_MODEL_VARIANT` (`multi` | `base` | `small`) selects the sidecar model; `SYNDICRATE_CUDA_COMPUTE_CAP` overrides the CUDA build target.
- Without `SYNDICRATE_NER_URL`, `group_digest` returns a clear "not configured" error and every other tool is unaffected.

```mermaid
flowchart LR
    Client["MCP Client"] -->|"JSON-RPC /mcp"| Main["syndicrate :8088"]
    Main -->|"SQLite + FTS5"| DB[("syndicrate-data volume")]
    Main -->|"POST /v1/analyze<br/>http://ner:8090 (internal network)"| NER["syndicrate-ner sidecar<br/>(profiles: ner-cpu / ner-gpu)"]
    NER -->|"model cache"| Vol[("syndicrate-ner-models volume")]
```

## Step 3 — Connect Your MCP Client

Add one of the following entries to your MCP client configuration (for example `.cursor/mcp.json`, Claude Desktop config, or your agent's MCP server registry).

### Streamable HTTP Client Config (Option A or Native `--http`)

```json
{
  "mcpServers": {
    "syndicrate": {
      "url": "http://127.0.0.1:8088/mcp"
    }
  }
}
```

### Docker `stdio` Client Config (Option B)

Use an absolute path for `--env-file` so GUI MCP hosts can find `.env` regardless of working directory:

```json
{
  "mcpServers": {
    "syndicrate": {
      "command": "docker",
      "args": [
        "run",
        "-i",
        "--rm",
        "--env-file",
        "/ABSOLUTE/PATH/TO/syndicrate/.env",
        "-v",
        "syndicrate-data:/data",
        "syndicrate:latest"
      ]
    }
  }
}
```

### Native Binary `stdio` Client Config (Option C)

```json
{
  "mcpServers": {
    "syndicrate": {
      "command": "/ABSOLUTE/PATH/TO/syndicrate/target/release/syndicrate",
      "args": ["--stdio"],
      "env": {
        "SYNDICRATE_DB_PATH": "/ABSOLUTE/PATH/TO/syndicrate/syndicrate.db",
        "PODCASTINDEX_API_KEY": "",
        "PODCASTINDEX_API_SECRET": ""
      }
    }
  }
}
```

## Step 4 — Verify the Setup

1. **HTTP health check (Streamable HTTP mode only):**

   ```bash
   curl -fsS http://127.0.0.1:8088/health
   ```

   Expected output: `{"ok":true,"service":"syndicrate"}`.

2. **MCP smoke test (from your connected client):**
   - Call `get_stats` — confirms the MCP connection is live and reports store counts and zero-PII telemetry.
   - Call `search_podcasts` with `{"query": "Hard Fork", "max_results": 3}` — verifies podcast discovery (`provider` will be `"podcastindex"`, `"podcastindex+apple"`, or `"apple"`).
   - Call `preview_feed` with `{"url": "https://blog.rust-lang.org/feed.xml", "limit": 3}` — verifies live feed fetch and parsing without writing to SQLite.
   - Call `create_feed` with `{"url": "https://blog.rust-lang.org/feed.xml", "tags": ["rust"]}` followed by `get_digest` — verifies persistence, caching, and digests.

## Development & Quality Checks (For Coding Agents)

**Hard rule:** All new and modified code **must** follow the coding guidelines in [coding-guidelines.md](coding-guidelines.md) — think before coding, keep it simple, make surgical changes, and drive execution with verifiable success criteria. Read `coding-guidelines.md` before writing or modifying any code.

If you are modifying code in this repository, run the same checks enforced by CI (`.github/workflows/ci.yml`):

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo fmt --manifest-path sidecar/Cargo.toml --all -- --check
cargo clippy --manifest-path sidecar/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path sidecar/Cargo.toml --all-targets
```

The `sidecar/` crate (`syndicrate-ner`) is a separate Cargo package with its own lockfile; always run its checks with `--manifest-path sidecar/Cargo.toml`.

### Invariants to Preserve

- **Zero live network calls in tests:** All tests must use `wiremock` and in-memory SQLite.
- **Keep `stdout` clean:** Never print logs or debug output to `stdout`; all tracing goes to `stderr` so `stdio` MCP framing is never corrupted.
- **Privacy guarantees:** Never log feed URLs, feed titles, search queries, or API credentials. Use `security::redact_url` (`url#<sha256-prefix>`) whenever referencing a URL in logs. Keep telemetry strictly aggregate and local unless `SYNDICRATE_OTLP_ENDPOINT` is configured.
- **SSRF protection:** Keep `enforce_ssrf_guard` enabled by default and validate URLs (and redirects) through `src/security.rs`.
- **Diagrams in docs:** Always write diagrams using Mermaid fenced code blocks (`mermaid`) rather than ASCII art or static images.

See [docs/README.md](docs/README.md) for the full architecture diagrams, repository map, data flow, and vendored PodcastIndex OpenAPI spec.

## Troubleshooting

- **Port `8088` is already in use:** Set `SYNDICRATE_HOST_PORT=8089` in `.env` (for Docker Compose) or pass `--bind 127.0.0.1:8089` (native `--http`), and update the client URL accordingly.
- **GUI MCP client cannot find `.env`:** Pass an absolute path to `--env-file` in Docker `args`, or supply variables directly in the MCP client's `env` object.
- **Podcast search uses Apple instead of PodcastIndex:** Confirm both `PODCASTINDEX_API_KEY` and `PODCASTINDEX_API_SECRET` are non-empty in the container/process environment, then restart the server.
- **Feed URL rejected as unsafe:** The SSRF guard intentionally blocks `localhost`, private/RFC1918 IPs, link-local addresses, `.local`/`.internal` hostnames, and non-`http(s)` schemes. Only set `SYNDICRATE_ALLOW_PRIVATE_NETWORKS=true` for local development or mock servers.
- **Stale items after purging cache:** Use `purge_cache` with `{"all": true}` to clear cached items, search results, and per-feed `ETag`/`Last-Modified` validators so the next read repopulates items cleanly without deleting subscriptions.
- **`group_digest` reports the NER sidecar is not configured:** Set `SYNDICRATE_NER_URL=http://ner:8090` in `.env` and start the sidecar with `docker compose --profile ner-cpu up -d --build` (or `--profile ner-gpu` on CUDA hosts). Verify with `docker compose --profile ner-cpu ps` — the sidecar health-checks `GET http://127.0.0.1:8090/health` and the first start may take several minutes to download the model.
