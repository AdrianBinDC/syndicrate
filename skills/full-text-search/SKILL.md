---
name: full-text-search
description: How to search cached content using syndicrate's full-text search
---

# Full-Text Search

This skill teaches you how to search cached articles and podcast episodes using syndicrate's SQLite FTS5 full-text search capabilities.

## Searching for Content

Use `search_items` to search across cached content:

```json
{
  "query": "rust programming",
  "feed_id": 123,
  "tag": "tech",
  "since": "30d",
  "limit": 20,
  "offset": 0,
  "include_summary": true,
  "include_content": false
}
```

**Parameters:**
- `query` (required): Space-separated keyword query across item `title`, `summary`, `content_text`, and `author`
- `feed_id`: Optional numeric feed ID filter
- `tag`: Optional tag filter (case-insensitive)
- `since`: Optional lower bound timestamp (`RFC3339`, `YYYY-MM-DD`, Unix seconds, or relative like `"30d"`)
- `until`: Optional upper bound timestamp (for example `"2026-12-13"` resolves to `23:59:59Z`)
- `limit`: Maximum matches to return (default: `20`, max: `200`)
- `offset`: Pagination offset (default: `0`)
- `include_summary`: Include item `summary` text on returned items (default: `true`; set to `false` for headline-only listings)
- `include_content`: Include full `content_text` on returned items (default: `false`; FTS5 still searches full `content_text` even when omitted from the response)

## Search Syntax & Matching Behavior

`syndicrate` sanitizes search queries into safe FTS5 expressions, matching every term or quoted phrase as an implicit `AND` across the FTS5 index:

- **Multiple keywords**: `rust async` matches items containing both `rust` and `async` across `title`, `summary`, `content_text`, or `author`
- **Exact phrase matching**: Wrap words in balanced double quotes—such as `"borrow checker"` or `"machine learning" rust`—to match that exact contiguous word sequence (mixing phrases and unquoted keywords is supported). An unmatched `"` safely falls back to plain keyword matching
- **No raw boolean, wildcard, or column operators**: Words and syntax like `AND`, `OR`, `NOT`, `NEAR`, `*`, and `title:foo` are treated as literal search tokens (both inside and outside quotes) rather than FTS5 operators—keep queries to plain keywords and quoted phrases so you don't accidentally require literal `"OR"` or `"NOT"` in results
- **Content coverage**: Full `content_text` is always indexed and searched even when `include_content` is `false`
- **Timestamps**: Returned items include both numeric `published_at` and RFC3339 UTC `published_at_iso`
- **Pagination**: Responses include `count` (items on this page), `total` (all matching items), and `has_more` (`true` when more pages remain via `offset`)

## Filtering by Feed

Use `feed_id` to search within a specific subscribed feed:

```json
{
  "query": "rust",
  "feed_id": 123,
  "limit": 50
}
```

## Filtering by Tag

Use `tag` to search across feeds sharing a tag:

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
  "limit": 50
}
```

## Best Practices

1. **Use plain keywords and quoted phrases**: Stick to 2–4 specific content words or balanced double-quoted phrases (e.g., `"borrow checker"`) instead of boolean operators (`OR`/`NOT`), wildcards (`*`), or column prefixes (`title:`)
2. **Combine filters**: Pair `query` with `feed_id`, `tag`, `since`, and `until` to narrow results
3. **Keep responses compact**: Leave `include_content: false` while scanning matches, then fetch specific feeds/items with `include_content: true` only when full article text is needed
4. **Use pagination**: Check `has_more` and `total`, and advance `offset` with `limit` until `has_more` is `false`
5. **Pair with `get_digest`**: Use `search_items` for keyword lookup and `get_digest` for chronological browsing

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
  "query": "security advisory",
  "since": "24h",
  "limit": 50
}
```

### Narrowing Results with Multiple Keywords

```json
{
  "query": "machine learning neural networks",
  "tag": "tech",
  "since": "90d",
  "limit": 100
}
```
