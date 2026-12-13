---
name: podcast-discovery
description: How to discover and subscribe to podcasts using syndicrate
---

# Podcast Discovery

This skill teaches you how to discover and subscribe to podcasts using syndicrate's podcast search capabilities.

## Searching for Podcasts

Use `search_podcasts` to find podcasts:

```json
{
  "query": "Hard Fork",
  "max_results": 10,
  "force_refresh": false
}
```

**Parameters:**
- `query` (required): Podcast title, topic, or host to search for
- `max_results`: Maximum results to return (default: 10, max: 50)
- `force_refresh`: Bypass local cache and query directly (default: false)

**Providers:**
- **PodcastIndex**: Primary provider (if API keys configured)
- **Apple iTunes**: Fallback provider (always available)

## Previewing Feeds

Before subscribing, use `preview_feed` to inspect a podcast:

```json
{
  "url": "https://example.com/podcast/feed.xml",
  "limit": 10,
  "since": "7d",
  "include_summary": true,
  "include_content": false
}
```

**Parameters:**
- `url` (required): HTTP or HTTPS URL of the podcast feed
- `limit`: Maximum recent items to return (default: 10, max: 50)
- `since`: Only return items published on or after this timestamp
- `until`: Only return items published on or before this timestamp
- `include_summary`: Include item summary text (default: true)
- `include_content`: Include full content text (default: false)

## Subscribing to a Podcast

Once you've found and previewed a podcast, use `create_feed` to subscribe:

```json
{
  "url": "https://example.com/podcast/feed.xml",
  "title": "Hard Fork",
  "tags": ["podcasts", "tech"],
  "fetch_now": true
}
```

## Reading Podcast Episodes

Use `read_feed` to browse episodes from a subscribed podcast:

```json
{
  "feed_id": 123,
  "limit": 20,
  "offset": 0,
  "since": "30d",
  "include_summary": true,
  "include_content": false
}
```

## Best Practices

1. **Use `search_podcasts` first**: Find podcasts by name, topic, or host
2. **Preview before subscribing**: Use `preview_feed` to check episode quality and frequency
3. **Use appropriate tags**: Tag podcasts by genre, host, or topic
4. **Set reasonable freshness TTL**: Podcasts typically update daily or weekly
5. **Use `get_digest` for updates**: See recent episodes across all your subscriptions

## Common Workflows

### Discovering a New Podcast

1. Use `search_podcasts` with a query
2. Review the results and pick a podcast
3. Use `preview_feed` to inspect recent episodes
4. Use `create_feed` to subscribe with appropriate tags
5. Use `read_feed` to browse episodes

### Finding Episodes on a Topic

1. Use `search_items` with a query and tag filter
2. Use `get_digest` with a tag filter to see recent updates
3. Use `read_feed` to browse specific episodes

### Managing Podcast Subscriptions

1. Use `list_feeds` with `feed_type: "podcast"` to see all podcasts
2. Use `update_feed` to modify tags or settings
3. Use `delete_feed` to unsubscribe
