//! RSS 2.0 and Atom feed parsing.
//!
//! Feeds are the fastest way to discover new content on a site — a fresh
//! blog post or news article often shows up in the feed within minutes,
//! long before it would be picked up by a stale `sitemap.xml` or found by
//! following links from the homepage. This module extracts item/entry
//! links (and titles) from either format; malformed feed XML degrades to
//! an empty result rather than erroring, since a broken feed on one site
//! shouldn't abort a crawl.

use quick_xml::events::Event;
use quick_xml::reader::Reader;

/// One item/entry discovered in a feed.
#[derive(Debug, Clone, PartialEq)]
pub struct FeedItem {
    /// The item's/entry's link URL (may be relative; resolve against the
    /// feed's own URL before enqueueing).
    pub url: String,
    /// The item's/entry's title, if present.
    pub title: String,
    /// The item's/entry's description, possibly HTML; empty if there is none.
    pub summary: String,
    /// When the item was published, in UNIX seconds.
    pub published: Option<i64>,
}

/// The result of parsing a feed document.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedFeed {
    /// Items/entries found, in document order (typically newest-first for
    /// most feeds, but that's a convention, not something this parser
    /// enforces).
    pub items: Vec<FeedItem>,
}

/// Which element we're currently inside, for purposes of routing text
/// content (RSS `<item>` vs Atom `<entry>` both have a `<title>` child,
/// but so does the feed's own `<channel>`/`<feed>` root — we only want
/// per-item titles).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Scope {
    Root,
    Item,
}

/// The parts of an item that are collected as text.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Part {
    Title,
    Summary,
    Date,
}

/// Parses `xml` as either an RSS 2.0 or Atom feed, auto-detecting which
/// based on the elements actually present (`<item>` for RSS, `<entry>`
/// for Atom) rather than requiring a specific root tag, since some feeds
/// omit or vary the XML namespace declarations that would otherwise be
/// the reliable signal.
pub fn parse(xml: &str) -> ParsedFeed {
    let mut reader = Reader::from_str(xml);
    reader.trim_text(true);

    let mut items = Vec::new();
    let mut scope = Scope::Root;
    let mut part: Option<Part> = None;
    // RSS's <link> is a bare element whose *text content* is the URL
    // (`<link>https://...</link>`); Atom's is a self-closing element with
    // an `href` attribute (`<link href="..."/>`). This flag is set when
    // we've entered a `<link>` that had no `href` attribute, so the
    // following Text event (RSS-style) is known to be a URL rather than
    // some other text we should ignore.
    let mut awaiting_rss_link_text = false;
    let mut current_url: Option<String> = None;
    let mut current_title = String::new();
    let mut current_summary = String::new();
    let mut current_date = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name(&e.name().as_ref().to_vec());
                match name.as_str() {
                    "item" | "entry" => {
                        scope = Scope::Item;
                        current_url = None;
                        current_title.clear();
                        current_summary.clear();
                        current_date.clear();
                    }
                    // <media:title> and the like describe a picture.
                    _ if e.name().as_ref().starts_with(b"media:") => {}
                    "title" if scope == Scope::Item => part = Some(Part::Title),
                    "description" | "summary" if scope == Scope::Item => part = Some(Part::Summary),
                    "pubdate" | "published" | "date" | "updated" if scope == Scope::Item && current_date.is_empty() => {
                        part = Some(Part::Date)
                    }
                    "link" if scope == Scope::Item => {
                        if let Some(href) = atom_style_href(&e) {
                            if current_url.is_none() {
                                current_url = Some(href);
                            }
                        } else {
                            // No href attribute: this is RSS's bare
                            // <link>text</link> form.
                            awaiting_rss_link_text = true;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                // Atom's <link .../> is usually a self-closing (empty)
                // element rather than Start+End, so it must be handled
                // here too, not just in the Start branch.
                let name = local_name(&e.name().as_ref().to_vec());
                if name == "link" && scope == Scope::Item {
                    if let Some(href) = atom_style_href(&e) {
                        if current_url.is_none() {
                            current_url = Some(href);
                        }
                    }
                }
            }
            Ok(event @ (Event::Text(_) | Event::CData(_))) => {
                let text = match &event {
                    // HTML's entities, such as &nbsp;, are not known to XML;
                    // the text is then taken as it is.
                    Event::Text(t) => {
                        t.unescape().map_or_else(|_| String::from_utf8_lossy(t).into_owned(), |text| text.into_owned())
                    }
                    Event::CData(t) => String::from_utf8_lossy(t).into_owned(),
                    _ => unreachable!("only text events get here"),
                };
                let text = text.trim();
                match part {
                    Some(Part::Title) => current_title.push_str(text),
                    Some(Part::Summary) => current_summary.push_str(text),
                    Some(Part::Date) => current_date.push_str(text),
                    None if awaiting_rss_link_text && current_url.is_none() && !text.is_empty() => {
                        current_url = Some(text.to_string());
                    }
                    None => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = local_name(&e.name().as_ref().to_vec());
                match name.as_str() {
                    "title" | "description" | "summary" | "pubdate" | "published" | "date" | "updated" => part = None,
                    "link" => awaiting_rss_link_text = false,
                    "item" | "entry" => {
                        if let Some(url) = current_url.take() {
                            items.push(FeedItem {
                                url,
                                title: current_title.clone(),
                                summary: current_summary.clone(),
                                published: parse_date(&current_date),
                            });
                        }
                        scope = Scope::Root;
                        current_title.clear();
                        awaiting_rss_link_text = false;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    ParsedFeed { items }
}

/// Reads the dates of RSS ("Mon, 01 Jan 2024 00:00:00 GMT") and Atom
/// ("2024-01-01T00:00:00Z").
fn parse_date(text: &str) -> Option<i64> {
    // Not among the zone names of the standard, but common.
    let text = text.trim().replace(" IST", " +0530");
    chrono::DateTime::parse_from_rfc2822(&text)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(&text))
        .ok()
        .map(|date| date.timestamp())
}

/// Extracts `href` from an Atom-style `<link href="..." rel="...">`
/// element, but only if `rel` is `"alternate"` or unspecified (which
/// defaults to `"alternate"` per the Atom spec) — this avoids picking up
/// `rel="self"` (the feed's own URL) or `rel="enclosure"` (an attached
/// media file) instead of the actual article link.
fn atom_style_href(e: &quick_xml::events::BytesStart) -> Option<String> {
    let mut href = None;
    let mut rel = None;
    for attr in e.attributes().flatten() {
        match attr.key.as_ref() {
            b"href" => href = attr.unescape_value().ok().map(|v| v.into_owned()),
            b"rel" => rel = attr.unescape_value().ok().map(|v| v.into_owned()),
            _ => {}
        }
    }
    let is_alternate = rel.as_deref().map(|r| r == "alternate").unwrap_or(true);
    if is_alternate {
        href
    } else {
        None
    }
}

fn local_name(qname: &[u8]) -> String {
    let s = String::from_utf8_lossy(qname);
    s.rsplit(':').next().unwrap_or(&s).to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSS_SAMPLE: &str = r#"<?xml version="1.0"?>
<rss version="2.0">
<channel>
  <title>Example Blog</title>
  <link>https://example.com/</link>
  <item>
    <title>First Post</title>
    <link>https://example.com/posts/first</link>
    <pubDate>Mon, 01 Jan 2024 00:00:00 GMT</pubDate>
  </item>
  <item>
    <title>Second Post</title>
    <link>https://example.com/posts/second</link>
  </item>
</channel>
</rss>"#;

    const ATOM_SAMPLE: &str = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Example Blog</title>
  <entry>
    <title>Atom Entry One</title>
    <link rel="self" href="https://example.com/feed/atom-one"/>
    <link rel="alternate" href="https://example.com/posts/atom-one"/>
  </entry>
  <entry>
    <title>Atom Entry Two</title>
    <link href="https://example.com/posts/atom-two"/>
  </entry>
</feed>"#;

    #[test]
    fn parses_rss_items() {
        let feed = parse(RSS_SAMPLE);
        assert_eq!(feed.items.len(), 2);
        assert_eq!(feed.items[0].title, "First Post");
        assert_eq!(feed.items[0].url, "https://example.com/posts/first");
        assert_eq!(feed.items[1].url, "https://example.com/posts/second");
    }

    #[test]
    fn parses_atom_entries_preferring_alternate_link() {
        let feed = parse(ATOM_SAMPLE);
        assert_eq!(feed.items.len(), 2);
        assert_eq!(feed.items[0].title, "Atom Entry One");
        // Must pick the rel="alternate" link, not the rel="self" one.
        assert_eq!(feed.items[0].url, "https://example.com/posts/atom-one");
        // No rel attribute defaults to "alternate" per the Atom spec.
        assert_eq!(feed.items[1].url, "https://example.com/posts/atom-two");
    }

    #[test]
    fn reads_summaries_dates_and_cdata() {
        let feed = parse(
            r#"<rss xmlns:media="m"><channel><item><title><![CDATA[Rain & wind]]></title><link>https://a.example/1</link>
            <description>&lt;b&gt;Wet&lt;/b&gt;</description><media:title>A picture</media:title>
            <media:description>Of a cloud</media:description><pubDate>Mon, 01 Jan 2024 05:30:00 IST</pubDate></item></channel></rss>"#,
        );
        let item = &feed.items[0];
        assert_eq!((item.title.as_str(), item.summary.as_str()), ("Rain & wind", "<b>Wet</b>"));
        assert_eq!(item.published, Some(1_704_067_200));
        assert_eq!(parse_date("2024-01-01T00:00:00Z"), Some(1_704_067_200));
        assert_eq!(parse_date("yesterday"), None);
    }

    #[test]
    fn malformed_feed_yields_empty_without_panicking() {
        let feed = parse("<rss><channel><item><title>broken");
        assert!(feed.items.is_empty());
    }

    #[test]
    fn feed_root_title_is_not_treated_as_an_item() {
        let feed = parse(RSS_SAMPLE);
        assert!(!feed.items.iter().any(|i| i.title == "Example Blog"));
    }
}
