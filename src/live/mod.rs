//! What an index cannot hold because it changes by the hour: headlines from
//! publishers' own feeds, freely licensed pictures, and cards for weather,
//! exchange rates, the time elsewhere and word meanings.
//!
//! This is the only part of a search that asks other servers, so it is off
//! unless `[live] enabled = true`. Those servers see the words searched for,
//! never who searched: every request is made by this server.

pub mod cards;
pub mod images;
pub mod news;

use crate::api::result_cache::ResultCache;
use crate::error::{NexusError, Result};
use crate::web::http::{HttpClient, HttpConfig};
use std::time::Duration;

/// How long an answer from another server is used again.
const KEEP: Duration = Duration::from_secs(600);

/// Fetches live information and remembers it for a while.
pub struct Live {
    http: HttpClient,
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
        let http = HttpClient::new(HttpConfig {
            user_agent: config.web_crawl.user_agent.clone(),
            timeout: Duration::from_secs(5),
            max_redirects: 5,
            max_retries: 0,
            max_response_size_bytes: Some(4 << 20),
            ..HttpConfig::default()
        })?;
        Ok(Some(Live { http, news: news::Newsstand::default(), answers: ResultCache::new(500, KEEP) }))
    }

    /// Headlines about `query`, or the top ones if it is empty.
    pub fn news(&self, query: &str, topic: Option<&str>, offset: usize, limit: usize) -> news::Page {
        self.news.current(&self.http).find(query, topic, offset, limit, chrono::Utc::now().timestamp())
    }

    /// The card for `query` as JSON, or `None` if there is nothing to show.
    pub fn card(&self, query: &str) -> Result<Option<String>> {
        let Some(request) = cards::parse(query) else { return Ok(None) };
        let key = format!("card {request:?}");
        if let Some(known) = self.answers.get(&key) {
            return Ok(Some(known));
        }
        let Some(card) = cards::answer(&request, |url| self.json(url))? else { return Ok(None) };
        let card = card.to_string();
        self.answers.put(key, card.clone());
        Ok(Some(card))
    }

    /// Pictures of `query` as JSON.
    pub fn images(&self, query: &str, page: usize) -> Result<String> {
        let key = format!("images {page} {}", query.trim().to_lowercase());
        if let Some(known) = self.answers.get(&key) {
            return Ok(known);
        }
        let found = images::find(query, page, |url| self.json(url))?;
        let found = serde_json::to_string(&found).unwrap_or_default();
        self.answers.put(key, found.clone());
        Ok(found)
    }

    /// Fetches a JSON document; `Null` if the server has no such thing.
    fn json(&self, url: &str) -> Result<serde_json::Value> {
        let response = self.http.get(url)?;
        match response.status {
            200 => serde_json::from_str(&response.body).map_err(|e| NexusError::http(url, e.to_string())),
            404 => Ok(serde_json::Value::Null),
            status => Err(NexusError::http(url, format!("HTTP {status}"))),
        }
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
