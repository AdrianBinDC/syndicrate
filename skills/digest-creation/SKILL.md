---
name: digest-creation
description: How to create and customize digests using syndicrate
---

# Digest Creation

This skill teaches you how to create and customize digests of recent articles and podcast episodes using syndicrate.

## Creating a Digest

Use `get_digest` to build a chronological digest of recent updates across all subscribed feeds (or filtered by tag):

```json
{
  "tag": "tech",
  "since": "7d",
  "limit": 30,
  "offset": 0,
  "refresh_stale": true,
  "include_summary": true,
  "summary_max_chars": 280,
  "include_content": false
}
```

**Parameters:**
- `tag`: Optional tag filter (e.g., `"tech"` or `"podcasts"`)
- `since`: Only include items published on or after this timestamp (default: `"7d"`)
- `until`: Optional upper bound timestamp (e.g., an example date `"2026-12-13"` resolves to `23:59:59Z`)
- `limit`: Maximum items to return (default: `30`, max: `200`)
- `offset`: Pagination offset (default: `0`)
- `refresh_stale`: Refresh stale feeds concurrently before building the digest (default: `true`)
- `include_summary`: Include item `summary` text (default: `true`; set to `false` for fast headline-only scans)
- `summary_max_chars`: Maximum characters per item summary in digest responses (default: `280`; set to `0` for the full stored summary up to 1000 chars). Ignored when `include_summary` is `false`
- `include_content`: Include full `content_text` (default: `false`)

Returned items include both numeric `published_at` and RFC3339 UTC `published_at_iso` timestamps. The response also includes `total` (total matching items in the window) and `has_more` (`true` when `offset + items.len() < total`).

## Pagination

`get_digest` defaults to `limit: 30` (max `200`). Check `has_more` and `total` on every response rather than assuming all items in the window were returned:

- If `has_more` is `true`, request subsequent pages by advancing `offset` (for example, `offset: 30`, `60`, …) until `has_more` is `false`.
- Pass `refresh_stale: false` on follow-up pages so already-refreshed feeds are not re-checked mid-pagination.

## Time Window Formats

The `since` and `until` parameters accept multiple formats:

- **RFC3339**: `2026-12-13T00:00:00Z` or `2026-12-13T00:00:00-05:00`
- **Date**: `2026-12-13` (resolves to `00:00:00Z` for `since`, `23:59:59Z` for `until`)
- **Unix seconds**: `1796688000`
- **Relative**: `24h`, `7d`, `30m`

## Filtering by Tag

Use the `tag` parameter to filter by tag:

```json
{
  "tag": "podcasts",
  "since": "24h",
  "limit": 50
}
```

## Controlling Content

Use `include_summary`, `summary_max_chars`, and `include_content` to control response size:

- **Fast headline-only scan**: `include_summary: false, include_content: false`
- **Compact summaries (default)**: `include_summary: true, summary_max_chars: 280, include_content: false` (caps summaries at 280 characters)
- **Full stored summaries**: `include_summary: true, summary_max_chars: 0, include_content: false`
- **With full content**: `include_summary: true, include_content: true`

## Grouping & Categorization with `group_digest`

`group_digest` builds the same digest window as `get_digest`, then uses the optional GLiNER2.5 NER sidecar to classify and cluster items into story groups. It requires `SYNDICRATE_NER_URL` to be configured (start the sidecar with `docker compose --profile ner-cpu up -d --build`, or `--profile ner-gpu` on CUDA hosts); without it the tool returns a clear "not configured" error.

Two grouping modes:

1. **Dynamic categories** — pass `categories` with your own zero-shot labels (e.g. `["AI & Hardware", "Security", "Markets"]`). Each item is bucketed into its best-matching category; items scoring below `classification_threshold` (default `0.35`) land in `"Uncategorized"`. Set `multi_label: true` to allow an item in multiple buckets.
2. **Entity auto-clustering** — omit `categories`. The sidecar extracts entities (default types: `organization`, `product`, `technology`, `person`; narrow with `entity_types`) and items are clustered by shared entities. Tune extraction sensitivity with `threshold` (default `0.45`).

Choose by intent: **dynamic categories** sub-bucket an already-filtered set by topic; use **entity auto-clustering** when the goal is merging one story across many feeds, since single-label category mode classifies each item independently and splits one story across buckets.

The response contains `groups[]`, each with `label`, `grouping_basis` (`"category"` or `"entity"`), `item_count`, aggregated `top_entities`, and the grouped `items`. Analyses are cached in SQLite by schema + content hash, so repeated calls over unchanged content are fast (`analysis_cache_hits` in the response).

For compact synthesis on large digests (`limit: 50..200`), set `include_summary: false`: `include_item_entities` already defaults to `false` (groups carry headline/link/timestamp metadata plus group-level `top_entities` without per-item entity arrays — set `include_item_entities: true` only when per-item entity spans are needed).

### Category Digest (compact)

```json
{
  "since": "24h",
  "categories": ["AI & Hardware", "Security", "Markets"],
  "include_summary": false,
  "include_content": false
}
```

### Topic-Filtered Briefing (`only_categories`)

When the user asks for **one specific topic** across many feeds (e.g. *"morning political news"* or *"AI updates"*), **do not** pull 100+ mixed items via `get_digest` and filter them in your context window. Instead, pass **3–6 competing `categories`** to `group_digest` (never a single category alone, which softmaxes to `1.0` on every item) and set `only_categories` to return only the matching bucket(s). The full multi-category analysis stays cached in SQLite, so follow-up topic slices are instant cache hits. Do not add `feed_type` to this pattern: tagged feeds span multiple types (an AI-tagged feed may be `atom`, not `rss`), so a `feed_type` filter silently misses them. Example:

```json
{
  "since": "2026-12-16T05:00:00Z",
  "limit": 200,
  "categories": [
    "US Politics & Government",
    "Foreign Policy & Geopolitics",
    "Tech & Science",
    "Business & Markets",
    "Sports & Culture"
  ],
  "only_categories": ["US Politics & Government", "Foreign Policy & Geopolitics"],
  "include_uncategorized": false,
  "include_summary": false,
  "include_item_entities": false,
  "background_refresh": true
}
```

### Entity-Clustering Digest (omit `categories`)

```json
{
  "tag": "tech",
  "since": "7d",
  "entity_types": ["organization", "product"],
  "include_summary": false,
  "include_content": false
}
```

## Best Practices

1. **Use appropriate time windows**: Shorter windows (`24h`, `7d`) for daily digests, longer windows (`30d`, `90d`) for weekly/monthly reviews
2. **Use tags to focus**: Filter by `tag` to see updates from specific topics
3. **Check `has_more` and `total` when paginating**: Advance `offset` with `refresh_stale: false` on follow-up pages until `has_more` is `false` so busy windows are never silently truncated
4. **Use `refresh_stale: false` for speed**: Skip refreshing stale feeds when you only want cached content
5. **Combine with `search_items`**: Use `search_items` for keyword search and `get_digest` for chronological updates

## Common Workflows

### Daily Digest

```json
{
  "since": "24h",
  "limit": 50,
  "include_summary": true
}
```

### Weekly Tech Digest

```json
{
  "tag": "tech",
  "since": "7d",
  "limit": 100,
  "include_summary": true
}
```

### Podcast Episode Digest

```json
{
  "tag": "podcasts",
  "since": "7d",
  "limit": 30,
  "include_summary": true
}
```

### Headline-Only Digest

```json
{
  "since": "7d",
  "limit": 100,
  "include_summary": false,
  "include_content": false
}
```
