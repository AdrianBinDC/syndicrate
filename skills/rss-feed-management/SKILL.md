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
- `url` (required): HTTP or HTTPS URL of the feed
- `title`: Optional display title (defaults to feed's title)
- `tags`: Optional tags for organization
- `freshness_ttl_secs`: Optional per-feed cache freshness TTL in seconds
- `fetch_now`: Fetch and validate immediately (default: true)

## Listing Feeds

Use `list_feeds` to see all subscribed feeds:

```json
{
  "tag": "tech",
  "feed_type": "rss"
}
```

**Parameters:**
- `tag`: Optional tag filter (case-insensitive)
- `feed_type`: Optional feed type filter ("rss", "atom", "json", or "podcast")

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
- `url`: Optional new feed URL
- `title`: Optional new display title
- `description`: Optional new description
- `feed_type`: Optional feed type
- `tags`: Optional replacement list of tags
- `freshness_ttl_secs`: Optional per-feed cache freshness TTL (0 to clear)

## Deleting Feeds

Use `delete_feed` to unsubscribe and remove cached items:

```json
{
  "feed_id": 123
}
```

## Best Practices

1. **Use tags to organize feeds**: Tag feeds by topic, source, or frequency
2. **Set appropriate freshness TTL**: Higher TTL reduces network requests but may show stale content
3. **Regularly review subscriptions**: Remove feeds you no longer need
4. **Use `preview_feed` before subscribing**: Check feed quality before committing
5. **Monitor cache hit ratio**: Use `get_stats` to see cache performance

## Common Workflows

### Subscribing to a New Podcast

1. Use `search_podcasts` to find the podcast
2. Use `preview_feed` to inspect recent episodes
3. Use `create_feed` to subscribe with appropriate tags
4. Use `get_digest` to see recent updates

### Organizing Feeds

1. Use `list_feeds` with tag filters to review subscriptions
2. Use `update_feed` to add or modify tags
3. Use `delete_feed` to remove unused feeds

### Cache Maintenance

1. Use `get_stats` to check cache hit ratio
2. Use `purge_cache` with `all: true` to clear stale cache entries
3. Adjust `freshness_ttl_secs` per feed as needed
