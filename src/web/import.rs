//! Bulk import of pages from a data dump, one JSON object per line, without
//! fetching anything. How the hosted site gets its encyclopedia articles and
//! official websites: see `hosted/`.

use crate::document::{Document, DocumentMetadata};
use crate::error::{NexusError, Result};
use crate::index::prepare::PreparedDocument;
use crate::index::Index;
use crate::storage::content_cache::ContentCache;
use crate::webdoc::WebPageMeta;
use rayon::prelude::*;
use serde::Deserialize;
use std::io::BufRead;

/// One line of an import file.
#[derive(Debug, Deserialize)]
struct Page {
    url: String,
    title: String,
    text: String,
    /// Other names people search for this by.
    #[serde(default)]
    aliases: Vec<String>,
    /// More that it should be found for, but that it does not say itself.
    #[serde(default)]
    about: String,
    /// How sought after the page is compared to the others in the file. Zero
    /// if that is not known: it then comes after them.
    #[serde(default)]
    weight: f32,
    /// When the text was written (UNIX seconds).
    #[serde(default)]
    updated: i64,
}

/// Adds the pages in `lines` to `index`. Pages whose address is indexed
/// already are left as they are. Returns how many were added.
pub fn import(index: &mut Index, content_cache: &ContentCache, lines: impl BufRead) -> Result<usize> {
    const BATCH: usize = 2000;
    let pages_before = index.web.len();
    let mut pack = content_cache.new_pack()?;
    let mut added = Vec::new();
    let mut lines = lines.lines();
    loop {
        let batch: Vec<String> = lines
            .by_ref()
            .take(BATCH)
            .collect::<std::io::Result<_>>()
            .map_err(|e| NexusError::Other(format!("cannot read import file: {e}")))?;
        if batch.is_empty() {
            break;
        }
        let prepared: Vec<(Page, String, String, PreparedDocument)> = batch
            .par_iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let page: Page = serde_json::from_str(line)
                    .map_err(|e| NexusError::Other(format!("bad line in import file: {e}")))?;
                let Some(url) = super::canonical::parse_canonical(&page.url) else {
                    log::warn!("skipping a page with a bad address: {}", page.url);
                    return Ok(None);
                };
                // Other names are searchable but not part of what is shown.
                let text = format!("{} \n {}", page.title, page.text);
                let searchable = format!("{text} \n {} \n {}", page.aliases.join(" \n "), page.about);
                let metadata = DocumentMetadata {
                    path: url.as_str().into(),
                    file_name: page.title.clone(),
                    extension: "html".to_string(),
                    size_bytes: text.len() as u64,
                    modified_unix: page.updated,
                    token_count: 0,
                    acl: crate::entity::Acl::public(),
                };
                let mut document = PreparedDocument::new(Document { metadata, content: searchable });
                document.keep_only_text();
                let domain = super::canonical::domain_of(&url);
                Ok(Some((Page { url: url.into(), ..page }, domain, text, document)))
            })
            .filter_map(Result::transpose)
            .collect::<Result<_>>()?;
        for (page, domain, text, document) in prepared {
            if index.web.id_for_url(&page.url).is_some() {
                continue;
            }
            let id = index.commit(document);
            pack.add(id, &text)?;
            index.web.insert(id, WebPageMeta {
                url: page.url,
                domain,
                title: page.title,
                // Where ranking looks for other names; see `search::engine`.
                meta_description: page.aliases.join("\n"),
                lang: Some("en".to_string()),
                author: None,
                content_type: "html".to_string(),
                fetched_unix: page.updated,
                etag: None,
                last_modified: None,
                redirect_chain: Vec::new(),
                simhash: 0,
                depth: 0,
                outgoing: Vec::new(),
                incoming: Vec::new(),
                pagerank: page.weight.max(0.0),
                spam_score: 0.0,
                policy_flag: None,
            });
            added.push(id);
        }
    }
    pack.finish()?;

    // PageRank is a share of all pages: the average page of N has 1/N. Of the
    // new pages the median one gets that, because a few that millions want
    // would make an average that nearly all of them are far below. Those with
    // a weight of zero keep it, unless none has another.
    let total = index.web.len().max(1) as f32;
    let mut weights: Vec<f32> = added.iter().filter_map(|id| index.web.get(*id)).map(|page| page.pagerank).filter(|&weight| weight > 0.0).collect();
    let middle = weights.len() / 2;
    let median = if weights.is_empty() { 0.0 } else { *weights.select_nth_unstable_by(middle, f32::total_cmp).1 };
    let new_ones: std::collections::HashSet<_> = added.iter().copied().collect();
    let ids: Vec<_> = index.web.iter().map(|(id, _)| id).collect();
    for id in ids {
        let Some(page) = index.web.get_mut(id) else { continue };
        page.pagerank = if !new_ones.contains(&id) {
            page.pagerank * pages_before as f32 / total
        } else if median > 0.0 {
            page.pagerank / median / total
        } else {
            1.0 / total
        };
    }
    Ok(added.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_pages_are_searchable_by_every_name() {
        let dir = std::env::temp_dir().join(format!("nexus-import-test-{}", std::process::id()));
        let cache = ContentCache::new(dir.clone());
        let mut index = Index::new();
        let filler: String = (0..20)
            .map(|i| format!("{{\"url\":\"https://a.org/{i}\",\"title\":\"Story {i}\",\"text\":\"The ipl and youtube and claude were mentioned.\",\"weight\":1}}\n"))
            .collect();
        let lines = format!(
            "{filler}{}\n{}\n{}\n",
            r#"{"url":"https://en.wikipedia.org/wiki/Indian_Premier_League","title":"Indian Premier League - Wikipedia","text":"The Indian Premier League is a cricket league.","aliases":["IPL"],"weight":9}"#,
            r#"{"url":"https://www.youtube.com/","title":"YouTube","text":"American video platform.","weight":50}"#,
            r#"{"url":"https://en.wikipedia.org/wiki/YouTube","title":"YouTube - Wikipedia","text":"YouTube is a video platform.","weight":50}"#,
        );
        assert_eq!(import(&mut index, &cache, lines.as_bytes()).unwrap(), 23);
        assert_eq!(import(&mut index, &cache, lines.as_bytes()).unwrap(), 0);
        let first = |query: &str| {
            let query = crate::query::parse(query).unwrap();
            let config = crate::config::RankingConfig::default();
            let found = crate::search::search(&index, &query, &config, 0, 10, None, crate::search::SearchMode::Web, None);
            (found.results[0].path.to_string_lossy().into_owned(), found.results[0].doc_id)
        };
        assert_eq!(first("ipl").0, "https://en.wikipedia.org/wiki/Indian_Premier_League");
        let (url, id) = first("youtube");
        assert!(url.starts_with("https://www.youtube.com") || url.starts_with("https://youtube.com"), "{url}");
        assert!(cache.load(id).unwrap().contains("American video platform"));
        let rank = |url: &str| index.web.get(index.web.id_for_url(url).unwrap()).unwrap().pagerank;
        assert!((rank("https://a.org/3") - 1.0 / 23.0).abs() < 0.001);
        assert!((rank("https://en.wikipedia.org/wiki/YouTube") - 50.0 / 23.0).abs() < 0.001);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pages_without_weight_come_last_and_leave_the_others_theirs() {
        let dir = std::env::temp_dir().join(format!("nexus-import-weight-test-{}", std::process::id()));
        let mut index = Index::new();
        let page = |url: &str, weight: f32| {
            format!("{{\"url\":\"{url}\",\"title\":\"Tea\",\"text\":\"All about tea.\",\"weight\":{weight}}}\n")
        };
        let unknown: String = (0..9).map(|i| page(&format!("https://b.org/{i}"), 0.0)).collect();
        let lines = unknown + &page("https://c.org/tea", 7.0);
        assert_eq!(import(&mut index, &ContentCache::new(dir.clone()), lines.as_bytes()).unwrap(), 10);
        let rank = |url: &str| index.web.get(index.web.id_for_url(url).unwrap()).unwrap().pagerank;
        assert_eq!(rank("https://b.org/3"), 0.0);
        assert!((rank("https://c.org/tea") - 0.1).abs() < 0.001);
        let query = crate::query::parse("tea").unwrap();
        let config = crate::config::RankingConfig::default();
        let found = crate::search::search(&index, &query, &config, 0, 10, None, crate::search::SearchMode::Web, None);
        assert_eq!(found.results[0].path.to_string_lossy(), "https://c.org/tea");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
