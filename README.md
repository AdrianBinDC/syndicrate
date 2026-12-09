# syndicrate

Privacy-preserving Rust MCP RSS & podcast reader with PodcastIndex primary search, Apple fallback, and SQLite FTS5 caching.

## Quickstart

```bash
cp .env.example .env
# Optional: set PODCASTINDEX_API_KEY and PODCASTINDEX_API_SECRET in .env
```

### Run via Docker

```bash
docker build -t syndicrate:latest .

# stdio MCP (default)
docker run -i --rm --env-file .env -v syndicrate-data:/data syndicrate:latest

# Streamable HTTP (/mcp + /health on 127.0.0.1:8088)
docker compose up -d --build
```

### Test

All tests use mocked HTTP servers (`wiremock`) and in-memory SQLite (zero live network calls):

```bash
cargo test
```

## Documentation

See [docs/README.md](docs/README.md) for the codebase map, data flow overview, and upstream API specifications (including the PodcastIndex OpenAPI spec).

## License

MIT — see [LICENSE](LICENSE).
