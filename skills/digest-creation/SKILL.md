---
name: digest-creation
description: How to create and customize digests using syndicrate
---

# Digest Creation

This skill teaches you how to create and customize digests of recent articles and podcast episodes using syndicrate.

## Creating a Digest

Use `get_digest` to build a chronological digest of recent updates:

```json
{
  "tag": "tech",
  "since": "7d",
  "until": "2026-12-13",
  "limit": 30,
  "offset": 0,
  "refresh_stale": true,
  "include_summary": true,
  "include_content": false
}
```

**Parameters:**
- `tag`: Optional tag filter (e.g., "tech" or "podcasts")
- `since`: Only include items published on or after this timestamp (default: "7d")
- `until`: Only include items published on or before this timestamp
- `limit`: Maximum items to return (default: 30, max: 200)
- `offset`: Pagination offset (default: 0)
- `refresh_stale`: Refresh stale feeds before building digest (default: true)
- `include_summary`: Include item summary text (default: true)
- `include_content`: Include full content text (default: false)

## Time Window Formats

The `since` and `until` parameters accept multiple formats:

- **RFC3339**: `2026-12-13T00:00:00Z` or `2026-12-13T00:00:00-05:00`
- **Date**: `2026-12-13` (resolves to 00:00:00Z for `since`, 23:59:59Z for `until`)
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

Use `include_summary` and `include_content` to control what's included:

- **Headline-only**: `include_summary: false, include_content: false`
- **With summaries**: `include_summary: true, include_content: false` (default)
- **With full content**: `include_summary: true, include_content: true`

## Best Practices

1. **Use appropriate time windows**: Shorter windows (24h, 7d) for daily digests, longer windows (30d, 90d) for weekly/monthly reviews
2. **Use tags to focus**: Filter by tag to see updates from specific topics
3. **Set reasonable limits**: Higher limits return more items but may be slower
4. **Use `refresh_stale: false` for speed**: Skip refreshing stale feeds if you only want cached content
5. **Combine with `search_items`**: Use `search_items` for keyword search, `get_digest` for chronological updates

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
