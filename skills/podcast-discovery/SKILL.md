---
name: podcast-discovery
description: How to discover and subscribe to podcasts using syndicrate
---

# Podcast Discovery

This skill teaches you how to discover, preview, and subscribe to podcasts using syndicrate's podcast search and Podcasting 2.0 capabilities.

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
- `max_results`: Maximum results to return (default: `10`, max: `50`)
- `force_refresh`: Bypass local search cache and query providers directly (default: `false`)

**Providers (`provider` field in response):**
- **`podcastindex`**: Primary provider when `PODCASTINDEX_API_KEY` and `PODCASTINDEX_API_SECRET` are configured
- **`podcastindex+apple`**: PodcastIndex results supplemented with deduplicated Apple results when PodcastIndex returns fewer than `max_results`
- **`apple`**: Automatic Apple iTunes Search API fallback when PodcastIndex credentials are unset or unavailable

## Previewing Feeds

Before subscribing, use `preview_feed` to inspect a podcast without writing anything to SQLite:

```json
{
  "url": "https://example.com/podcast/feed.xml",
  "limit": 10,
  "since": "7d",
  "include_summary": true,
  "include_content": false
}
```

`preview_feed` validates the URL against SSRF rules and automatically uses PodcastIndex when the feed is indexed (exposing Podcasting 2.0 metadata such as `transcripts`, `chapters_url`, `persons`, `season`, and `episode_number`), falling back to direct HTTP feed fetching otherwise.

**Parameters:**
- `url` (required): HTTP or HTTPS URL of the podcast feed
- `limit`: Maximum recent episodes to return (default: `10`, max: `50`)
- `since`: Only return episodes published on or after this timestamp (`RFC3339`, `YYYY-MM-DD`, Unix seconds, or relative like `"7d"`)
- `until`: Only return episodes published on or before this timestamp
- `include_summary`: Include episode `summary` text (default: `true`; set to `false` for headline-only listings)
- `include_content`: Include full `content_text` (default: `false`)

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

Use `read_feed` to browse episodes from a subscribed podcast (includes audio enclosures, durations, and Podcasting 2.0 metadata when available):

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
2. **Preview before subscribing**: `preview_feed` is read-only and never pollutes your SQLite store
3. **Use appropriate tags**: Tag podcasts (e.g., `"podcasts"`, `"tech"`) for easy filtering in `get_digest` and `search_items`
4. **Set reasonable freshness TTL**: Podcasts typically update daily or weekly
5. **Keep payloads compact**: Leave `include_content: false` when scanning episode lists, and enable it only when full show notes are needed

## Common Workflows

### Discovering a New Podcast

1. Use `search_podcasts` with a query
2. Review the results and pick a podcast `feed_url`
3. Use `preview_feed` to inspect recent episodes and Podcasting 2.0 metadata
4. Use `create_feed` to subscribe with appropriate tags
5. Use `read_feed` to browse episodes

### Finding Episodes on a Topic

1. Use `search_items` with a keyword `query` and `tag` filter
2. Use `get_digest` with a `tag` filter to see recent updates
3. Use `read_feed` to inspect specific episodes

### Managing Podcast Subscriptions

1. Use `list_feeds` with `feed_type: "podcast"` to see all subscribed podcasts
2. Use `update_feed` to modify tags or `freshness_ttl_secs`
3. Use `delete_feed` to unsubscribe
