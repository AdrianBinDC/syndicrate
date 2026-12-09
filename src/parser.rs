use feed_rs::model::FeedType;

use crate::error::{Result, SyndicrateError};
use crate::security::hash_identifier;
use crate::store::NewItem;

const MAX_SUMMARY_CHARS: usize = 1_000;
const MAX_CONTENT_CHARS: usize = 4_000;

#[derive(Debug, Clone)]
pub struct ParsedFeed {
    pub title: Option<String>,
    pub description: Option<String>,
    pub site_url: Option<String>,
    pub feed_type: String,
    pub items: Vec<NewItem>,
}

/// Parse RSS (0.9x/1.0/2.0), Atom, or JSON Feed bytes into normalized feed metadata and items.
pub fn parse_feed(bytes: &[u8]) -> Result<ParsedFeed> {
    let feed = feed_rs::parser::parse(bytes)
        .map_err(|e| SyndicrateError::Parse(format!("failed to parse feed: {e}")))?;

    let title = feed
        .title
        .map(|t| clean_text(&t.content, 300))
        .filter(|s| !s.is_empty());
    let description = feed
        .description
        .map(|d| clean_text(&d.content, MAX_SUMMARY_CHARS))
        .filter(|s| !s.is_empty());
    let site_url = feed
        .links
        .iter()
        .find(|l| l.rel.as_deref().unwrap_or("alternate") == "alternate")
        .or_else(|| feed.links.first())
        .map(|l| l.href.clone())
        .filter(|s| !s.is_empty());

    let fallback_durations = extract_itunes_durations_by_item(bytes);
    let mut has_audio = false;
    let mut items = Vec::with_capacity(feed.entries.len());

    for (idx, entry) in feed.entries.into_iter().enumerate() {
        let entry_title = entry
            .title
            .map(|t| clean_text(&t.content, 500))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(untitled)".to_string());

        let link = entry
            .links
            .iter()
            .find(|l| l.rel.as_deref().unwrap_or("alternate") == "alternate")
            .or_else(|| entry.links.first())
            .map(|l| l.href.clone())
            .filter(|s| !s.is_empty());

        let author = entry
            .authors
            .first()
            .and_then(|p| p.name.as_deref())
            .map(|name| clean_text(name, 200))
            .filter(|s| !s.is_empty());

        let summary = entry
            .summary
            .map(|s| clean_text(&s.content, MAX_SUMMARY_CHARS))
            .filter(|s| !s.is_empty());

        let content_text = entry
            .content
            .and_then(|c| c.body)
            .map(|b| clean_text(&b, MAX_CONTENT_CHARS))
            .filter(|s| !s.is_empty());

        let published_at = entry
            .published
            .or(entry.updated)
            .map(|dt| dt.timestamp().as_second());

        let (audio_url, audio_mime, mut duration_secs) = extract_audio(&entry.media);
        if audio_url.is_some() {
            has_audio = true;
            duration_secs = fallback_durations
                .get(idx)
                .copied()
                .flatten()
                .or(duration_secs);
        }

        let guid = if !entry.id.trim().is_empty() {
            entry.id.trim().to_string()
        } else if let Some(ref href) = link {
            href.clone()
        } else {
            format!(
                "gen:{}",
                hash_identifier(&format!(
                    "{}:{}",
                    entry_title,
                    published_at.unwrap_or_default()
                ))
            )
        };

        items.push(NewItem {
            guid,
            title: entry_title,
            link,
            author,
            summary,
            content_text,
            published_at,
            audio_url,
            audio_mime,
            duration_secs,
        });
    }

    let feed_type = if has_audio {
        "podcast".to_string()
    } else {
        match feed.feed_type {
            FeedType::Atom => "atom".to_string(),
            FeedType::JSON => "json".to_string(),
            FeedType::RSS0 | FeedType::RSS1 | FeedType::RSS2 => "rss".to_string(),
        }
    };

    Ok(ParsedFeed {
        title,
        description,
        site_url,
        feed_type,
        items,
    })
}

fn extract_audio(
    media: &[feed_rs::model::MediaObject],
) -> (Option<String>, Option<String>, Option<u64>) {
    let fallback_duration = media
        .iter()
        .find_map(|obj| obj.duration.map(|d| d.as_secs()));

    for obj in media {
        let obj_duration = obj.duration.map(|d| d.as_secs());
        for content in &obj.content {
            let is_audio = content
                .content_type
                .as_ref()
                .is_some_and(|ct| ct.ty().as_str().eq_ignore_ascii_case("audio"))
                || content.url.as_ref().is_some_and(|u| {
                    let s = u.as_str().to_ascii_lowercase();
                    s.contains(".mp3")
                        || s.contains(".m4a")
                        || s.contains(".ogg")
                        || s.contains(".opus")
                        || s.contains(".aac")
                });
            if is_audio {
                if let Some(url) = &content.url {
                    let mime = content.content_type.as_ref().map(|ct| ct.to_string());
                    let dur = content
                        .duration
                        .map(|d| d.as_secs())
                        .or(obj_duration)
                        .or(fallback_duration);
                    return (Some(url.to_string()), mime, dur);
                }
            }
        }
    }
    (None, None, None)
}

/// Workaround for `feed-rs` 3.x issues with `<itunes:duration>`:
/// - drops `<itunes:duration>` when an RSS `<item>` lacks `<itunes:title>` / `<itunes:summary>`
/// - misparses `MM:SS` values via `parse_npt` (e.g. `16:35` becomes `16` seconds)
///
/// Extract `<itunes:duration>` per `<item>` block directly from the raw XML.
fn extract_itunes_durations_by_item(bytes: &[u8]) -> Vec<Option<u64>> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let lower = text.to_ascii_lowercase();
    let mut durations = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = lower[cursor..].find("<item") {
        let item_start = cursor + rel_start;
        // Verify tag boundary (`<item>` or `<item ...>`)
        let after = lower.as_bytes().get(item_start + 5).copied();
        if !matches!(after, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')) {
            cursor = item_start + 5;
            continue;
        }
        let Some(rel_end) = lower[item_start..].find("</item>") else {
            break;
        };
        let item_end = item_start + rel_end;
        let slice_lower = &lower[item_start..item_end];
        let slice_orig = &text[item_start..item_end];
        let dur = extract_itunes_duration_in_item(slice_lower, slice_orig);
        durations.push(dur);
        cursor = item_end + "</item>".len();
    }
    durations
}

fn extract_itunes_duration_in_item(slice_lower: &str, slice_orig: &str) -> Option<u64> {
    const OPEN_TAG: &str = "<itunes:duration";
    const CLOSE_TAG: &str = "</itunes:duration";

    let mut search_from = 0usize;
    while let Some(rel) = slice_lower[search_from..].find(OPEN_TAG) {
        let d_start = search_from + rel;
        let after_name = d_start + OPEN_TAG.len();
        let next_byte = slice_lower.as_bytes().get(after_name).copied();
        if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            search_from = after_name;
            continue;
        }
        let open_gt = slice_lower[after_name..].find('>')? + after_name;
        if slice_lower[after_name..open_gt].trim_end().ends_with('/') {
            search_from = open_gt + 1;
            continue;
        }
        let open_end = open_gt + 1;
        let close_start = slice_lower[open_end..].find(CLOSE_TAG)? + open_end;
        let close_after = close_start + CLOSE_TAG.len();
        let close_gt = slice_lower[close_after..].find('>')? + close_after;
        if !slice_lower[close_after..close_gt].trim().is_empty() {
            search_from = close_after;
            continue;
        }
        return parse_itunes_duration(&slice_orig[open_end..close_start]);
    }
    None
}

fn parse_itunes_duration(raw: &str) -> Option<u64> {
    let mut trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
    {
        trimmed = inner.trim();
    }
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs);
    }
    let parts: Vec<u64> = trimmed
        .split(':')
        .map(|p| p.trim().parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    match parts.as_slice() {
        [m, s] => Some(m.saturating_mul(60).saturating_add(*s)),
        [h, m, s] => Some(
            h.saturating_mul(3_600)
                .saturating_add(m.saturating_mul(60))
                .saturating_add(*s),
        ),
        _ => None,
    }
}

/// Strip HTML markup, decode common entities, normalize whitespace, and truncate cleanly.
pub fn clean_text(raw: &str, max_chars: usize) -> String {
    let stripped = strip_html_tags(raw);
    let decoded = decode_basic_entities(&stripped);

    let mut collapsed = String::with_capacity(decoded.len().min(max_chars + 16));
    let mut prev_space = true;
    for ch in decoded.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    let trimmed = collapsed.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    let mut skip_block: Option<&'static str> = None;
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &input[i..];
        if let Some(end_tag) = skip_block {
            if rest.len() >= end_tag.len() && rest[..end_tag.len()].eq_ignore_ascii_case(end_tag) {
                i += end_tag.len();
                skip_block = None;
                continue;
            }
            if let Some(ch) = rest.chars().next() {
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }

        if rest.starts_with("<script") && !in_tag {
            skip_block = Some("</script>");
            i += 7;
            continue;
        }
        if rest.starts_with("<style") && !in_tag {
            skip_block = Some("</style>");
            i += 6;
            continue;
        }

        let ch = rest.chars().next().unwrap();
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' if in_tag => {
                in_tag = false;
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
        i += ch.len_utf8();
    }
    out
}

fn decode_basic_entities(input: &str) -> String {
    input
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&#x27;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RSS_PODCAST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
    <rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
      <channel>
        <title>Rustacean Station</title>
        <link>https://rustacean-station.org</link>
        <description><![CDATA[<p>A community <b>podcast</b> &amp; show.</p>]]></description>
        <item>
          <guid>ep-100</guid>
          <title>Episode 100: Async &amp; Beyond</title>
          <link>https://rustacean-station.org/episode/100</link>
          <author>Ferris</author>
          <pubDate>Tue, 08 Dec 2026 12:00:00 GMT</pubDate>
          <description><![CDATA[<script>alert(1)</script><p>Great <em>episode</em> about Rust.</p>]]></description>
          <enclosure url="https://cdn.example.com/ep100.mp3" length="123456" type="audio/mpeg" />
          <itunes:duration>1845</itunes:duration>
        </item>
      </channel>
    </rss>"#;

    const SAMPLE_ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
    <feed xmlns="http://www.w3.org/2005/Atom">
      <title>Inside Rust</title>
      <link href="https://blog.rust-lang.org/"/>
      <entry>
        <id>urn:uuid:1234</id>
        <title>Release 1.100</title>
        <link href="https://blog.rust-lang.org/1.100"/>
        <updated>2026-12-01T10:00:00Z</updated>
        <summary>Release notes &amp; &lt;b&gt;changelog&lt;/b&gt;</summary>
      </entry>
    </feed>"#;

    const SAMPLE_JSON_FEED: &str = r#"{
      "version": "https://jsonfeed.org/version/1.1",
      "title": "JSON News",
      "home_page_url": "https://json.example.com/",
      "items": [
        {
          "id": "j-1",
          "url": "https://json.example.com/1",
          "title": "Hello JSON Feed",
          "content_text": "Plain text body",
          "date_published": "2026-12-05T08:30:00Z"
        }
      ]
    }"#;

    #[test]
    fn parses_rss_podcast_with_enclosure_and_strips_html() {
        let parsed = parse_feed(SAMPLE_RSS_PODCAST.as_bytes()).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Rustacean Station"));
        assert_eq!(parsed.feed_type, "podcast");
        assert_eq!(
            parsed.description.as_deref(),
            Some("A community podcast & show.")
        );
        assert_eq!(parsed.items.len(), 1);
        let item = &parsed.items[0];
        assert_eq!(item.guid, "ep-100");
        assert_eq!(item.title, "Episode 100: Async & Beyond");
        assert_eq!(item.summary.as_deref(), Some("Great episode about Rust."));
        assert_eq!(
            item.audio_url.as_deref(),
            Some("https://cdn.example.com/ep100.mp3")
        );
        assert_eq!(item.audio_mime.as_deref(), Some("audio/mpeg"));
        assert_eq!(item.duration_secs, Some(1845));
    }

    #[test]
    fn parses_atom_and_json_feeds() {
        let atom = parse_feed(SAMPLE_ATOM.as_bytes()).unwrap();
        assert_eq!(atom.feed_type, "atom");
        assert_eq!(atom.items.len(), 1);
        assert_eq!(
            atom.items[0].summary.as_deref(),
            Some("Release notes & changelog")
        );

        let jf = parse_feed(SAMPLE_JSON_FEED.as_bytes()).unwrap();
        assert_eq!(jf.feed_type, "json");
        assert_eq!(jf.items.len(), 1);
        assert_eq!(jf.items[0].guid, "j-1");
    }

    #[test]
    fn rejects_malformed_feed() {
        assert!(matches!(
            parse_feed(b"not a valid feed at all"),
            Err(SyndicrateError::Parse(_))
        ));
    }

    #[test]
    fn parses_itunes_duration_formats() {
        let rss = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
          <channel>
            <title>Duration Test Podcast</title>
            <link>https://podcast.example.com</link>
            <item>
              <guid>ep-mmss</guid>
              <title>MM:SS Episode</title>
              <itunes:title>MM:SS Episode</itunes:title>
              <enclosure url="https://cdn.example.com/mmss.mp3" length="1000" type="audio/mpeg" />
              <itunes:duration>16:35</itunes:duration>
            </item>
            <item>
              <guid>ep-hhmmss</guid>
              <title>HH:MM:SS Episode</title>
              <itunes:title>HH:MM:SS Episode</itunes:title>
              <enclosure url="https://cdn.example.com/hhmmss.mp3" length="2000" type="audio/mpeg" />
              <itunes:duration>1:02:03</itunes:duration>
            </item>
            <item>
              <guid>ep-secs</guid>
              <title>Seconds Episode</title>
              <itunes:title>Seconds Episode</itunes:title>
              <enclosure url="https://cdn.example.com/secs.mp3" length="3000" type="audio/mpeg" />
              <itunes:duration>1845</itunes:duration>
            </item>
            <item>
              <guid>ep-submin</guid>
              <title>Sub-minute Episode</title>
              <itunes:title>Sub-minute Episode</itunes:title>
              <enclosure url="https://cdn.example.com/submin.mp3" length="4000" type="audio/mpeg" />
              <itunes:duration>00:45</itunes:duration>
            </item>
          </channel>
        </rss>"#;

        let parsed = parse_feed(rss.as_bytes()).unwrap();
        assert_eq!(parsed.feed_type, "podcast");
        assert_eq!(parsed.items.len(), 4);
        assert_eq!(parsed.items[0].duration_secs, Some(995));
        assert_eq!(parsed.items[1].duration_secs, Some(3723));
        assert_eq!(parsed.items[2].duration_secs, Some(1845));
        assert_eq!(parsed.items[3].duration_secs, Some(45));
    }

    #[test]
    fn parses_itunes_duration_edge_cases() {
        let rss = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
          <channel>
            <title>Edge Case Podcast</title>
            <link>https://podcast.example.com</link>
            <item>
              <guid>ep-ws</guid>
              <title>Whitespace Around Value</title>
              <itunes:summary>With itunes metadata</itunes:summary>
              <enclosure url="https://cdn.example.com/ws.mp3" length="1000" type="audio/mpeg" />
              <itunes:duration>
                16:35
              </itunes:duration>
            </item>
            <item>
              <guid>ep-missing</guid>
              <title>Missing Duration</title>
              <enclosure url="https://cdn.example.com/missing.mp3" length="2000" type="audio/mpeg" />
            </item>
            <item>
              <guid>ep-attr-cdata</guid>
              <title>Attribute and CDATA</title>
              <itunes:summary>With attributes and CDATA</itunes:summary>
              <enclosure url="https://cdn.example.com/cdata.mp3" length="3000" type="audio/mpeg" />
              <itunes:duration type="npt"><![CDATA[ 02:15 ]]></itunes:duration>
            </item>
            <item>
              <guid>ep-self-closing</guid>
              <title>Self-closing Empty Duration</title>
              <enclosure url="https://cdn.example.com/empty.mp3" length="4000" type="audio/mpeg" />
              <itunes:duration />
            </item>
          </channel>
        </rss>"#;

        let parsed = parse_feed(rss.as_bytes()).unwrap();
        assert_eq!(parsed.feed_type, "podcast");
        assert_eq!(parsed.items.len(), 4);
        assert_eq!(parsed.items[0].duration_secs, Some(995));
        assert_eq!(parsed.items[1].duration_secs, None);
        assert_eq!(parsed.items[2].duration_secs, Some(135));
        assert_eq!(parsed.items[3].duration_secs, None);
    }
}
