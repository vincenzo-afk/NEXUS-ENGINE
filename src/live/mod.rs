//! What an index cannot hold because it changes by the hour: headlines from
//! publishers' own feeds, freely licensed pictures, facts about well known
//! subjects, and cards for weather, exchange rates, the time elsewhere and
//! word meanings.
//!
//! This is the only part of a search that asks other servers, so it is off
//! unless `[live] enabled = true`. Those servers see the words searched for,
//! never who searched: every request is made by this server.

pub mod cards;
pub mod facts;
pub mod images;
pub mod news;

use crate::api::result_cache::ResultCache;
use crate::autocomplete::Autocomplete;
use crate::error::{NexusError, Result};
use crate::web::http::{HttpClient, HttpConfig};
use std::time::Duration;

/// How long an answer from another server is used again.
const KEEP: Duration = Duration::from_secs(600);

/// Fetches live information and remembers it for a while.
pub struct Live {
    http: HttpClient,
    /// For what a visitor waits for but can do without.
    quick: HttpClient,
    /// For large answers that nothing waits for.
    patient: HttpClient,
    news: news::Newsstand,
    /// Finished answers as JSON, by what was asked for.
    answers: ResultCache<String>,
}

impl Live {
    /// Sets up the live services, or none if they are turned off.
    pub fn from_config(config: &crate::config::Config) -> Result<Option<Self>> {
        if !config.live.enabled {
            return Ok(None);
        }
        let client = |seconds| HttpClient::new(HttpConfig {
            user_agent: config.web_crawl.user_agent.clone(),
            timeout: Duration::from_secs(seconds),
            max_redirects: 5,
            max_retries: 0,
            max_response_size_bytes: Some(4 << 20),
            ..HttpConfig::default()
        });
        Ok(Some(Live { http: client(5)?, quick: client(2)?, patient: client(10)?, news: news::Newsstand::default(), answers: ResultCache::new(500, KEEP) }))
    }

    /// Headlines about `query`, or the top ones if it is empty.
    pub fn news(&self, query: &str, topic: Option<&str>, offset: usize, limit: usize, words: Option<&Autocomplete>) -> news::Page {
        let issue = self.news.current(&self.http);
        let find = |query: &str| issue.find(query, topic, offset, limit, chrono::Utc::now().timestamp());
        let mut found = find(query);
        if found.total == 0 {
            if let Some(correct) = words.and_then(|words| words.correct(query)) {
                let better = find(&correct);
                if better.total > 0 {
                    found = news::Page { corrected_to: Some(correct), ..better };
                }
            }
        }
        self.describe(&mut found.articles);
        found
    }

    /// Some publishers announce only headlines. Their pages describe the
    /// stories, so that visitors know what a link leads to.
    fn describe(&self, articles: &mut [news::Article]) {
        const AT_MOST: usize = 10;
        let nameless = articles.iter_mut().filter(|article| article.excerpt.is_empty()).take(AT_MOST);
        std::thread::scope(|scope| {
            for article in nameless {
                scope.spawn(move || {
                    let key = format!("excerpt {}", article.url);
                    if let Some(known) = self.answers.get(&key) {
                        article.excerpt = known;
                        return;
                    }
                    let Ok(page) = self.quick.get(&article.url) else { return };
                    if page.status == 200 {
                        // It is at the top; the rest can be a megabyte.
                        let head = page.body.char_indices().nth(100_000).map_or(page.body.as_str(), |(end, _)| &page.body[..end]);
                        article.excerpt = news::shorten(&plain_text(&crate::html::extract(head).meta_description), 220);
                    }
                    // A page without one is not asked again either.
                    self.answers.put(key, article.excerpt.clone());
                });
            }
        });
    }

    /// The card for `query` as JSON, or `None` if there is nothing to show.
    pub fn card(&self, query: &str) -> Result<Option<String>> {
        let Some(request) = cards::parse(query) else { return Ok(None) };
        let key = format!("card {request:?}");
        if let Some(known) = self.answers.get(&key) {
            return Ok(Some(known));
        }
        let Some(card) = cards::answer(&request, |url| json(&self.http, url))? else { return Ok(None) };
        let card = card.to_string();
        self.answers.put(key, card.clone());
        Ok(Some(card))
    }

    /// Facts about the subject of the encyclopedia article `title` as JSON.
    pub fn facts(&self, title: &str) -> Result<Option<String>> {
        let key = format!("facts {title}");
        let known = match self.answers.get(&key) {
            Some(known) => known,
            None => {
                let found = facts::find(title, |url| json(&self.patient, url))?.map(|facts| facts.to_string()).unwrap_or_default();
                self.answers.put(key, found.clone());
                found
            }
        };
        Ok(Some(known).filter(|facts| !facts.is_empty()))
    }

    /// Pictures of `query` as JSON.
    pub fn images(&self, query: &str, page: usize) -> Result<String> {
        let key = format!("images {page} {}", query.trim().to_lowercase());
        if let Some(known) = self.answers.get(&key) {
            return Ok(known);
        }
        let found = images::find(query, page, |url| json(&self.http, url))?;
        let found = serde_json::to_string(&found).unwrap_or_default();
        self.answers.put(key, found.clone());
        Ok(found)
    }
}

/// Fetches a JSON document; `Null` if the server has no such thing.
fn json(http: &HttpClient, url: &str) -> Result<serde_json::Value> {
    let response = http.get(url)?;
    match response.status {
        200 => serde_json::from_str(&response.body).map_err(|e| NexusError::http(url, e.to_string())),
        404 => Ok(serde_json::Value::Null),
        status => Err(NexusError::http(url, format!("HTTP {status}"))),
    }
}

/// The text of a piece of HTML on one line, without tags and entities.
fn plain_text(html: &str) -> String {
    let document = scraper::Html::parse_fragment(html);
    let text: String = document.root_element().text().collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_asked_of_other_servers_unless_turned_on() {
        let mut config = crate::config::Config::default();
        assert!(Live::from_config(&config).unwrap().is_none());
        config.live.enabled = true;
        assert!(Live::from_config(&config).unwrap().is_some());
    }

    #[test]
    fn text_loses_its_markup() {
        assert_eq!(plain_text("<p>Fish &amp; <b>chips</b>\n are  good</p>"), "Fish & chips are good");
    }
}
