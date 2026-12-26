//! HTML content extraction.
//!
//! Raw HTML is mostly noise from a search-indexing point of view: markup,
//! scripts, stylesheets, navigation chrome, and ad slots. This module
//! parses the DOM with `scraper` (a `html5ever`-backed, browser-grade
//! parser) and pulls out just the signal: title, headings, body
//! paragraphs, meta description, image alt text, and outbound links with
//! their anchor text — everything the rest of Nexus needs and nothing it
//! doesn't.

use log::{debug, info};
use scraper::{Html, Node, Selector};

/// A single outbound hyperlink found in a page, before URL resolution.
#[derive(Debug, Clone, PartialEq)]
pub struct RawLink {
    /// The raw `href` attribute value (may be relative).
    pub href: String,
    /// The link's visible text, whitespace-collapsed.
    pub anchor_text: String,
    /// `true` if the link carries `rel="nofollow"`.
    pub nofollow: bool,
}

/// Everything extracted from one HTML document.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExtractedContent {
    /// The `<title>` text, if present.
    pub title: String,
    /// `<meta name="description">` content, if present.
    pub meta_description: String,
    /// `<h1>`-`<h6>` text, in document order.
    pub headings: Vec<String>,
    /// Body paragraphs, list items and other blocks of text, in document
    /// order, with script/style/nav/footer/ad chrome removed.
    pub paragraphs: Vec<String>,
    /// Text beside the main text: picture captions, tables, and blocks that
    /// are nothing but links, such as "see also" lists.
    pub asides: Vec<String>,
    /// The main text in the order of the page, for reading: headings start
    /// with `#`, list entries with `-`, table cells are separated by `|` and
    /// code keeps its lines.
    pub outline: Vec<String>,
    /// `alt` text of every `<img>` with non-empty alt text.
    pub image_alt_texts: Vec<String>,
    /// Outbound `<a href="...">` links found anywhere in the document.
    pub links: Vec<RawLink>,
    /// `<meta name="author">` content, if present.
    pub author: Option<String>,
    /// The canonical URL declared via `<link rel="canonical">`, if any.
    pub canonical_url: Option<String>,
    /// `<html lang="...">` value, if declared.
    pub lang: Option<String>,
    /// RSS/Atom feed URLs declared via
    /// `<link rel="alternate" type="application/rss+xml">` (or `atom+xml`).
    pub feed_urls: Vec<String>,
}

impl ExtractedContent {
    /// The full indexable text of the page, one block per line. This (not
    /// the raw HTML) is what gets tokenized and indexed. Running text comes
    /// before headings and asides, because excerpts prefer what
    /// comes first.
    pub fn indexable_text(&self) -> String {
        let blocks = [&self.paragraphs, &self.headings, &self.asides, &self.image_alt_texts];
        [&self.title, &self.meta_description]
            .into_iter()
            .chain(blocks.into_iter().flatten())
            .map(String::as_str)
            .filter(|block| !block.is_empty())
            .collect::<Vec<_>>()
            .join(" \n ")
    }

    /// The same page for people and programs to read. The title comes first,
    /// and what is not part of the main text last.
    pub fn readable_text(&self) -> String {
        let mut lines = vec![self.title.as_str()];
        let described = self.outline.iter().take(5).any(|line| line.contains(self.meta_description.as_str()));
        if !described {
            lines.push(&self.meta_description);
        }
        lines.extend(self.outline.iter().map(String::as_str));
        let plain = |line: &String| line.trim_start_matches("- ").replace(" | ", " ");
        let shown: std::collections::HashSet<String> = self.outline.iter().map(plain).collect();
        let rest = self.asides.iter().chain(&self.image_alt_texts);
        lines.extend(rest.filter(|line| !shown.contains(*line)).map(String::as_str));
        lines.retain(|line| !line.is_empty());
        lines.join("\n")
    }
}

/// Tag names whose entire subtree is junk and must never contribute text:
/// scripts, styles, and structural/decorative chrome that isn't the
/// article itself.
const NOISE_TAGS: &[&str] = &[
    "head", "script", "style", "noscript", "nav", "footer", "header", "aside", "form", "button", "svg",
    "iframe", "template",
];

/// Class/ID substrings commonly used for ad slots, cookie banners, and
/// other non-content chrome. A best-effort heuristic, not a guarantee.
const NOISE_HINTS: &[&str] = &[
    "advert",
    "advertisement",
    "ads-",
    "ad-slot",
    "sponsor",
    "cookie-banner",
    "cookie-consent",
    "newsletter-signup",
    "site-nav",
    "breadcrumb",
    "social-share",
    "comment-section",
];

/// Whole class names that mark parts of an article which are not its text:
/// tables of contents, footnotes, maintenance notices.
const NOISE_CLASSES: &[&str] = &[
    "toc", "navbox", "reflist", "reference", "references", "refbegin", "hatnote", "catlinks", "ambox",
    "mw-editsection", "mw-jump-link", "headerlink", "viewcode-link",
];

/// Elements that start a new block of text. Everything else is part of the
/// sentence around it: `<a>`, `<b>`, `<code>`...
const BLOCK_TAGS: &[&str] = &[
    "address", "article", "blockquote", "body", "caption", "center", "dd", "details", "dialog",
    "div", "dl", "dt", "fieldset", "figcaption", "figure", "h1", "h2", "h3", "h4", "h5", "h6",
    "hr", "li", "main", "ol", "option", "p", "pre", "section", "select", "summary", "table",
    "tbody", "textarea", "tfoot", "thead", "tr", "ul",
];

/// Parses `html` and extracts title, headings, paragraphs, metadata, alt
/// text, and links, discarding script/style/nav/ad chrome.
pub fn extract(html: &str) -> ExtractedContent {
    debug!("parsing HTML document ({} bytes)", html.len());
    let document = Html::parse_document(html);
    let mut result = ExtractedContent::default();

    if let Ok(sel) = Selector::parse("title") {
        if let Some(el) = document.select(&sel).next() {
            result.title = collapse_whitespace(&el.text().collect::<String>());
        }
    }

    if let Ok(sel) = Selector::parse(r#"meta[name="description" i]"#) {
        if let Some(el) = document.select(&sel).next() {
            if let Some(content) = el.value().attr("content") {
                result.meta_description = collapse_whitespace(content);
            }
        }
    }

    if let Ok(sel) = Selector::parse(r#"meta[name="author" i]"#) {
        if let Some(el) = document.select(&sel).next() {
            if let Some(content) = el.value().attr("content") {
                let author = collapse_whitespace(content);
                if !author.is_empty() {
                    result.author = Some(author);
                }
            }
        }
    }

    if let Ok(sel) = Selector::parse(r#"link[rel="canonical" i]"#) {
        if let Some(el) = document.select(&sel).next() {
            result.canonical_url = el.value().attr("href").map(|s| s.to_string());
        }
    }

    if let Ok(sel) = Selector::parse(r#"link[rel="alternate" i]"#) {
        for el in document.select(&sel) {
            let feed_type = el.value().attr("type").unwrap_or("").to_lowercase();
            if feed_type == "application/rss+xml" || feed_type == "application/atom+xml" {
                if let Some(href) = el.value().attr("href") {
                    result.feed_urls.push(href.to_string());
                }
            }
        }
    }

    if let Ok(sel) = Selector::parse("html") {
        if let Some(el) = document.select(&sel).next() {
            result.lang = el.value().attr("lang").map(|s| s.to_lowercase());
        }
    }

    collect_text(&document, &mut result);

    if let Ok(sel) = Selector::parse("img[alt]") {
        for el in document.select(&sel) {
            if let Some(alt) = el.value().attr("alt") {
                let alt = collapse_whitespace(alt);
                if !alt.is_empty() {
                    result.image_alt_texts.push(alt);
                }
            }
        }
    }

    if let Ok(sel) = Selector::parse("a[href]") {
        for el in document.select(&sel) {
            let Some(href) = el.value().attr("href") else {
                continue;
            };
            if href.trim().is_empty() {
                continue;
            }
            let anchor_text = collapse_whitespace(&el.text().collect::<String>());
            let nofollow = el
                .value()
                .attr("rel")
                .map(|r| r.to_lowercase().contains("nofollow"))
                .unwrap_or(false);
            result.links.push(RawLink {
                href: href.to_string(),
                anchor_text,
                nofollow,
            });
        }
    }

    info!(
        "extracted: title='{}', paragraphs={}, links={}",
        result.title,
        result.paragraphs.len(),
        result.links.len()
    );
    result
}

/// Stands between two cells of a table row until the row is complete.
const CELL: char = '\u{1f}';

/// Text collected since the last block boundary.
#[derive(Default)]
struct Block {
    text: String,
    /// How many bytes of `text` are inside links.
    linked: usize,
    /// Whether this begins a list entry.
    is_item: bool,
    /// Whether this is a term that is explained next, such as a function.
    is_term: bool,
}

/// How many elements of each kind the current text is inside of.
#[derive(Default)]
struct Inside {
    headings: usize,
    asides: usize,
    links: usize,
    code: usize,
}

impl Inside {
    fn count(&mut self, tag: &str, change: isize) {
        let counts = [
            (&mut self.headings, is_heading(tag)),
            (&mut self.asides, is_aside(tag)),
            (&mut self.links, tag == "a"),
            (&mut self.code, tag == "pre"),
        ];
        for (count, _) in counts.into_iter().filter(|(_, applies)| *applies) {
            *count = count.saturating_add_signed(change);
        }
    }
}

impl Block {
    fn finish(&mut self, inside: &Inside, result: &mut ExtractedContent) {
        let raw = std::mem::take(&mut self.text);
        let text = collapse_whitespace(&raw.replace(CELL, " "));
        let only_links = std::mem::take(&mut self.linked) * 10 >= raw.trim().len() * 9;
        if text.is_empty() {
            return;
        }
        let is_item = std::mem::take(&mut self.is_item);
        let is_term = std::mem::take(&mut self.is_term);
        let is_long = text.split_whitespace().nth(2).is_some();
        // "asyncio.sleep(delay)" is worth finding, "Share" is not.
        let is_name = is_term && text.contains(['(', '.', '_']);
        let cells: Vec<String> = raw.split(CELL).map(collapse_whitespace).filter(|cell| !cell.is_empty()).collect();
        let line = if inside.headings > 0 {
            Some(format!("## {text}"))
        } else if inside.code > 0 {
            Some(format!("```\n{}\n```", raw.replace(CELL, " ").trim_matches('\n').trim_end()))
        } else if cells.len() > 1 {
            Some(cells.join(" | "))
        } else if only_links && !is_term {
            None
        } else if is_item {
            Some(format!("- {text}"))
        } else {
            (is_long || is_term).then(|| text.clone())
        };
        if let Some(line) = line.filter(|line| result.outline.last() != Some(line)) {
            result.outline.push(line);
        }
        if inside.headings > 0 {
            result.headings.push(text);
        } else if is_long || is_name {
            let is_aside = inside.asides > 0 || only_links || !is_long;
            let blocks = if is_aside { &mut result.asides } else { &mut result.paragraphs };
            if blocks.last() != Some(&text) {
                blocks.push(text);
            }
        }
    }
}

/// Collects the page's text block by block, the way a browser lays it out: a
/// sentence stays whole, including the words that are links or emphasized.
/// Walks the tree without recursion, as pages can nest arbitrarily deep.
fn collect_text(document: &Html, result: &mut ExtractedContent) {
    let mut block = Block::default();
    let mut inside = Inside::default();
    let mut node = document.tree.root();
    loop {
        let mut skipped = false;
        match node.value() {
            Node::Text(text) => {
                block.text.push_str(text);
                if inside.links > 0 {
                    block.linked += text.trim().len();
                }
            }
            Node::Element(element) => {
                let tag = element.name();
                if is_noise(element) {
                    skipped = true;
                } else {
                    match tag {
                        _ if BLOCK_TAGS.contains(&tag) => {
                            block.finish(&inside, result);
                            block.is_item |= tag == "li";
                            block.is_term = tag == "dt";
                        }
                        "br" => block.text.push(if inside.code > 0 { '\n' } else { ' ' }),
                        "td" | "th" => block.text.push(CELL),
                        _ => {}
                    }
                    inside.count(tag, 1);
                }
            }
            _ => {}
        }
        if !skipped {
            if let Some(child) = node.first_child() {
                node = child;
                continue;
            }
        }
        // Leave this node, and every parent it was the last child of.
        loop {
            if let (false, Node::Element(element)) = (skipped, node.value()) {
                let tag = element.name();
                if BLOCK_TAGS.contains(&tag) {
                    block.finish(&inside, result);
                    block.is_item &= tag != "li";
                }
                inside.count(tag, -1);
            }
            skipped = false;
            if let Some(next) = node.next_sibling() {
                node = next;
                break;
            }
            match node.parent() {
                Some(parent) => node = parent,
                None => {
                    block.finish(&Inside::default(), result);
                    return;
                }
            }
        }
    }
}

fn is_heading(tag: &str) -> bool {
    matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

fn is_aside(tag: &str) -> bool {
    matches!(tag, "figure" | "figcaption" | "table")
}

/// Whether an element, with everything in it, is chrome or invisible rather
/// than content.
fn is_noise(element: &scraper::node::Element) -> bool {
    let tag = element.name();
    if NOISE_TAGS.contains(&tag) {
        return true;
    }
    if matches!(tag, "html" | "body") {
        return false;
    }
    if element.attr("hidden").is_some() || element.attr("role") == Some("navigation") {
        return true;
    }
    if element.attr("style").is_some_and(|style| style.replace(' ', "").contains("display:none")) {
        return true;
    }
    let class = element.attr("class").unwrap_or_default().to_lowercase();
    let id = element.attr("id").unwrap_or_default().to_lowercase();
    NOISE_HINTS.iter().any(|hint| class.contains(hint) || id.contains(hint))
        // Sphinx, which makes the documentation of Python and much else, calls
        // every link a "reference". Those are words of their sentence.
        || class.split_whitespace().any(|name| NOISE_CLASSES.contains(&name) && !(tag == "a" && name == "reference"))
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
<!DOCTYPE html>
<html lang="en">
<head>
  <title>  Rust Ownership Explained  </title>
  <meta name="Description" content="A guide to Rust's ownership model.">
  <link rel="canonical" href="https://example.com/rust-ownership">
  <link rel="alternate" type="application/rss+xml" href="/feed.xml">
  <link rel="alternate" type="application/atom+xml" href="https://example.com/atom.xml">
  <link rel="stylesheet" href="/style.css">
  <script>trackPageView();</script>
  <style>.ad { display:none; }</style>
</head>
<body>
  <nav><a href="/">Home</a><a href="/blog">Blog</a></nav>
  <div class="ads-banner">Buy crypto now!</div>
  <article>
    <h1>Rust Ownership Explained</h1>
    <p>Ownership is Rust's most unique feature.</p>
    <h2>Borrowing</h2>
    <p>References let you refer to a value without taking ownership of it.</p>
    <img src="diagram.png" alt="Diagram of the borrow checker">
    <p>See <a href="/related-post" rel="nofollow">this related post</a> for more.</p>
  </article>
  <footer>Copyright 2026 Example Corp</footer>
</body>
</html>
"#;

    #[test]
    fn discovers_rss_and_atom_feed_links_but_not_stylesheets() {
        let content = extract(SAMPLE);
        assert_eq!(content.feed_urls.len(), 2);
        assert!(content.feed_urls.contains(&"/feed.xml".to_string()));
        assert!(content.feed_urls.contains(&"https://example.com/atom.xml".to_string()));
        assert!(!content.feed_urls.iter().any(|u| u.contains("style.css")));
    }

    #[test]
    fn extracts_title_and_meta() {
        let content = extract(SAMPLE);
        assert_eq!(content.title, "Rust Ownership Explained");
        assert_eq!(
            content.meta_description,
            "A guide to Rust's ownership model."
        );
        assert_eq!(
            content.canonical_url.as_deref(),
            Some("https://example.com/rust-ownership")
        );
        assert_eq!(content.lang.as_deref(), Some("en"));
    }

    #[test]
    fn extracts_headings_and_paragraphs() {
        let content = extract(SAMPLE);
        assert!(content
            .headings
            .contains(&"Rust Ownership Explained".to_string()));
        assert!(content.headings.contains(&"Borrowing".to_string()));
        assert!(content
            .paragraphs
            .iter()
            .any(|p| p.contains("most unique feature")));
    }

    #[test]
    fn ignores_scripts_styles_nav_and_ads() {
        let content = extract(SAMPLE);
        let all_text = format!("{:?} {:?}", content.headings, content.paragraphs);
        assert!(!all_text.contains("trackPageView"));
        assert!(!all_text.contains("Home"));
        assert!(!all_text.contains("Buy crypto"));
        assert!(!all_text.contains("Copyright"));
    }

    #[test]
    fn extracts_alt_text_and_links() {
        let content = extract(SAMPLE);
        assert!(content
            .image_alt_texts
            .contains(&"Diagram of the borrow checker".to_string()));
        let related = content
            .links
            .iter()
            .find(|l| l.href == "/related-post")
            .expect("link present");
        assert_eq!(related.anchor_text, "this related post");
        assert!(related.nofollow);
    }

    #[test]
    fn indexable_text_combines_everything() {
        let content = extract(SAMPLE);
        let text = content.indexable_text();
        assert!(text.contains("Rust Ownership Explained"));
        assert!(text.contains("ownership model"));
        assert!(text.contains("borrow checker"));
    }

    #[test]
    fn keeps_sentences_whole() {
        let content = extract(
            r##"<body><h2>What <em>it</em> is</h2><p><b>Language</b> is a <a href="/s">structured
            system</a> of <a href="/c">communication</a>.<sup class="reference">[1]</sup></p>
            <ul class="toc"><li>Table of contents entry</li></ul>
            <ul><li><a href="/a">Animal language and its study</a></li></ul>
            <span style="display: none">not visible at all</span>
            <table><tr><th>Height</th><td>330 m</td></tr></table>
            <dl><dt>push</dt><dd>Adds one to the end</dd></dl></body>"##,
        );
        assert_eq!(content.headings, ["What it is"]);
        assert_eq!(
            content.paragraphs,
            ["Language is a structured system of communication.", "Adds one to the end"]
        );
        assert_eq!(content.asides, ["Animal language and its study", "Height 330 m"]);
    }

    #[test]
    fn survives_extreme_nesting() {
        let depth = 3_000;
        let html = format!("{}deep text in here{}", "<div>".repeat(depth), "</div>".repeat(depth));
        assert_eq!(extract(&html).paragraphs, ["deep text in here"]);
    }

    #[test]
    fn keeps_the_names_in_documentation() {
        let content = extract(
            r##"<title>Tasks</title><body><h1>Tasks<a class="headerlink" href="#t">¶</a></h1>
            <p>Use <a class="reference internal" href="#x"><code>asyncio.gather()</code></a> to run them.</p>
            <pre>async def main():
    await sleep(1)</pre>
            <dl><dt>asyncio.sleep(delay)</dt><dd>Waits for a while.</dd></dl>
            <ul><li><p>First of the points</p></li><li>Two</li><li><a href="/">Only a link here</a></li></ul>
            <table><tr><th>Name</th><th>Size</th></tr><tr><td>Pluto</td><td>small</td></tr></table></body>"##,
        );
        assert_eq!(
            content.readable_text(),
            "Tasks\n## Tasks\nUse asyncio.gather() to run them.\n```\nasync def main():\n    await sleep(1)\n```\n\
            asyncio.sleep(delay)\nWaits for a while.\n- First of the points\n- Two\nName | Size\nPluto | small\nOnly a link here"
        );
        let indexed = content.indexable_text();
        assert!(indexed.contains("Use asyncio.gather() to run") && indexed.contains("asyncio.sleep(delay)"), "{indexed}");
    }
}
