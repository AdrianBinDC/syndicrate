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
