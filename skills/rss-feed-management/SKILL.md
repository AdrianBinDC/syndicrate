---
name: rss-feed-management
description: How to manage RSS feeds using syndicrate
---

# RSS Feed Management

This skill teaches you how to effectively manage RSS, Atom, JSON Feed, and podcast subscriptions using syndicrate.

## Creating Feeds

Use `create_feed` to subscribe to an RSS, Atom, JSON Feed, or podcast URL:

```json
{
  "url": "https://example.com/feed.xml",
  "title": "Example Feed",
  "tags": ["tech", "news"],
  "freshness_ttl_secs": 1800,
  "fetch_now": true
}
```

**Parameters:**
- `url` (required): HTTP or HTTPS URL of the feed (validated against SSRF rules; private/loopback hosts are blocked unless `SYNDICRATE_ALLOW_PRIVATE_NETWORKS=true`)
- `title`: Optional display title (defaults to the feed's own title when fetched)
- `tags`: Optional tags for organization (normalized to lowercase)
- `freshness_ttl_secs`: Optional per-feed cache freshness TTL in seconds (overrides server default)
- `fetch_now`: Fetch and validate immediately on creation (default: `true`; auto-detects `feed_type` as `rss`, `atom`, `json`, or `podcast`)

## Listing & Inspecting Feeds

Use `list_feeds` to see all subscribed feeds, or `get_feed` to inspect a single feed's subscription metadata and cache state (`etag`, `last_modified`, `last_fetched_at`):

```json
{
  "tag": "tech",
  "feed_type": "rss"
}
```

**Parameters (`list_feeds`):**
- `tag`: Optional tag filter (case-insensitive)
- `feed_type`: Optional feed type filter (`"rss"`, `"atom"`, `"json"`, or `"podcast"`)

**Parameters (`get_feed`):**
- `feed_id` (required): Numeric feed ID returned by `create_feed` or `list_feeds`

## Reading Feed Items

Use `read_feed` to browse paginated items for a single feed (cache-first within freshness TTL, with conditional `ETag`/`Last-Modified` `304 Not Modified` refresh when stale). The response includes `total` and `has_more`; advance `offset` until `has_more` is `false` when reading through all matching items:

```json
{
  "feed_id": 123,
  "limit": 20,
  "offset": 0,
  "since": "7d",
  "force_refresh": false,
  "include_summary": true,
  "include_content": false
}
```

## Updating Feeds

Use `update_feed` to modify a feed's properties:

```json
{
  "feed_id": 123,
  "title": "New Title",
  "tags": ["updated", "tech"],
  "freshness_ttl_secs": 3600
}
```

**Parameters:**
- `feed_id` (required): Numeric feed ID
- `url`: Optional new HTTP/HTTPS feed URL
- `title`: Optional new display title
- `description`: Optional new description
- `feed_type`: Optional feed type (`"rss"`, `"atom"`, `"json"`, or `"podcast"`)
- `tags`: Optional replacement list of tags
- `freshness_ttl_secs`: Optional per-feed cache freshness TTL (`0` to clear override and use global default)

## Deleting Feeds

Use `delete_feed` to unsubscribe and remove cached items and FTS5 index entries:

```json
{
  "feed_id": 123
}
```

## Best Practices

1. **Use tags to organize feeds**: Tag feeds by topic, source, or priority
2. **Set appropriate freshness TTL**: Higher TTL reduces network requests; lower TTL keeps fast-moving feeds current
3. **Preview before subscribing**: Use `preview_feed` to inspect feed health and items without writing to SQLite
4. **Keep payloads compact**: Use `include_summary: false` for headline-only scans, and `include_content: true` only when full body text is needed
5. **Monitor cache health**: Use `get_stats` to inspect cache hit ratio, 304 savings, and store counts

## Common Workflows

### Subscribing to a New Feed or Podcast

1. Optionally use `search_podcasts` to discover podcast feed URLs
2. Use `preview_feed` to inspect recent items without subscribing
3. Use `create_feed` to subscribe with tags
4. Use `read_feed` or `get_digest` to browse updates

### Organizing Feeds

1. Use `list_feeds` with `tag` or `feed_type` filters to review subscriptions
2. Use `update_feed` to replace tags or adjust `freshness_ttl_secs`
3. Use `delete_feed` to unsubscribe from unused feeds

### Cache Maintenance

1. Use `get_stats` to check cache hit ratio and store counts
2. Use `purge_cache` with `all: false` (default) to evict only entries older than the retention window, or `all: true` to clear all cached items, search results, and `ETag`/`Last-Modified` validators so the next read repopulates items cleanly (never deletes subscriptions)
3. Adjust `freshness_ttl_secs` per feed as needed
