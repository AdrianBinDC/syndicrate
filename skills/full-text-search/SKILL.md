---
name: full-text-search
description: How to search cached content using syndicrate's full-text search
---

# Full-Text Search

This skill teaches you how to search cached articles and podcast episodes using syndicrate's full-text search capabilities.

## Searching for Content

Use `search_items` to search across cached content:

```json
{
  "query": "rust programming",
  "feed_id": 123,
  "tag": "tech",
  "since": "30d",
  "until": "2026-12-13",
  "limit": 20,
  "offset": 0,
  "include_summary": true,
  "include_content": false
}
```

**Parameters:**
- `query` (required): Full-text keyword query
- `feed_id`: Optional numeric feed ID filter
- `tag`: Optional tag filter
- `since`: Optional lower bound timestamp
- `until`: Optional upper bound timestamp
- `limit`: Maximum matches to return (default: 20, max: 200)
- `offset`: Pagination offset (default: 0)
- `include_summary`: Include item summary text (default: true)
- `include_content`: Include full content text (default: false)

## Search Syntax

The search uses SQLite FTS5 (Full-Text Search 5) syntax:

- **Simple keywords**: `rust programming` (matches documents containing both words)
- **Phrases**: `"rust programming"` (matches exact phrase)
- **Boolean operators**: `rust AND programming`, `rust OR python`
- **Prefix search**: `rust*` (matches words starting with "rust")
- **Negation**: `rust NOT python`

## Filtering by Feed

Use `feed_id` to search within a specific feed:

```json
{
  "query": "rust",
  "feed_id": 123,
  "limit": 50
}
```

## Filtering by Tag

Use `tag` to search within a specific tag:

```json
{
  "query": "rust",
  "tag": "tech",
  "limit": 50
}
```

## Time Filtering

Use `since` and `until` to filter by publication date:

```json
{
  "query": "rust",
  "since": "7d",
  "until": "2026-12-13",
  "limit": 50
}
```

## Best Practices

1. **Use specific keywords**: More specific queries return more relevant results
2. **Combine filters**: Use `feed_id`, `tag`, and time filters to narrow results
3. **Use pagination**: Use `limit` and `offset` to page through results
4. **Control content**: Use `include_summary` and `include_content` to control payload size
5. **Understand FTS5 syntax**: Use quotes for phrases, boolean operators for complex queries

## Common Workflows

### Finding Articles on a Topic

```json
{
  "query": "machine learning",
  "tag": "tech",
  "since": "30d",
  "limit": 50
}
```

### Finding Episodes in a Specific Podcast

```json
{
  "query": "rust",
  "feed_id": 123,
  "limit": 100
}
```

### Finding Recent Updates

```json
{
  "query": "breaking news",
  "since": "24h",
  "limit": 50
}
```

### Finding Content with Specific Keywords

```json
{
  "query": "\"machine learning\" AND \"neural networks\"",
  "tag": "tech",
  "since": "90d",
  "limit": 100
}
```
