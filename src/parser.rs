use std::time::Instant;

use feed_rs::model::FeedType;
use tracing::debug;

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
    let start = Instant::now();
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
            ..Default::default()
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

    debug!(
        input_bytes = bytes.len(),
        items = items.len(),
        duration_ms = start.elapsed().as_millis() as u64,
        "feed parsed"
    );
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

/// Strip HTML markup, decode HTML entities, normalize whitespace, and truncate cleanly.
pub fn clean_text(raw: &str, max_chars: usize) -> String {
    let stripped = strip_html_tags(raw);
    let decoded = decode_html_entities(&stripped);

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

/// Standard HTML5 and legacy HTML element names, kept strictly sorted for binary search.
const KNOWN_HTML_TAGS: &[&str] = &[
    "a",
    "abbr",
    "acronym",
    "address",
    "applet",
    "area",
    "article",
    "aside",
    "audio",
    "b",
    "base",
    "basefont",
    "bdi",
    "bdo",
    "bgsound",
    "big",
    "blink",
    "blockquote",
    "body",
    "br",
    "button",
    "canvas",
    "caption",
    "center",
    "cite",
    "code",
    "col",
    "colgroup",
    "data",
    "datalist",
    "dd",
    "del",
    "details",
    "dfn",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "em",
    "embed",
    "fieldset",
    "figcaption",
    "figure",
    "font",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hgroup",
    "hr",
    "html",
    "i",
    "iframe",
    "img",
    "input",
    "ins",
    "kbd",
    "label",
    "legend",
    "li",
    "link",
    "main",
    "map",
    "mark",
    "marquee",
    "math",
    "menu",
    "menuitem",
    "meta",
    "meter",
    "nav",
    "nobr",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "ol",
    "optgroup",
    "option",
    "output",
    "p",
    "param",
    "picture",
    "plaintext",
    "portal",
    "pre",
    "progress",
    "q",
    "rb",
    "rp",
    "rt",
    "rtc",
    "ruby",
    "s",
    "samp",
    "script",
    "search",
    "section",
    "select",
    "slot",
    "small",
    "source",
    "span",
    "strike",
    "strong",
    "style",
    "sub",
    "summary",
    "sup",
    "svg",
    "table",
    "tbody",
    "td",
    "template",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "time",
    "title",
    "tr",
    "track",
    "tt",
    "u",
    "ul",
    "var",
    "video",
    "wbr",
    "xmp",
];

/// Inline phrasing HTML elements that should NOT insert extra spaces when stripped,
/// keeping syntax-highlighted code tokens and punctuation intact. Strictly sorted.
const INLINE_HTML_TAGS: &[&str] = &[
    "a", "abbr", "acronym", "b", "bdi", "bdo", "big", "cite", "code", "data", "del", "dfn", "em",
    "font", "i", "ins", "kbd", "label", "mark", "nobr", "q", "rb", "rp", "rt", "rtc", "ruby", "s",
    "samp", "small", "span", "strike", "strong", "sub", "sup", "time", "tt", "u", "var", "wbr",
];

fn lookup_ascii_lowercase(table: &[&str], tag: &str) -> bool {
    if tag.is_empty() || tag.len() > 16 || !tag.is_ascii() {
        return false;
    }
    let mut buf = [0u8; 16];
    for (dst, &src) in buf.iter_mut().zip(tag.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..tag.len()]).unwrap_or("");
    table.binary_search(&lower).is_ok()
}

fn is_known_html_tag(tag: &str) -> bool {
    lookup_ascii_lowercase(KNOWN_HTML_TAGS, tag)
}

fn is_inline_html_tag(tag: &str) -> bool {
    lookup_ascii_lowercase(INLINE_HTML_TAGS, tag)
}

struct ParsedTag<'a> {
    consumed: usize,
    name: &'a str,
    is_closing: bool,
    is_self_closing: bool,
}

fn parse_html_tag(rest: &str) -> Option<ParsedTag<'_>> {
    let bytes = rest.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }

    let (is_closing, name_start) = if bytes.get(1) == Some(&b'/') {
        (true, 2)
    } else {
        (false, 1)
    };

    if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }

    let mut name_end = name_start + 1;
    while bytes.get(name_end).is_some_and(u8::is_ascii_alphanumeric) {
        name_end += 1;
    }

    let name = &rest[name_start..name_end];
    if !is_known_html_tag(name) {
        return None;
    }

    // Truncated tag cut off right after the tag name at EOF (e.g. `</p`, `<div`).
    let Some(&next_byte) = bytes.get(name_end) else {
        return Some(ParsedTag {
            consumed: bytes.len(),
            name,
            is_closing,
            is_self_closing: false,
        });
    };

    if is_closing {
        if !(next_byte == b'>' || next_byte.is_ascii_whitespace()) {
            return None;
        }
        let mut pos = name_end;
        while pos < bytes.len() {
            match bytes[pos] {
                b'>' => {
                    return Some(ParsedTag {
                        consumed: pos + 1,
                        name,
                        is_closing: true,
                        is_self_closing: false,
                    });
                }
                b if b.is_ascii_whitespace() => pos += 1,
                _ => return None,
            }
        }
        // Truncated closing tag with trailing whitespace at EOF (e.g. `</p   `).
        return Some(ParsedTag {
            consumed: bytes.len(),
            name,
            is_closing: true,
            is_self_closing: false,
        });
    }

    if !(next_byte == b'>' || next_byte == b'/' || next_byte.is_ascii_whitespace()) {
        return None;
    }

    let mut pos = name_end;
    let mut quote: Option<u8> = None;
    while pos < bytes.len() {
        let b = bytes[pos];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'<' => return None,
                b'>' => {
                    let is_self_closing = rest[name_end..pos].trim_end().ends_with('/');
                    return Some(ParsedTag {
                        consumed: pos + 1,
                        name,
                        is_closing: false,
                        is_self_closing,
                    });
                }
                _ => {}
            },
        }
        pos += 1;
    }

    // Truncated opening tag running to EOF without a closing `>` (and without an unquoted `<`),
    // e.g. `<a href="https://podcastindex.social/@`.
    Some(ParsedTag {
        consumed: bytes.len(),
        name,
        is_closing: false,
        is_self_closing: false,
    })
}

fn find_closing_tag_end(rest: &str, tag_name: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let needle_len = tag_name.len();
    let mut pos = 0;
    while pos + 2 + needle_len < bytes.len() {
        if bytes[pos] == b'<'
            && bytes[pos + 1] == b'/'
            && rest
                .get(pos + 2..pos + 2 + needle_len)
                .is_some_and(|s| s.eq_ignore_ascii_case(tag_name))
        {
            let mut end = pos + 2 + needle_len;
            while end < bytes.len() && bytes[end].is_ascii_whitespace() {
                end += 1;
            }
            if bytes.get(end) == Some(&b'>') {
                return Some(end + 1);
            }
        }
        pos += 1;
    }
    None
}

fn strip_html_tags(input: &str) -> String {
    if !input.contains('<') {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < input.len() {
        let rest = &input[i..];
        let Some(next_lt) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        if next_lt > 0 {
            out.push_str(&rest[..next_lt]);
            i += next_lt;
            continue;
        }

        // HTML comments: <!-- ... -->
        if let Some(after_comment) = rest.strip_prefix("<!--") {
            if let Some(rel_end) = after_comment.find("-->") {
                i += 4 + rel_end + 3;
            } else {
                break;
            }
            continue;
        }

        // DOCTYPE declarations: <!DOCTYPE ...>
        if rest.len() >= 9
            && rest.is_char_boundary(9)
            && rest[..9].eq_ignore_ascii_case("<!doctype")
            && rest
                .as_bytes()
                .get(9)
                .is_none_or(|b| *b == b'>' || b.is_ascii_whitespace())
        {
            if let Some(rel_end) = rest[9..].find('>') {
                i += 9 + rel_end + 1;
            } else {
                break;
            }
            continue;
        }

        // Recognized HTML tags
        if let Some(tag) = parse_html_tag(rest) {
            if !tag.is_closing
                && !tag.is_self_closing
                && (tag.name.eq_ignore_ascii_case("script")
                    || tag.name.eq_ignore_ascii_case("style"))
            {
                let after_open = &rest[tag.consumed..];
                if let Some(close_end) = find_closing_tag_end(after_open, tag.name) {
                    i += tag.consumed + close_end;
                } else {
                    i = input.len();
                }
                out.push(' ');
                continue;
            }

            i += tag.consumed;
            if !is_inline_html_tag(tag.name) {
                out.push(' ');
            }
            continue;
        }

        // Not a valid HTML tag (e.g. `<span><</span>`, `Option<u32>`, `a < b`): preserve `<`.
        out.push('<');
        i += 1;
    }

    out
}

/// Single-pass HTML entity decoder supporting decimal/hex numeric character references
/// and common HTML named entities. Never double-decodes (e.g. `&amp;rsquo;` -> `&rsquo;`).
fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &input[i..];
        let Some(next_amp) = rest.find('&') else {
            out.push_str(rest);
            break;
        };
        if next_amp > 0 {
            out.push_str(&rest[..next_amp]);
            i += next_amp;
            continue;
        }

        // Search for closing `;` within max entity length (32 bytes), aborting on `&`, `<`, or whitespace.
        let search_limit = (i + 34).min(bytes.len());
        let mut semi_pos = None;
        for (idx, &b) in bytes[i + 1..search_limit].iter().enumerate() {
            if b == b';' {
                semi_pos = Some(i + 1 + idx);
                break;
            }
            if b == b'&' || b == b'<' || b.is_ascii_whitespace() {
                break;
            }
        }

        if let Some(end) = semi_pos {
            let entity = &input[i + 1..end];
            if let Some(decoded) = decode_numeric_entity(entity) {
                out.push(decoded);
                i = end + 1;
                continue;
            }
            if let Some(decoded) = decode_named_entity(entity) {
                out.push_str(decoded);
                i = end + 1;
                continue;
            }
        }

        out.push('&');
        i += 1;
    }

    out
}

fn decode_numeric_entity(entity: &str) -> Option<char> {
    let num = entity.strip_prefix('#')?;
    let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(hex, 16).ok()?
    } else {
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        num.parse::<u32>().ok()?
    };

    if code == 0 {
        return None;
    }

    // Map HTML5 Windows-1252 C1 numeric references (0x80..=0x9F) commonly found in legacy RSS feeds.
    if let Some(cp1252) = map_cp1252_control(code) {
        return Some(cp1252);
    }

    char::from_u32(code)
}

fn map_cp1252_control(code: u32) -> Option<char> {
    match code {
        0x80 => Some('\u{20AC}'), // €
        0x82 => Some('\u{201A}'), // ‚
        0x83 => Some('\u{0192}'), // ƒ
        0x84 => Some('\u{201E}'), // „
        0x85 => Some('\u{2026}'), // …
        0x86 => Some('\u{2020}'), // †
        0x87 => Some('\u{2021}'), // ‡
        0x88 => Some('\u{02C6}'), // ˆ
        0x89 => Some('\u{2030}'), // ‰
        0x8A => Some('\u{0160}'), // Š
        0x8B => Some('\u{2039}'), // ‹
        0x8C => Some('\u{0152}'), // Œ
        0x8E => Some('\u{017D}'), // Ž
        0x91 => Some('\u{2018}'), // ‘
        0x92 => Some('\u{2019}'), // ’
        0x93 => Some('\u{201C}'), // “
        0x94 => Some('\u{201D}'), // ”
        0x95 => Some('\u{2022}'), // •
        0x96 => Some('\u{2013}'), // –
        0x97 => Some('\u{2014}'), // —
        0x98 => Some('\u{02DC}'), // ˜
        0x99 => Some('\u{2122}'), // ™
        0x9A => Some('\u{0161}'), // š
        0x9B => Some('\u{203A}'), // ›
        0x9C => Some('\u{0153}'), // œ
        0x9E => Some('\u{017E}'), // ž
        0x9F => Some('\u{0178}'), // Ÿ
        _ => None,
    }
}

fn decode_named_entity(name: &str) -> Option<&'static str> {
    match name {
        // Core XML / HTML entities
        "amp" | "AMP" => Some("&"),
        "lt" | "LT" => Some("<"),
        "gt" | "GT" => Some(">"),
        "quot" | "QUOT" => Some("\""),
        "apos" => Some("'"),
        "nbsp" | "NonBreakingSpace" => Some(" "),

        // Typographic quotes, dashes, punctuation, and spaces
        "lsquo" | "OpenCurlyQuote" => Some("\u{2018}"),
        "rsquo" | "rsquor" | "CloseCurlyQuote" => Some("\u{2019}"),
        "sbquo" => Some("\u{201A}"),
        "ldquo" | "OpenCurlyDoubleQuote" => Some("\u{201C}"),
        "rdquo" | "rdquor" | "CloseCurlyDoubleQuote" => Some("\u{201D}"),
        "bdquo" => Some("\u{201E}"),
        "lsaquo" => Some("\u{2039}"),
        "rsaquo" => Some("\u{203A}"),
        "laquo" => Some("\u{00AB}"),
        "raquo" => Some("\u{00BB}"),
        "ndash" => Some("\u{2013}"),
        "mdash" => Some("\u{2014}"),
        "horbar" => Some("\u{2015}"),
        "hellip" | "mldr" => Some("\u{2026}"),
        "bull" | "bullet" => Some("\u{2022}"),
        "middot" | "centerdot" => Some("\u{00B7}"),
        "dagger" => Some("\u{2020}"),
        "Dagger" => Some("\u{2021}"),
        "permil" => Some("\u{2030}"),
        "prime" => Some("\u{2032}"),
        "Prime" => Some("\u{2033}"),
        "oline" => Some("\u{203E}"),
        "frasl" => Some("\u{2044}"),
        "ensp" => Some("\u{2002}"),
        "emsp" => Some("\u{2003}"),
        "thinsp" => Some("\u{2009}"),
        "hairsp" => Some("\u{200A}"),
        "shy" => Some("\u{00AD}"),
        "zwnj" => Some("\u{200C}"),
        "zwj" => Some("\u{200D}"),
        "lrm" => Some("\u{200E}"),
        "rlm" => Some("\u{200F}"),
        "iexcl" => Some("\u{00A1}"),
        "iquest" => Some("\u{00BF}"),
        "sect" => Some("\u{00A7}"),
        "para" => Some("\u{00B6}"),
        "brvbar" => Some("\u{00A6}"),
        "macr" => Some("\u{00AF}"),
        "acute" => Some("\u{00B4}"),
        "cedil" => Some("\u{00B8}"),
        "uml" | "die" => Some("\u{00A8}"),
        "circ" => Some("\u{02C6}"),
        "tilde" => Some("\u{02DC}"),
        "ordf" => Some("\u{00AA}"),
        "ordm" => Some("\u{00BA}"),
        "sup1" => Some("\u{00B9}"),
        "sup2" => Some("\u{00B2}"),
        "sup3" => Some("\u{00B3}"),
        "frac14" => Some("\u{00BC}"),
        "frac12" => Some("\u{00BD}"),
        "frac34" => Some("\u{00BE}"),
        "deg" => Some("\u{00B0}"),
        "micro" => Some("\u{00B5}"),

        // Legal & currency
        "copy" | "COPY" => Some("\u{00A9}"),
        "reg" | "REG" => Some("\u{00AE}"),
        "trade" | "TRADE" => Some("\u{2122}"),
        "cent" => Some("\u{00A2}"),
        "pound" => Some("\u{00A3}"),
        "curren" => Some("\u{00A4}"),
        "yen" => Some("\u{00A5}"),
        "euro" => Some("\u{20AC}"),

        // ASCII named entities
        "excl" => Some("!"),
        "num" => Some("#"),
        "dollar" => Some("$"),
        "percnt" => Some("%"),
        "lpar" => Some("("),
        "rpar" => Some(")"),
        "ast" => Some("*"),
        "plus" => Some("+"),
        "comma" => Some(","),
        "period" => Some("."),
        "sol" => Some("/"),
        "colon" => Some(":"),
        "semi" => Some(";"),
        "equals" => Some("="),
        "quest" => Some("?"),
        "commat" => Some("@"),
        "lsqb" => Some("["),
        "bsol" => Some("\\"),
        "rsqb" => Some("]"),
        "Hat" => Some("^"),
        "lowbar" => Some("_"),
        "grave" => Some("`"),
        "lcub" => Some("{"),
        "verbar" => Some("|"),
        "rcub" => Some("}"),
        "NewLine" => Some("\n"),
        "Tab" => Some("\t"),

        // Math, logic, arrows, and symbols
        "plusmn" | "pm" => Some("\u{00B1}"),
        "times" => Some("\u{00D7}"),
        "divide" | "div" => Some("\u{00F7}"),
        "minus" => Some("\u{2212}"),
        "not" => Some("\u{00AC}"),
        "ne" => Some("\u{2260}"),
        "le" => Some("\u{2264}"),
        "ge" => Some("\u{2265}"),
        "equiv" => Some("\u{2261}"),
        "asymp" | "approx" => Some("\u{2248}"),
        "infin" => Some("\u{221E}"),
        "radic" => Some("\u{221A}"),
        "sum" => Some("\u{2211}"),
        "prod" => Some("\u{220F}"),
        "int" => Some("\u{222B}"),
        "part" => Some("\u{2202}"),
        "nabla" => Some("\u{2207}"),
        "forall" => Some("\u{2200}"),
        "exist" => Some("\u{2203}"),
        "empty" => Some("\u{2205}"),
        "isin" => Some("\u{2208}"),
        "notin" => Some("\u{2209}"),
        "ni" => Some("\u{220B}"),
        "sub" => Some("\u{2282}"),
        "sup" => Some("\u{2283}"),
        "sube" => Some("\u{2286}"),
        "supe" => Some("\u{2287}"),
        "cap" => Some("\u{2229}"),
        "cup" => Some("\u{222A}"),
        "and" => Some("\u{2227}"),
        "or" => Some("\u{2228}"),
        "oplus" => Some("\u{2295}"),
        "otimes" => Some("\u{2297}"),
        "perp" => Some("\u{22A5}"),
        "sdot" => Some("\u{22C5}"),
        "larr" => Some("\u{2190}"),
        "uarr" => Some("\u{2191}"),
        "rarr" => Some("\u{2192}"),
        "darr" => Some("\u{2193}"),
        "harr" => Some("\u{2194}"),
        "lArr" => Some("\u{21D0}"),
        "uArr" => Some("\u{21D1}"),
        "rArr" => Some("\u{21D2}"),
        "dArr" => Some("\u{21D3}"),
        "hArr" => Some("\u{21D4}"),
        "crarr" => Some("\u{21B5}"),
        "spades" => Some("\u{2660}"),
        "clubs" => Some("\u{2663}"),
        "hearts" => Some("\u{2665}"),
        "diams" => Some("\u{2666}"),
        "loz" => Some("\u{25CA}"),

        // Greek letters
        "Alpha" => Some("\u{0391}"),
        "Beta" => Some("\u{0392}"),
        "Gamma" => Some("\u{0393}"),
        "Delta" => Some("\u{0394}"),
        "Epsilon" => Some("\u{0395}"),
        "Zeta" => Some("\u{0396}"),
        "Eta" => Some("\u{0397}"),
        "Theta" => Some("\u{0398}"),
        "Iota" => Some("\u{0399}"),
        "Kappa" => Some("\u{039A}"),
        "Lambda" => Some("\u{039B}"),
        "Mu" => Some("\u{039C}"),
        "Nu" => Some("\u{039D}"),
        "Xi" => Some("\u{039E}"),
        "Omicron" => Some("\u{039F}"),
        "Pi" => Some("\u{03A0}"),
        "Rho" => Some("\u{03A1}"),
        "Sigma" => Some("\u{03A3}"),
        "Tau" => Some("\u{03A4}"),
        "Upsilon" => Some("\u{03A5}"),
        "Phi" => Some("\u{03A6}"),
        "Chi" => Some("\u{03A7}"),
        "Psi" => Some("\u{03A8}"),
        "Omega" => Some("\u{03A9}"),
        "alpha" => Some("\u{03B1}"),
        "beta" => Some("\u{03B2}"),
        "gamma" => Some("\u{03B3}"),
        "delta" => Some("\u{03B4}"),
        "epsilon" => Some("\u{03B5}"),
        "zeta" => Some("\u{03B6}"),
        "eta" => Some("\u{03B7}"),
        "theta" => Some("\u{03B8}"),
        "iota" => Some("\u{03B9}"),
        "kappa" => Some("\u{03BA}"),
        "lambda" => Some("\u{03BB}"),
        "mu" => Some("\u{03BC}"),
        "nu" => Some("\u{03BD}"),
        "xi" => Some("\u{03BE}"),
        "omicron" => Some("\u{03BF}"),
        "pi" => Some("\u{03C0}"),
        "rho" => Some("\u{03C1}"),
        "sigmaf" => Some("\u{03C2}"),
        "sigma" => Some("\u{03C3}"),
        "tau" => Some("\u{03C4}"),
        "upsilon" => Some("\u{03C5}"),
        "phi" => Some("\u{03C6}"),
        "chi" => Some("\u{03C7}"),
        "psi" => Some("\u{03C8}"),
        "omega" => Some("\u{03C9}"),

        // Latin-1 & Latin Extended accented letters
        "Agrave" => Some("\u{00C0}"),
        "Aacute" => Some("\u{00C1}"),
        "Acirc" => Some("\u{00C2}"),
        "Atilde" => Some("\u{00C3}"),
        "Auml" => Some("\u{00C4}"),
        "Aring" => Some("\u{00C5}"),
        "AElig" => Some("\u{00C6}"),
        "Ccedil" => Some("\u{00C7}"),
        "Egrave" => Some("\u{00C8}"),
        "Eacute" => Some("\u{00C9}"),
        "Ecirc" => Some("\u{00CA}"),
        "Euml" => Some("\u{00CB}"),
        "Igrave" => Some("\u{00CC}"),
        "Iacute" => Some("\u{00CD}"),
        "Icirc" => Some("\u{00CE}"),
        "Iuml" => Some("\u{00CF}"),
        "ETH" => Some("\u{00D0}"),
        "Ntilde" => Some("\u{00D1}"),
        "Ograve" => Some("\u{00D2}"),
        "Oacute" => Some("\u{00D3}"),
        "Ocirc" => Some("\u{00D4}"),
        "Otilde" => Some("\u{00D5}"),
        "Ouml" => Some("\u{00D6}"),
        "Oslash" => Some("\u{00D8}"),
        "Ugrave" => Some("\u{00D9}"),
        "Uacute" => Some("\u{00DA}"),
        "Ucirc" => Some("\u{00DB}"),
        "Uuml" => Some("\u{00DC}"),
        "Yacute" => Some("\u{00DD}"),
        "THORN" => Some("\u{00DE}"),
        "szlig" => Some("\u{00DF}"),
        "agrave" => Some("\u{00E0}"),
        "aacute" => Some("\u{00E1}"),
        "acirc" => Some("\u{00E2}"),
        "atilde" => Some("\u{00E3}"),
        "auml" => Some("\u{00E4}"),
        "aring" => Some("\u{00E5}"),
        "aelig" => Some("\u{00E6}"),
        "ccedil" => Some("\u{00E7}"),
        "egrave" => Some("\u{00E8}"),
        "eacute" => Some("\u{00E9}"),
        "ecirc" => Some("\u{00EA}"),
        "euml" => Some("\u{00EB}"),
        "igrave" => Some("\u{00EC}"),
        "iacute" => Some("\u{00ED}"),
        "icirc" => Some("\u{00EE}"),
        "iuml" => Some("\u{00EF}"),
        "eth" => Some("\u{00F0}"),
        "ntilde" => Some("\u{00F1}"),
        "ograve" => Some("\u{00F2}"),
        "oacute" => Some("\u{00F3}"),
        "ocirc" => Some("\u{00F4}"),
        "otilde" => Some("\u{00F5}"),
        "ouml" => Some("\u{00F6}"),
        "oslash" => Some("\u{00F8}"),
        "ugrave" => Some("\u{00F9}"),
        "uacute" => Some("\u{00FA}"),
        "ucirc" => Some("\u{00FB}"),
        "uuml" => Some("\u{00FC}"),
        "yacute" => Some("\u{00FD}"),
        "thorn" => Some("\u{00FE}"),
        "yuml" => Some("\u{00FF}"),
        "OElig" => Some("\u{0152}"),
        "oelig" => Some("\u{0153}"),
        "Scaron" => Some("\u{0160}"),
        "scaron" => Some("\u{0161}"),
        "Yuml" => Some("\u{0178}"),
        "fnof" => Some("\u{0192}"),

        _ => None,
    }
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

    #[test]
    fn decodes_html_named_and_numeric_entities_single_pass() {
        // Typographic and standard named entities
        assert_eq!(
            clean_text(
                "It&rsquo;s &lsquo;fine&rsquo; &mdash; &ldquo;quoted&rdquo; &ndash; wait&hellip; &copy;2026 Acme&trade; &reg; A&nbsp;B &amp; &lt;tag&gt; &quot;hi&quot; &apos;ok&apos;",
                500
            ),
            "It\u{2019}s \u{2018}fine\u{2019} \u{2014} \u{201c}quoted\u{201d} \u{2013} wait\u{2026} \u{00a9}2026 Acme\u{2122} \u{00ae} A B & <tag> \"hi\" 'ok'"
        );

        // Decimal and hex numeric character references (lowercase and uppercase X)
        assert_eq!(
            clean_text(
                "It&#8217;s &#x2019; &#X2019; &#8212; &#x2014; &#39; &#x27;",
                500
            ),
            "It\u{2019}s \u{2019} \u{2019} \u{2014} \u{2014} ' '"
        );

        // Invalid / out-of-range numeric refs and unknown entities left intact without panicking
        assert_eq!(
            clean_text(
                "bad: &#999999999; &#x110000; &#xD800; &#; &#x; &#abc; &notanentity; &amp",
                500
            ),
            "bad: &#999999999; &#x110000; &#xD800; &#; &#x; &#abc; &notanentity; &amp"
        );

        // Single-pass decoding: never double-decode
        assert_eq!(
            clean_text("&amp;rsquo; &amp;lt; &amp;#8217;", 500),
            "&rsquo; &lt; &#8217;"
        );

        // End-to-end via parse_feed: JSON Feed content_html
        let json_feed = r#"{
          "version": "https://jsonfeed.org/version/1.1",
          "title": "Typo &mdash; Blog",
          "items": [
            {
              "id": "ent-1",
              "title": "Rust&rsquo;s &ldquo;Zero-Cost&rdquo; Future&#8230;",
              "content_html": "<p>Don&rsquo;t panic &mdash; use <code>Result&#x3C;T, E&#x3E;</code> &copy; 2026 &amp;rsquo;.</p>"
            }
          ]
        }"#;
        let parsed_json = parse_feed(json_feed.as_bytes()).unwrap();
        assert_eq!(parsed_json.title.as_deref(), Some("Typo \u{2014} Blog"));
        assert_eq!(
            parsed_json.items[0].title,
            "Rust\u{2019}s \u{201c}Zero-Cost\u{201d} Future\u{2026}"
        );
        assert_eq!(
            parsed_json.items[0].content_text.as_deref(),
            Some("Don\u{2019}t panic \u{2014} use Result<T, E> \u{00a9} 2026 &rsquo;.")
        );

        // End-to-end via parse_feed: RSS with CDATA entities
        let rss_feed = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0">
          <channel>
            <title>Dev Notes</title>
            <item>
              <guid>rss-ent-1</guid>
              <title><![CDATA[What&#8217;s New &ndash; Edition 2026]]></title>
              <description><![CDATA[<p>Read &ldquo;more&rdquo;&hellip; &amp;mdash;</p>]]></description>
            </item>
          </channel>
        </rss>"#;
        let parsed_rss = parse_feed(rss_feed.as_bytes()).unwrap();
        assert_eq!(
            parsed_rss.items[0].title,
            "What\u{2019}s New \u{2013} Edition 2026"
        );
        assert_eq!(
            parsed_rss.items[0].summary.as_deref(),
            Some("Read \u{201c}more\u{201d}\u{2026} &mdash;")
        );
    }

    #[test]
    fn preserves_angle_brackets_in_code_while_stripping_real_html() {
        // Syntax-highlighted HTML with literal `<` inside `<span><</span>`
        let highlighted_literal = "<pre><code><span>fn</span> <span>mrrrow</span>(<span>option</span>: <span>Option</span><span><</span><span>u32</span><span>></span>)</code></pre>";
        assert_eq!(
            clean_text(highlighted_literal, 500),
            "fn mrrrow(option: Option<u32>)"
        );

        // Syntax-highlighted HTML with escaped `&lt;` / `&gt;`
        let highlighted_escaped =
            "<code><span>Option</span><span>&lt;</span><span>u32</span><span>&gt;</span></code>";
        assert_eq!(clean_text(highlighted_escaped, 500), "Option<u32>");

        // Raw generics and comparisons in plain text
        assert_eq!(
            clean_text("fn infallible_unwrap<T>(res: Result<T, !>) -> T", 500),
            "fn infallible_unwrap<T>(res: Result<T, !>) -> T"
        );
        assert_eq!(clean_text("if a < b && c > d", 500), "if a < b && c > d");

        // Real HTML tags, comments, doctype, and script/style blocks stripped cleanly
        let real_html = concat!(
            "<!DOCTYPE html>",
            "<!-- secret comment -->",
            "<style>body { color: red; }</style>",
            "<STYLE>.hidden{display:none}</STYLE>",
            "<script>alert(1)</script>",
            "<SCRIPT type=\"text/javascript\">console.log('x')</SCRIPT>",
            "<div class=\"x\"><p>Hello <em>world</em>!<br/>Visit <a href=\"https://example.com\">link</a>.</p></div>"
        );
        assert_eq!(clean_text(real_html, 500), "Hello world! Visit link.");
    }

    #[test]
    fn html_tag_tables_are_sorted_and_edge_cases_do_not_panic() {
        assert!(KNOWN_HTML_TAGS.windows(2).all(|w| w[0] < w[1]));
        assert!(INLINE_HTML_TAGS.windows(2).all(|w| w[0] < w[1]));
        assert!(INLINE_HTML_TAGS
            .iter()
            .all(|t| KNOWN_HTML_TAGS.binary_search(t).is_ok()));

        // Quoted `>` inside attribute value, consecutive ampersands, CP1252 numeric entities, UTF-8 in script
        assert_eq!(
            clean_text(
                r#"<a title="a > b" href="https://example.com">link</a> &&amp; &#146; &#151; <script>const s = "日本語";</script>end"#,
                500
            ),
            "link && \u{2019} \u{2014} end"
        );

        // Unclosed `<` at EOF and unclosed comment do not panic
        assert_eq!(clean_text("x <", 500), "x <");
        assert_eq!(clean_text("visible<!-- unclosed comment", 500), "visible");
        assert_eq!(clean_text("visible<script>unclosed script", 500), "visible");
    }

    #[test]
    fn strips_truncated_trailing_html_tags_at_eof_while_preserving_non_html() {
        // Truncated opening tag with attribute at EOF
        assert_eq!(
            clean_text(r#"Will they?" <a href="https://podcastindex.social/@"#, 500),
            "Will they?\""
        );

        // Truncated anchor tag inside list item (real PodcastIndex 3000-char cutoff)
        assert_eq!(
            clean_text(r#"<li>Jeff May</li><li><a href="https://www.jendr"#, 500),
            "Jeff May"
        );

        // Truncated closing tag at EOF
        assert_eq!(clean_text("<p>Hello world</p", 500), "Hello world");
        assert_eq!(clean_text("<p>Hello world</p   ", 500), "Hello world");

        // Truncated opening tag with attribute/whitespace/self-closing slash at EOF
        assert_eq!(clean_text("<p>Hello <span class=\"foo", 500), "Hello");
        assert_eq!(
            clean_text(r#"End <img src="https://example.com/pic"#, 500),
            "End"
        );
        assert_eq!(
            clean_text(r#"<p>Hello <a href="https://example.com""#, 500),
            "Hello"
        );
        assert_eq!(clean_text("<p>Hello <br/", 500), "Hello");
        assert_eq!(clean_text("<p>Hello <div", 500), "Hello");
        assert_eq!(clean_text(r#"<p>Hello <a title="1 < 2"#, 500), "Hello");
        assert_eq!(
            clean_text(r#"Visible <script src="https://example.com/a"#, 500),
            "Visible"
        );

        // Preserve non-HTML `<` at EOF, unclosed generics, and comparisons
        assert_eq!(clean_text("x <", 500), "x <");
        assert_eq!(clean_text("Option<u32", 500), "Option<u32");
        assert_eq!(clean_text("a < b", 500), "a < b");
        assert_eq!(
            clean_text("fn foo<T>(x: Option<u32>)", 500),
            "fn foo<T>(x: Option<u32>)"
        );
        assert_eq!(clean_text("if a<b && c < d", 500), "if a<b && c < d");
    }
}
