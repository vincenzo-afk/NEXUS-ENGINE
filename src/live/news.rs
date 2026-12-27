//! Headlines from publishers' RSS and Atom feeds: searched by words, or the
//! top stories, which are the recent ones that several publishers report.

use super::plain_text;
use crate::web::feed;
use crate::web::http::HttpClient;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Name of the publisher, what the feed is about, and its address. General
/// feeds have the topic "world"; those of one country are named after it.
const FEEDS: &[(&str, &str, &str)] = &[
    ("BBC News", "world", "https://feeds.bbci.co.uk/news/world/rss.xml"),
    ("BBC News", "technology", "https://feeds.bbci.co.uk/news/technology/rss.xml"),
    ("BBC News", "business", "https://feeds.bbci.co.uk/news/business/rss.xml"),
    ("BBC News", "science", "https://feeds.bbci.co.uk/news/science_and_environment/rss.xml"),
    ("BBC News", "health", "https://feeds.bbci.co.uk/news/health/rss.xml"),
    ("BBC News", "entertainment", "https://feeds.bbci.co.uk/news/entertainment_and_arts/rss.xml"),
    ("BBC News", "india", "https://feeds.bbci.co.uk/news/world/asia/india/rss.xml"),
    ("BBC Sport", "sport", "https://feeds.bbci.co.uk/sport/rss.xml"),
    ("The Guardian", "world", "https://www.theguardian.com/world/rss"),
    ("The Guardian", "technology", "https://www.theguardian.com/technology/rss"),
    ("The Guardian", "sport", "https://www.theguardian.com/sport/rss"),
    ("The Guardian", "science", "https://www.theguardian.com/science/rss"),
    ("Al Jazeera", "world", "https://www.aljazeera.com/xml/rss/all.xml"),
    ("NPR", "world", "https://feeds.npr.org/1001/rss.xml"),
    ("DW", "world", "https://rss.dw.com/rdf/rss-en-all"),
    ("France 24", "world", "https://www.france24.com/en/rss"),
    ("Sky News", "world", "https://feeds.skynews.com/feeds/rss/world.xml"),
    ("ABC News Australia", "world", "https://www.abc.net.au/news/feed/51120/rss.xml"),
    ("NBC News", "world", "https://feeds.nbcnews.com/nbcnews/public/news"),
    ("The New York Times", "world", "https://rss.nytimes.com/services/xml/rss/nyt/HomePage.xml"),
    ("CNBC", "business", "https://www.cnbc.com/id/100003114/device/rss/rss.html"),
    ("The Hindu", "india", "https://www.thehindu.com/news/national/feeder/default.rss"),
    ("The Hindu", "india", "https://www.thehindu.com/news/national/tamil-nadu/feeder/default.rss"),
    ("The Hindu", "sport", "https://www.thehindu.com/sport/cricket/feeder/default.rss"),
    ("The Times of India", "india", "https://timesofindia.indiatimes.com/rssfeedstopstories.cms"),
    ("The Indian Express", "india", "https://indianexpress.com/feed/"),
    ("NDTV", "india", "https://feeds.feedburner.com/ndtvnews-top-stories"),
    ("Hindustan Times", "india", "https://www.hindustantimes.com/feeds/rss/india-news/rssfeed.xml"),
    ("Mint", "business", "https://www.livemint.com/rss/news"),
    ("The Economic Times", "business", "https://economictimes.indiatimes.com/rssfeedsdefault.cms"),
    ("ESPNcricinfo", "sport", "https://www.espncricinfo.com/rss/content/story/feeds/0.xml"),
    ("TechCrunch", "technology", "https://techcrunch.com/feed/"),
    ("The Verge", "technology", "https://www.theverge.com/rss/index.xml"),
    ("Ars Technica", "technology", "https://feeds.arstechnica.com/arstechnica/index"),
    ("Wired", "technology", "https://www.wired.com/feed/rss"),
    ("NASA", "science", "https://www.nasa.gov/feed/"),
    ("Phys.org", "science", "https://phys.org/rss-feed/"),
    ("ScienceDaily", "science", "https://www.sciencedaily.com/rss/top.xml"),
    ("Variety", "entertainment", "https://variety.com/feed/"),
    ("Rolling Stone", "entertainment", "https://www.rollingstone.com/feed/"),
];

/// The topics to choose from, in the order they are offered.
pub const TOPICS: [&str; 8] =
    ["world", "india", "business", "technology", "sport", "science", "health", "entertainment"];

/// Older stories are no news, and some feeds keep years of them.
const MAX_AGE_DAYS: i64 = 30;
const HOUR: f64 = 3600.0;

/// One story as its publisher announces it.
#[derive(Debug, Clone, Serialize)]
pub struct Article {
    pub title: String,
    pub url: String,
    pub source: &'static str,
    /// The first words of the publisher's own description.
    pub excerpt: String,
    /// UNIX seconds.
    pub published: i64,
    /// Whether every word searched for is in the headline.
    pub in_title: bool,
    /// The same story at other publishers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<Report>,
    #[serde(skip)]
    topic: &'static str,
    /// Lowercase words of the headline and of the description.
    #[serde(skip)]
    title_words: HashSet<String>,
    #[serde(skip)]
    other_words: HashSet<String>,
    /// What the publisher files the story under: the "cricket" of
    /// example.com/sport/cricket/some-story.
    #[serde(skip)]
    sections: HashSet<String>,
    /// How many other publishers report the same.
    #[serde(skip)]
    also_reported: usize,
}

/// Another publisher's version of a story.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub source: &'static str,
    pub title: String,
    pub url: String,
}

/// Some of the stories found.
#[derive(Debug, Serialize)]
pub struct Page {
    pub total: usize,
    /// What was searched for instead, if the words as typed found nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrected_to: Option<String>,
    pub topics: &'static [&'static str],
    pub articles: Vec<Article>,
}

/// The stories of all feeds, fetched again when they are old.
#[derive(Default)]
pub struct Newsstand {
    current: Mutex<Option<(Instant, Arc<Issue>)>>,
}

impl Newsstand {
    pub fn current(&self, http: &HttpClient) -> Arc<Issue> {
        // Held while fetching, so that simultaneous visitors cause one round.
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((fetched, issue)) = current.as_ref() {
            if fetched.elapsed() < super::KEEP {
                return Arc::clone(issue);
            }
        }
        let issue = Arc::new(Issue::new(fetch(http), chrono::Utc::now().timestamp()));
        // With no network, yesterday's paper is better than none.
        if let (true, Some((_, old))) = (issue.articles.is_empty(), current.as_ref()) {
            return Arc::clone(old);
        }
        if !issue.articles.is_empty() {
            *current = Some((Instant::now(), Arc::clone(&issue)));
        }
        issue
    }
}

fn fetch(http: &HttpClient) -> Vec<Article> {
    std::thread::scope(|scope| {
        let fetches: Vec<_> = FEEDS
            .iter()
            .map(|&(source, topic, url)| {
                scope.spawn(move || match http.get(url) {
                    Ok(response) if response.status == 200 => read(source, topic, &response.body),
                    Ok(response) => {
                        log::warn!("news feed {url}: HTTP {}", response.status);
                        Vec::new()
                    }
                    Err(e) => {
                        log::warn!("news feed {url}: {e}");
                        Vec::new()
                    }
                })
            })
            .collect();
        fetches.into_iter().flat_map(|fetch| fetch.join().unwrap_or_default()).collect()
    })
}

fn read(source: &'static str, topic: &'static str, xml: &str) -> Vec<Article> {
    let items = feed::parse(xml).items;
    items
        .into_iter()
        .filter_map(|item| {
            let title = plain_text(&item.title);
            let url = without_tracking(&item.url)?;
            let published = item.published?;
            if title.is_empty() {
                return None;
            }
            let excerpt = shorten(&plain_text(&item.summary), 220);
            Some(Article {
                title_words: words(&title).collect(),
                other_words: words(&excerpt).collect(),
                sections: sections(source, &url),
                title,
                url,
                source,
                excerpt,
                published,
                in_title: false,
                also: Vec::new(),
                topic,
                also_reported: 0,
            })
        })
        .collect()
}

/// The address without the parts that only tell the publisher which feed the
/// reader came from. `None` if it is no web address.
fn without_tracking(address: &str) -> Option<String> {
    let mut url = url::Url::parse(address.trim()).ok().filter(|url| matches!(url.scheme(), "http" | "https"))?;
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| !["utm_", "at_", "ns_", "traffic_source"].iter().any(|start| name.starts_with(start)))
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    if !kept.is_empty() {
        url.query_pairs_mut().extend_pairs(kept);
    }
    Some(url.into())
}

fn sections(source: &str, url: &str) -> HashSet<String> {
    let url = url::Url::parse(url).ok();
    let path: Vec<&str> = url.iter().filter_map(url::Url::path_segments).flatten().collect();
    // The last part names the story itself.
    let folders = path[..path.len().saturating_sub(1)].iter().map(|folder| folder.to_lowercase());
    // Everything there is about it, so no address says so.
    let only = (source == "ESPNcricinfo").then(|| "cricket".to_string());
    folders.chain(only).collect()
}

pub(super) fn shorten(text: &str, length: usize) -> String {
    let Some((end, _)) = text.char_indices().nth(length) else { return text.to_string() };
    let cut = &text[..end];
    format!("{}…", cut.rsplit_once(' ').map_or(cut, |(start, _)| start))
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .filter(|word| !crate::text::is_stopword(word))
}

/// The stories of one round of fetching, newest first.
#[derive(Default)]
pub struct Issue {
    articles: Vec<Article>,
}

impl Issue {
    fn new(mut articles: Vec<Article>, now: i64) -> Self {
        for article in &mut articles {
            // Clocks and time zones are often wrong.
            article.published = article.published.min(now);
        }
        articles.retain(|article| article.published > now - MAX_AGE_DAYS * 86400);
        articles.sort_by_key(|article| std::cmp::Reverse(article.published));
        let mut seen = HashSet::new();
        articles.retain(|article| seen.insert(article.url.clone()) & seen.insert(article.title.to_lowercase()));
        count_reports(&mut articles);
        Issue { articles }
    }

    /// Stories with all words of `query`, or all stories if it has none; the
    /// most fitting, recent and widely reported first.
    pub fn find(&self, query: &str, topic: Option<&str>, offset: usize, limit: usize, now: i64) -> Page {
        /// With this many stories about something, those that only mention it
        /// are left out.
        const ENOUGH: usize = 5;
        // "latest news about india" asks for India.
        let asked: Vec<Vec<String>> = words(query)
            .filter(|word| !matches!(word.as_str(), "news" | "latest" | "headlines" | "today" | "breaking"))
            .map(|word| {
                let mut forms = crate::text::other_forms(&word);
                forms.push(word);
                forms
            })
            .collect();
        let mut central = 0;
        let mut found: Vec<(f64, bool, Article)> = self
            .articles
            .iter()
            .filter(|article| topic.is_none_or(|topic| article.topic == topic))
            .filter_map(|article| {
                let within = |words: &HashSet<String>, forms: &[String]| forms.iter().any(|form| words.contains(form));
                let in_title = asked.iter().filter(|forms| within(&article.title_words, forms)).count();
                let places = [&article.title_words, &article.other_words, &article.sections];
                if !asked.iter().all(|forms| places.iter().any(|words| within(words, forms))) {
                    return None;
                }
                // A story that has none of the words in its headline, nor is
                // filed under one, only mentions them.
                let is_central = asked.is_empty()
                    || in_title > 0
                    || asked.iter().any(|forms| within(&article.sections, forms));
                central += usize::from(is_central);
                let hours = (now - article.published) as f64 / HOUR;
                let fit = if asked.is_empty() { 1.0 } else { 1.0 + 2.0 * in_title as f64 / asked.len() as f64 };
                // A search may be about last week; headlines are about today.
                let fades = if asked.is_empty() { 8.0 } else { 72.0 };
                let fit = if is_central { fit } else { fit * 0.3 };
                let score = fit * (1.0 + article.also_reported as f64) / (1.0 + hours / fades);
                let mut article = article.clone();
                article.in_title = !asked.is_empty() && in_title == asked.len();
                Some((score, is_central, article))
            })
            .collect();
        if central >= ENOUGH {
            found.retain(|(_, is_central, _)| *is_central);
        }
        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        let articles = group(found.into_iter().map(|(_, _, article)| article).collect());
        let articles = mix(articles, asked.is_empty());
        Page {
            total: articles.len(),
            corrected_to: None,
            topics: &TOPICS,
            articles: articles.into_iter().skip(offset).take(limit).collect(),
        }
    }
}

/// Counts for each story the other publishers whose headline shares at least
/// three words with it.
fn count_reports(articles: &mut [Article]) {
    let mut by_word: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, article) in articles.iter().enumerate() {
        for word in &article.title_words {
            by_word.entry(word).or_default().push(i);
        }
    }
    let counts: Vec<usize> = articles
        .iter()
        .map(|article| {
            let mut shared: HashMap<usize, usize> = HashMap::new();
            for other in article.title_words.iter().flat_map(|word| &by_word[word.as_str()]) {
                *shared.entry(*other).or_default() += 1;
            }
            let same = shared.into_iter().filter(|(_, words)| *words >= 3).map(|(other, _)| articles[other].source);
            same.filter(|source| *source != article.source).collect::<HashSet<_>>().len()
        })
        .collect();
    for (article, count) in articles.iter_mut().zip(counts) {
        article.also_reported = count;
    }
}

/// The words of a report, reduced to their stems: of its headline, and of the
/// headline and the description.
struct EventWords {
    title: HashSet<String>,
    all: HashSet<String>,
}

fn event_words(article: &Article) -> EventWords {
    /// Said of any event.
    const COMMON: &[&str] = &[
        "after", "ahead", "amid", "before", "could", "day", "days", "first", "how", "latest", "live", "more", "new", "news", "over",
        "report", "reports", "say", "says", "today", "update", "updates", "watch", "what", "when", "who", "why", "year",
    ];
    let stems = |words: &HashSet<String>| -> HashSet<String> {
        words.iter().filter(|word| !COMMON.contains(&word.as_str()) && word.len() > 1).map(|word| stem(word)).collect()
    };
    let title = stems(&article.title_words);
    let all = title.union(&stems(&article.other_words)).cloned().collect();
    EventWords { title, all }
}

/// "kills", "killed" and "killing" are all "kill".
fn stem(word: &str) -> String {
    let endings = ["ing", "ed", "es", "s"];
    let stem = endings.iter().find_map(|end| word.strip_suffix(end).filter(|stem| stem.chars().count() >= 4));
    stem.unwrap_or(word).to_string()
}

fn is_same_event(a: &EventWords, b: &EventWords) -> bool {
    let in_titles = a.title.intersection(&b.title).count();
    let shorter = a.title.len().min(b.title.len());
    if in_titles >= 4 && in_titles * 3 >= shorter || in_titles == 3 && shorter <= 7 {
        return true;
    }
    // Headlines pick different words; the description often has the others.
    let told = |title: &EventWords, by: &EventWords| {
        let shared = title.title.intersection(&by.all).count();
        shared >= 4 && shared * 5 >= title.title.len() * 3
    };
    in_titles >= 2 && (told(a, b) || told(b, a))
}

/// Puts reports of the same story by other publishers under the first one.
/// Only looks at those near the top, as every pair has to be compared.
fn group(mut articles: Vec<Article>) -> Vec<Article> {
    const COMPARED: usize = 300;
    const DAYS_APART: i64 = 2;
    let rest = articles.split_off(articles.len().min(COMPARED));
    let mut stories: Vec<Article> = Vec::with_capacity(articles.len() + rest.len());
    // The words of all reports of each story.
    let mut known: Vec<Vec<EventWords>> = Vec::with_capacity(articles.len());
    for article in articles {
        let words = event_words(&article);
        let at = stories.iter().zip(&known).position(|(story, known)| {
            (story.published - article.published).abs() < DAYS_APART * 86400
                && known.iter().any(|known| is_same_event(known, &words))
        });
        match at {
            Some(at) => {
                let story = &mut stories[at];
                known[at].push(words);
                if story.source != article.source && story.also.iter().all(|other| other.source != article.source) {
                    story.also.push(Report { source: article.source, title: article.title, url: article.url });
                }
            }
            None => {
                known.push(vec![words]);
                stories.push(article);
            }
        }
    }
    stories.extend(rest);
    stories
}

/// Keeps the order, but puts at most two stories of a publisher in any ten,
/// as long as there are others. With `vary`, the same goes for a subject.
fn mix(mut articles: Vec<Article>, vary: bool) -> Vec<Article> {
    const PER_TEN: usize = 2;
    /// Hardly anyone reads on after this many.
    const MIXED: usize = 200;
    let rest = articles.split_off(articles.len().min(MIXED));
    let same_subject = |a: &Article, b: &Article| a.title_words.intersection(&b.title_words).count() >= 2;
    let mut mixed: Vec<Article> = Vec::with_capacity(articles.len() + rest.len());
    while !articles.is_empty() {
        let ten = &mixed[mixed.len() - mixed.len() % 10..];
        let has_room = |article: &Article| {
            ten.iter().filter(|shown| shown.source == article.source).count() < PER_TEN
                && (!vary || ten.iter().filter(|shown| same_subject(shown, article)).count() < PER_TEN)
        };
        let next = articles.iter().position(has_room).unwrap_or(0);
        let next = articles.remove(next);
        mixed.push(next);
    }
    mixed.extend(rest);
    mixed
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn story(source: &'static str, title: &str, hours_ago: i64) -> Article {
        let date = chrono::DateTime::from_timestamp(NOW - hours_ago * 3600, 0).unwrap().to_rfc2822();
        let slug = title.replace(' ', "-");
        let xml = format!(
            "<rss><channel><item><title><![CDATA[{title}]]></title><link>https://{}.example/{slug}?utm_source=rss</link>\
             <description>&lt;p&gt;About the monsoon&lt;/p&gt;</description><pubDate>{date}</pubDate></item></channel></rss>",
            source.to_lowercase()
        );
        read(source, "world", &xml).remove(0)
    }

    fn titles(page: &Page) -> Vec<&str> {
        page.articles.iter().map(|article| article.title.as_str()).collect()
    }

    #[test]
    fn stories_that_only_mention_it_give_way() {
        let mut cricket = Vec::new();
        for (i, title) in ["Batters collapse", "Captain retires", "Bowler injured", "Rain stops play", "Openers dropped"].iter().enumerate() {
            let mut article = story(["A", "B", "C", "D", "E"][i], title, 5);
            article.sections = sections("A", "https://a.example/sport/cricket/some-story");
            cricket.push(article);
        }
        let mut mention = story("F", "What is Boxing Day?", 1);
        mention.other_words.insert("cricket".to_string());
        let found = |stories| Issue::new(stories, NOW).find("cricket", None, 0, 10, NOW).total;
        assert_eq!(found(vec![mention.clone()]), 1);
        cricket.push(mention);
        assert_eq!(found(cricket), 5);
    }

    #[test]
    fn stories_are_read_from_feeds() {
        let story = story("A", "Tigers &amp; lions counted", 1);
        assert_eq!(story.title, "Tigers & lions counted");
        assert_eq!(story.excerpt, "About the monsoon");
        assert!(!story.url.contains("utm_"), "{}", story.url);
        assert_eq!(story.published, NOW - 3600);
    }

    #[test]
    fn widely_reported_stories_lead_the_headlines() {
        let issue = Issue::new(
            vec![
                story("A", "Local cat wins prize", 1),
                story("A", "Earthquake strikes northern coast", 2),
                story("B", "Strong earthquake strikes coast of island", 2),
                story("C", "Earthquake: coast strikes back", 3),
                story("A", "Ancient history", 24 * 60),
            ],
            NOW,
        );
        let page = issue.find("", None, 0, 10, NOW);
        assert_eq!(page.total, 2);
        assert!(titles(&page)[0].contains("arthquake"), "{page:?}");
        assert_eq!(page.articles[0].also.len(), 2);
        assert_eq!(issue.find("", Some("sport"), 0, 10, NOW).total, 0);
    }

    #[test]
    fn searches_need_every_word_and_prefer_the_headline() {
        let issue = Issue::new(
            vec![story("A", "Floods in Assam", 1), story("B", "Monsoon brings floods", 30), story("C", "Cricket final", 1)],
            NOW,
        );
        let page = issue.find("latest monsoon flood news", None, 0, 10, NOW);
        assert_eq!(titles(&page), ["Monsoon brings floods", "Floods in Assam"]);
        assert_eq!(page.articles.iter().map(|a| a.in_title).collect::<Vec<_>>(), [true, false]);
        assert_eq!(issue.find("snow", None, 0, 10, NOW).total, 0);
    }

    #[test]
    fn one_subject_does_not_fill_the_headlines() {
        let mut stories: Vec<_> = {
            let about_a_storm = ["Storm hits coast", "Schools shut on storm coast", "Coast road under water in storm", "Storm: coast villagers return"];
            about_a_storm.iter().zip(["A", "B", "C", "D"]).map(|(title, source)| story(source, title, 1)).collect()
        };
        stories.extend(["Cup final tonight", "Bank cuts rates", "New comet seen"].map(|title| story("E", title, 9)));
        let page = Issue::new(stories, NOW).find("", None, 0, 4, NOW);
        assert_eq!(titles(&page).iter().filter(|title| title.to_lowercase().contains("storm")).count(), 2);
    }

    #[test]
    fn one_publisher_does_not_fill_the_page() {
        let mut stories: Vec<_> = (0..6).map(|i| story("A", &format!("Story number {i}"), 1)).collect();
        stories.extend((0..3).map(|i| story(["B", "C", "D"][i], &format!("Report {i}"), 20)));
        let page = Issue::new(stories, NOW).find("", None, 0, 5, NOW);
        assert_eq!(page.articles.iter().filter(|article| article.source == "A").count(), 2);
        assert_eq!(page.total, 9);
    }

    #[test]
    fn the_same_story_is_listed_once_with_its_other_reports() {
        let issue = Issue::new(
            vec![
                story("A", "Mine blast in Meghalaya kills nine workers", 1),
                story("B", "Nine workers killed as blast hits Meghalaya mine", 2),
                story("C", "Meghalaya names new chief secretary", 1),
            ],
            NOW,
        );
        let page = issue.find("meghalaya", None, 0, 10, NOW);
        assert_eq!(page.total, 2, "{page:?}");
        let blast = page.articles.iter().find(|article| article.title.contains("blast")).unwrap();
        assert_eq!(blast.also.len(), 1);
    }
}
