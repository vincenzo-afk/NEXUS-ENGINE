//! The search API: a minimal HTTP server exposing `GET /search?q=...` and
//! a couple of supporting endpoints, so Nexus can be queried by anything
//! that speaks HTTP (a browser extension, a web frontend, another
//! service) rather than only the CLI.
//!
//! Deliberately built on `tiny_http` rather than a full async web
//! framework: the index is loaded once, held read-only, and served from a
//! single thread per request via a small thread-per-connection loop. This
//! keeps the dependency footprint small while still being genuinely
//! concurrent enough for interactive use; a production deployment
//! fronting real traffic would put this behind a connection pool / load
//! balancer rather than scaling this process directly (see the
//! `distributed search` architecture note in the project README).

pub mod agents;
pub mod assets;
pub mod opensearch;
pub mod rate_limit;
pub mod request_queue;
pub mod result_cache;
pub mod topics;
pub mod websocket;

use crate::api::rate_limit::RateLimiter;
use crate::config::Config;
use crate::error::Result;
use crate::index::Index;
use crate::search::{self, snippet};
use crate::storage::content_cache::ContentCache;
use crate::query::{CompareOp, QueryNode};
use log::{debug, info};
use serde::Serialize;
use std::collections::{HashSet, HashMap};
use std::sync::Arc;
use std::path::PathBuf;
use tiny_http::{Header, Method, Response, Server};

/// How many `/search` requests may execute the ranking pipeline
/// concurrently before new ones queue (see `request_queue`'s doc
/// comment for why this is a separate concern from
/// `RateLimitConfig::concurrent_request_limit`, which caps concurrent
/// *connections* per client, not concurrent *expensive internal work*
/// across all clients). Not exposed as a config option yet — the search
/// pipeline is CPU-bound and fast enough on typical index sizes that
/// this is a safety net against pathological load, not a knob most
/// deployments will need to tune.
const SEARCH_QUEUE_MAX_CONCURRENT: usize = 32;
/// How long a `/search` request waits for a queue slot before giving up
/// and returning 503 rather than queueing indefinitely.
const SEARCH_QUEUE_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
use chrono::TimeZone;

/// How often the click log and personal ranking model are re-read from
/// disk. Short enough that a `nexus click` or a retraining run is
/// reflected in live search results within a couple of seconds; long
/// enough that a busy server isn't doing two disk reads per `/search`
/// request. See [`PersonalizationCache`].
const PERSONALIZATION_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Periodically-refreshed, shared cache of the click log and personal
/// ranking model used to personalize search results.
///
/// `run_search` originally reloaded both files from disk on every single
/// request. That's fine for the tiny files these start out as at
/// low-to-moderate QPS, but it's an unnecessary disk read (and
/// deserialization) per request under real load. This replaces that with
/// a `RwLock`-guarded cache, refreshed at most every
/// [`PERSONALIZATION_REFRESH_INTERVAL`], shared across all connections
/// the same way `index`/`content_cache`/`ranking` already are in
/// [`serve`]. A `nexus click` still takes effect on the *next* search in
/// practice, just not necessarily the very next millisecond.
struct PersonalizationCache {
    clicks_path: PathBuf,
    personal_model_path: PathBuf,
    state: std::sync::RwLock<(
        Arc<crate::clicks::ClickLog>,
        Arc<crate::ranking::adaptive::PersonalRankingModel>,
        std::time::Instant,
    )>,
}

impl PersonalizationCache {
    fn new(clicks_path: PathBuf, personal_model_path: PathBuf) -> Self {
        let clicks = Arc::new(crate::clicks::ClickLog::load(&clicks_path).unwrap_or_default());
        let personal_model = Arc::new(
            crate::ranking::adaptive::PersonalRankingModel::load(&personal_model_path)
                .unwrap_or_default(),
        );
        Self {
            clicks_path,
            personal_model_path,
            state: std::sync::RwLock::new((clicks, personal_model, std::time::Instant::now())),
        }
    }

    /// Returns the current click log and personal ranking model,
    /// transparently reloading from disk first if the cached copies are
    /// older than [`PERSONALIZATION_REFRESH_INTERVAL`].
    fn get(
        &self,
    ) -> (
        Arc<crate::clicks::ClickLog>,
        Arc<crate::ranking::adaptive::PersonalRankingModel>,
    ) {
        {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
            if guard.2.elapsed() < PERSONALIZATION_REFRESH_INTERVAL {
                return (Arc::clone(&guard.0), Arc::clone(&guard.1));
            }
        }
        // Cache is stale: reload outside the lock. If two requests race
        // here, both just re-read the same small files independently and
        // the last one to write wins — harmless, and cheaper than
        // serializing every request behind a reload.
        let clicks = Arc::new(crate::clicks::ClickLog::load(&self.clicks_path).unwrap_or_default());
        let personal_model = Arc::new(
            crate::ranking::adaptive::PersonalRankingModel::load(&self.personal_model_path)
                .unwrap_or_default(),
        );
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        *guard = (
            Arc::clone(&clicks),
            Arc::clone(&personal_model),
            std::time::Instant::now(),
        );
        (clicks, personal_model)
    }
}

/// One result entry in the JSON search response.
#[derive(Debug, Serialize)]
struct ApiResult {
    rank: usize,
    url: String,
    /// Local-filesystem path, for Local/Hybrid mode result cards that
    /// need the raw path (breadcrumb display, the `/open` button) rather
    /// than the `/view/...` cache-viewer URL `url` points to.
    path: String,
    title: String,
    score: f32,
    snippet: String,
    match_count: usize,
    /// Words of the query that this page does not contain.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing: Vec<String>,
    is_web: bool,
    is_onion: bool,
    /// `"fs"` or `"web"` — an explicit, self-describing companion to
    /// `is_web` for clients that would rather match on a string.
    source_type: String,
    domain: Option<String>,
    size: String,
    date: String,
    filetype: String,
    /// One-line summary of the non-baseline ranking signals that applied,
    /// e.g. "Title / filename match (+50%), Authority (+12%)".
    why: String,
    /// The full structured breakdown behind `why`, for a "why did this
    /// rank here?" expandable panel.
    explanation: Vec<crate::ranking::ExplanationReason>,
    /// Reliability signals (web results only — see the module doc
    /// comment on `ranking::reliability` for exactly what this is and
    /// isn't).
    reliability: Option<crate::ranking::reliability::ReliabilitySignals>,
}

/// What the subject of a search is, from the encyclopedia article about it.
#[derive(Debug, Serialize)]
struct Summary {
    title: String,
    text: String,
    url: String,
    /// Whether the title is the answer: "Tokyo" to "capital of japan".
    is_answer: bool,
}

/// A page of the site that was searched for by name.
#[derive(Debug, Serialize)]
struct SiteLink {
    title: String,
    url: String,
}

/// Whether the first sentence of an article says in so many words that its
/// subject is what is asked for: "Tokyo is the capital and most populous city
/// of Japan" for "capital of japan".
fn says_so(text: &str, query: &str) -> bool {
    let query = query.trim().trim_end_matches('?').to_lowercase();
    let Some((what, whose)) = query.split_once(" of ") else { return false };
    let what = what.split_whitespace().last().unwrap_or_default();
    let whose = whose.strip_prefix("the ").unwrap_or(whose);
    let words = |text: &str| crate::text::words(&text.to_lowercase()).map(|(_, word)| word.to_string()).collect::<Vec<_>>();
    let (whose, text) = (words(whose), words(text.split_inclusive(". ").next().unwrap_or_default()));
    let is = text.iter().position(|word| word == "is" || word == "are" || word == "was").unwrap_or(text.len());
    let said = text[is..].iter().position(|word| word == what).map_or(text.len(), |at| is + at);
    !whose.is_empty() && text[said..].windows(whose.len()).any(|near| near == whose)
}

/// The best pages of the site whose home page is the first result for its
/// name, for going straight there.
fn site_links(
    results: &[search::engine::SearchResult],
    index: &Index,
    search_site: impl Fn(&str) -> Vec<search::engine::SearchResult>,
) -> Vec<SiteLink> {
    const MOST: usize = 4;
    const LONGEST: usize = 48;
    let home = results.first().filter(|first| first.title_is_query);
    let Some(home) = home.and_then(|first| index.web.get(first.doc_id)) else { return Vec::new() };
    let path = |url: &str| url.split_once("://").and_then(|(_, rest)| rest.split_once('/')).map_or(String::new(), |(_, path)| path.to_string());
    if !path(&home.url).is_empty() {
        return Vec::new();
    }
    // "youtube.com/premium", not one of its millions of videos.
    let is_well_known = |page: &crate::webdoc::WebPageMeta| {
        let path = path(&page.url);
        let parts = path.trim_end_matches('/').split('/');
        // "/de/" and "/en-gb/" are for other countries.
        let is_translated = path.split('/').any(|part| part.len() == 2 || (part.len() == 5 && matches!(part.as_bytes()[2], b'-' | b'_')));
        page.pagerank > 0.0 && parts.count() <= 2 && !is_translated && !path.contains(|c: char| c.is_ascii_digit() || matches!(c, '?' | '%' | '=' | '~'))
    };
    let name = home.title.trim().to_lowercase();
    let mut links: Vec<SiteLink> = Vec::new();
    for found in search_site(crate::webdoc::site_of(&home.domain)) {
        let Some(page) = index.web.get(found.doc_id) else { continue };
        // "Careers | Example": which site it is goes without saying.
        let title = page.title.split(['|', '–', '—', '·']).flat_map(|part| part.split(" - ")).map(str::trim);
        let Some(title) = title.into_iter().find(|part| !part.is_empty() && !name.contains(&part.to_lowercase())) else { continue };
        let is_new = !links.iter().any(|link| link.title.eq_ignore_ascii_case(title));
        if path(&page.url).is_empty() || !is_new || !is_well_known(page) || title.chars().count() > LONGEST {
            continue;
        }
        links.push(SiteLink { title: title.to_string(), url: page.url.clone() });
        if links.len() == MOST {
            break;
        }
    }
    // One or two look like an accident.
    if links.len() < 3 { Vec::new() } else { links }
}

/// The article that is the answer or is named exactly like the query, if it
/// is among the first few results.
fn summarize(
    index: &Index,
    content_cache: &ContentCache,
    results: &[search::engine::SearchResult],
    query: &str,
) -> Option<Summary> {
    results.iter().take(3).enumerate().filter(|(i, r)| r.title_is_query || (*i == 0 && r.is_answer)).find_map(|(_, r)| {
        let page = index.web.get(r.doc_id)?;
        if crate::webdoc::site_of(&page.domain) != "wikipedia.org" {
            return None;
        }
        let content = content_cache.load(r.doc_id).ok()?;
        let title = page.title.trim_end_matches(" - Wikipedia").to_string();
        // What the encyclopedia puts after a number that will change.
        let text = snippet::opening(&content)?.replace("[update]", "");
        let is_answer = r.is_answer && !title.starts_with("List of") && (r.title_is_query || says_so(&text, query));
        (r.title_is_query || is_answer).then(|| Summary { title, text, url: page.url.clone(), is_answer })
    })
}

/// The full JSON response for `GET /search`.
#[derive(Debug, Serialize)]
struct ApiResponse {
    query: String,
    mode: String,
    total: usize,
    /// Of `total`, how many are local filesystem results (meaningful
    /// mainly in hybrid mode; 0 for pure Web/Tor mode, equal to `total`
    /// for pure Local mode).
    local_count: usize,
    /// Of `total`, how many are web results.
    web_count: usize,
    /// Of `total`, how many contain every word of the query.
    complete_count: usize,
    took_ms: f64,
    results: Vec<ApiResult>,
    #[serde(rename = "hasMore")]
    has_more: bool,
    /// `true` if `?rerank=1` was requested AND AI reranking actually
    /// succeeded and was applied. `false` if reranking wasn't requested,
    /// AI isn't configured, or the AI's response couldn't be validated
    /// (in which case results are in their normal ranked order, not a
    /// broken partial rerank).
    ai_reranked: bool,
    /// What the subject is, if the index has an article about exactly that.
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<Summary>,
    /// Pages of the site that the first result is the home page of.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    site_links: Vec<SiteLink>,
    /// An instant-answer card for arithmetic/unit-conversion queries
    /// (`crate::answers::try_answer`), e.g. `"2 + 2"` or
    /// `"10 km to miles"`. `null` for ordinary queries — the frontend
    /// should always render `results` regardless of whether this is
    /// present.
    #[serde(skip_serializing_if = "Option::is_none")]
    instant_answer: Option<InstantAnswerJson>,
    /// The query with misspelled words corrected, if any were.
    #[serde(skip_serializing_if = "Option::is_none")]
    did_you_mean: Option<String>,
    /// The corrected query that `results` are for, if nothing had all the
    /// words as they were typed.
    #[serde(skip_serializing_if = "Option::is_none")]
    corrected_to: Option<String>,
    /// Narrower searches suggested by what the best results are about.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    related: Vec<String>,
    /// Whether `/card` may have an answer to this query.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    card: bool,
}

#[derive(Debug, Serialize)]
struct InstantAnswerJson {
    /// Human-readable rendering, e.g. `"2 + 2 = 4"`.
    display: String,
    kind: &'static str,
}

impl From<&crate::answers::InstantAnswer> for InstantAnswerJson {
    fn from(a: &crate::answers::InstantAnswer) -> Self {
        InstantAnswerJson { display: a.to_string(), kind: a.kind() }
    }
}

#[derive(Debug, Serialize)]
struct ApiError {
    error: String,
}

/// Where to read the web interface from instead of the copy built into the
/// binary. Opt-in, so that running Nexus inside some other project that has
/// a `frontend` folder never serves that project's files.
fn frontend_override_dir() -> Option<PathBuf> {
    std::env::var_os("NEXUS_FRONTEND_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit_idx = 0;
    while value >= 1024.0 && unit_idx < UNITS.len() - 1 {
        value /= 1024.0;
        unit_idx += 1;
    }
    if unit_idx == 0 {
        format!("{} {}", bytes, UNITS[unit_idx])
    } else {
        format!("{:.1} {}", value, UNITS[unit_idx])
    }
}

fn header_value<'a>(request: &'a tiny_http::Request, name: &str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|header| header.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|header| header.value.as_str())
}

fn allowed_cors_value<'a>(origin: Option<&'a str>, allowed_origins: &[String]) -> Option<&'a str> {
    let origin = origin?;
    if allowed_origins.iter().any(|allowed| allowed == "*") {
        return Some("*");
    }
    allowed_origins
        .iter()
        .any(|allowed| allowed == origin)
        .then_some(origin)
}

fn api_key_from_headers<'a>(x_api_key: Option<&'a str>, authorization: Option<&'a str>) -> Option<&'a str> {
    x_api_key.or_else(|| {
        let (scheme, value) = authorization?.split_once(' ')?;
        scheme
            .eq_ignore_ascii_case("bearer")
            .then_some(value.trim())
            .filter(|value| !value.is_empty())
    })
}

fn constant_time_key_eq(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.as_bytes()
        .iter()
        .zip(right.as_bytes())
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

fn request_is_authorized(request: &tiny_http::Request, config: &Config) -> bool {
    if !config.security.api_require_auth {
        return true;
    }
    let supplied = api_key_from_headers(
        header_value(request, "X-API-Key"),
        header_value(request, "Authorization"),
    );
    supplied.is_some_and(|key| {
        config
            .security
            .api_keys
            .iter()
            .any(|configured| constant_time_key_eq(configured, key))
    })
}

fn is_protected_api_path(path: &str) -> bool {
    matches!(path, "/search" | "/suggest" | "/news" | "/images" | "/card" | "/facts" | "/ask" | "/metrics" | "/open" | "/view")
        || path.starts_with("/view/")
}

fn static_header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("header is always valid ASCII")
}

/// Whether a request may start a program on this machine. Browsers send
/// `Sec-Fetch-Site`; other local tools do not and are allowed.
fn may_open_files(peer: Option<&std::net::SocketAddr>, fetch_site: Option<&str>) -> bool {
    peer.is_some_and(|addr| addr.ip().to_canonical().is_loopback())
        && matches!(fetch_site, None | Some("same-origin") | Some("none"))
}

/// The filter for a `filetype` parameter, which is one extension or a
/// comma-separated list of them (`"rs,py,js"`).
fn filetype_filter(value: &str) -> Option<QueryNode> {
    let mut extensions: Vec<QueryNode> = value
        .split(',')
        .map(|ext| ext.trim().trim_start_matches('.').to_lowercase())
        .filter(|ext| !ext.is_empty())
        .map(QueryNode::FilterExt)
        .collect();
    match extensions.len() {
        0 => None,
        1 => extensions.pop(),
        _ => Some(QueryNode::Or(extensions)),
    }
}

/// The sites in a comma-separated parameter (`"docs.rs, www.w3.org"`).
/// Pasted addresses work as well as bare names.
fn site_list(value: Option<&String>) -> Vec<String> {
    /// Far more than anyone types, few enough to check for every page.
    const MAX_SITES: usize = 200;
    value
        .map_or("", String::as_str)
        .split(',')
        .filter_map(|site| {
            let site = site.trim().to_lowercase();
            let site = site.split_once("://").map_or(site.as_str(), |(_, rest)| rest);
            let site = site.split(['/', ':']).next().unwrap_or_default();
            let site = site.strip_prefix("www.").unwrap_or(site).trim_matches('.');
            (!site.is_empty()).then(|| site.to_string())
        })
        .take(MAX_SITES)
        .collect()
}

fn any_of_sites(sites: Vec<String>) -> Option<QueryNode> {
    (!sites.is_empty()).then(|| QueryNode::Or(sites.into_iter().map(QueryNode::FilterSite).collect()))
}

/// Suggests narrower searches: `subjects` that begin with the query, subjects
/// among the best results whose name contains it, and if those are few, the
/// query with a word that several results, but not the query, have in their
/// title or excerpt.
fn related_searches(query: &str, results: &[ApiResult], subjects: Vec<String>) -> Vec<String> {
    const MAX_RELATED: usize = 6;
    // Common in any text, and no help in narrowing down a search.
    const FILLER: &[&str] = &[
        "after", "also", "among", "article", "because", "before", "between", "called", "during",
        "each", "ever", "first", "found", "from", "here", "home", "including", "known", "like",
        "made", "main", "make", "many", "more", "most", "much", "name", "often", "other", "over",
        "page", "part", "several", "since", "through", "under", "until", "used", "uses", "using",
        "usually", "welcome", "well", "while", "within", "without",
    ];
    if results.len() < 3 || query.contains(['"', ':', '(', '*', '~']) {
        return Vec::new();
    }
    let query_words: HashSet<String> = crate::text::words(query).map(|(_, word)| crate::text::normalize(word)).collect();
    let mut related = subjects;
    for result in results {
        let title = crate::text::normalize(&result.title);
        let end = [" - ", " | ", " ("].iter().filter_map(|end| title.find(end)).min().unwrap_or(title.len());
        let subject = title[..end].trim();
        let words: Vec<&str> = subject.split_whitespace().collect();
        if words.len() > query_words.len()
            && words.len() <= query_words.len() + 3
            && query_words.iter().all(|word| words.contains(&word.as_str()))
            && !related.iter().any(|known| known == subject)
        {
            related.push(subject.to_string());
        }
    }
    related.truncate(MAX_RELATED);
    if related.len() >= 3 {
        return related;
    }
    // Word -> (weight, number of results, first seen)
    let mut counts: HashMap<String, (usize, usize, usize)> = HashMap::new();
    for result in results {
        let domain = result.domain.as_deref().unwrap_or_default();
        let mut seen = HashSet::new();
        for (text, weight) in [(&result.title, 3), (&result.snippet, 1)] {
            for (_, word) in crate::text::words(text) {
                let word = crate::text::normalize(word);
                let useful = word.chars().count() >= 4
                    && word.chars().all(char::is_alphabetic)
                    && !crate::text::is_stopword(&word)
                    && !crate::text::is_question_word(&word)
                    && !FILLER.contains(&word.as_str())
                    && !domain.contains(&word)
                    // "rust" and "rusts" would find the same pages.
                    && !query_words.iter().any(|q| q.starts_with(&word) || word.starts_with(q.as_str()));
                if useful && seen.insert(word.clone()) {
                    let order = counts.len();
                    let count = counts.entry(word).or_insert((0, 0, order));
                    count.0 += weight;
                    count.1 += 1;
                }
            }
        }
    }
    // Weight above the page count means at least one title has the word;
    // excerpts alone bring up too many filler words.
    let mut words: Vec<_> = counts.into_iter().filter(|(_, (weight, pages, _))| *pages >= 2 && weight > pages).collect();
    words.sort_by_key(|(_, (weight, _, order))| (std::cmp::Reverse(*weight), *order));
    let narrowed = words.into_iter().map(|(word, _)| format!("{} {word}", query.trim()));
    related.extend(narrowed.take(MAX_RELATED - related.len()));
    related
}

/// How a server is reachable, and what it may therefore show.
#[derive(Debug, Clone, Default)]
pub struct ServeOptions {
    /// Serving strangers: only crawled web pages, never local files, onion
    /// pages, metrics or anything that acts on this machine.
    pub public: bool,
    /// Header in which the proxy in front of this server reports the
    /// visitor's address. Only safe if every request comes through a proxy
    /// that sets it, which is why it has to be asked for.
    pub client_ip_header: Option<String>,
    /// Issues API keys; without it nobody can create one.
    pub key_signer: Option<agents::KeySigner>,
}

impl ServeOptions {
    fn hides(&self, path: &str) -> bool {
        self.public && (matches!(path, "/metrics" | "/open") || path.starts_with("/view/"))
    }

    fn params(&self, query: &str) -> HashMap<String, String> {
        let mut params = parse_query_string(query);
        if self.public {
            params.insert("mode".to_string(), "web".to_string());
        }
        params
    }

    /// How long search results may be kept. Those of a public server are the
    /// same for everyone until it is deployed again, which empties the cache
    /// of the network in front of it.
    fn caching(&self) -> tiny_http::Header {
        static_header(
            "Cache-Control",
            if self.public { "public, max-age=300, s-maxage=86400" } else { "no-store" },
        )
    }
}

/// Returns the client identity used by the per-client rate limiter: the
/// connection's own address, unless the operator named a proxy header.
/// Forwarding headers are otherwise ignored, as anyone can send them.
fn rate_limit_client_key(remote_addr: Option<&std::net::SocketAddr>, forwarded: Option<&str>) -> String {
    forwarded
        // The last address is the one the proxy itself saw.
        .and_then(|value| value.rsplit(',').next())
        .and_then(|address| address.trim().parse::<std::net::IpAddr>().ok())
        .or_else(|| remote_addr.map(|addr| addr.ip()))
        .map_or_else(|| "unknown".to_string(), |ip| ip.to_string())
}

/// Type-ahead suggestions for each search mode, built when first needed.
/// Kept apart so that words from local files are never suggested for a web
/// search.
#[derive(Default)]
struct Suggesters {
    all: std::sync::OnceLock<crate::autocomplete::Autocomplete>,
    web: std::sync::OnceLock<crate::autocomplete::Autocomplete>,
    local: std::sync::OnceLock<crate::autocomplete::Autocomplete>,
    tor: std::sync::OnceLock<crate::autocomplete::Autocomplete>,
}

impl Suggesters {
    fn for_mode(&self, index: &Index, mode: search::SearchMode) -> &crate::autocomplete::Autocomplete {
        use crate::autocomplete::Autocomplete;
        use search::SearchMode;
        let onion = |doc| index.web.get(doc).map(|page| page.is_onion());
        match mode {
            SearchMode::Both => self.all.get_or_init(|| Autocomplete::build(index)),
            SearchMode::Web => {
                self.web.get_or_init(|| Autocomplete::build_from(index, |doc| onion(doc) == Some(false)))
            }
            SearchMode::Local => {
                self.local.get_or_init(|| Autocomplete::build_from(index, |doc| onion(doc).is_none()))
            }
            SearchMode::Tor => {
                self.tor.get_or_init(|| Autocomplete::build_from(index, |doc| onion(doc) == Some(true)))
            }
        }
    }
}

/// Everything derived from one saved state of the index. Requests hold the
/// snapshot they started with, and cached results are dropped together with
/// the index they came from.
struct Snapshot {
    index: Index,
    suggesters: Suggesters,
    results: crate::api::result_cache::ResultCache<Arc<String>>,
    /// Names of the topics that can be searched on their own.
    topics: Vec<&'static str>,
}

impl Snapshot {
    fn new(index: Index) -> Self {
        Snapshot {
            suggesters: Suggesters::default(),
            topics: topics::available(&index),
            index,
            results: crate::api::result_cache::ResultCache::new(500, std::time::Duration::from_secs(30)),
        }
    }
}

type FileStamp = Option<(std::time::SystemTime, u64)>;

/// The index being served, replaced whenever `nexus index`, `watch` or
/// `crawl` saves a new one, so a running server never needs a restart.
struct LiveIndex {
    path: PathBuf,
    /// See [`crate::storage::load_from_disk`].
    from_disk: bool,
    current: std::sync::RwLock<Arc<Snapshot>>,
    stamp: std::sync::Mutex<FileStamp>,
}

impl LiveIndex {
    const CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

    fn stamp_of(path: &std::path::Path) -> FileStamp {
        let metadata = std::fs::metadata(path).ok()?;
        Some((metadata.modified().ok()?, metadata.len()))
    }

    fn open(path: PathBuf, from_disk: bool) -> Result<Self> {
        // Taken before loading: a save in between is then seen as a change.
        let stamp = Self::stamp_of(&path);
        let index = if crate::storage::exists(&path) {
            Self::load(&path, from_disk)?
        } else {
            Index::new()
        };
        Ok(LiveIndex {
            path,
            from_disk,
            current: std::sync::RwLock::new(Arc::new(Snapshot::new(index))),
            stamp: std::sync::Mutex::new(stamp),
        })
    }

    fn load(path: &std::path::Path, from_disk: bool) -> Result<Index> {
        if from_disk { crate::storage::load_from_disk(path) } else { crate::storage::load(path) }
    }

    fn current(&self) -> Arc<Snapshot> {
        Arc::clone(&self.current.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Loads the index file again if it has changed. The old index keeps
    /// serving while the new one loads, and stays if loading fails.
    fn refresh(&self) -> bool {
        let stamp = Self::stamp_of(&self.path);
        let mut known = self.stamp.lock().unwrap_or_else(|e| e.into_inner());
        if stamp.is_none() || *known == stamp {
            return false;
        }
        *known = stamp;
        match Self::load(&self.path, self.from_disk) {
            Ok(index) => {
                let snapshot = Arc::new(Snapshot::new(index));
                info!("serving updated index with {} documents", snapshot.index.document_count());
                *self.current.write().unwrap_or_else(|e| e.into_inner()) = snapshot;
                true
            }
            Err(e) => {
                log::warn!("keeping the previous index: cannot read the new one: {e}");
                false
            }
        }
    }

    fn follow(live: Arc<Self>) {
        std::thread::spawn(move || loop {
            std::thread::sleep(Self::CHECK_INTERVAL);
            live.refresh();
        });
    }
}

/// Starts the search API server on `bind` (e.g. `"127.0.0.1:8080"`),
/// serving from the index and configuration currently on disk. Blocks the
/// current thread forever (or until the process is killed).
pub fn serve(bind: &str, config: &Config, rate_limiter: Arc<RateLimiter>, options: ServeOptions) -> Result<()> {
    let options = Arc::new(options);
    let live = Arc::new(LiveIndex::open(config.index_path.clone(), options.public)?);
    LiveIndex::follow(Arc::clone(&live));
    let content_cache = Arc::new(ContentCache::new(config.content_cache_dir.clone()));
    let ranking = Arc::new(config.ranking.clone());

    let frontend_dir = frontend_override_dir();

    // Wired for real, into the actual request loop below (not just
    // constructed and left unused): a bounded-concurrency admission gate on
    // the expensive search path, and a Prometheus-style metrics registry.
    // The TTL+LRU cache in front of search execution lives in `Snapshot`.
    let search_queue = Arc::new(crate::api::request_queue::RequestQueue::new(
        "search",
        SEARCH_QUEUE_MAX_CONCURRENT,
    ));
    let metrics = Arc::new(crate::observability::MetricsRegistry::new());
    let personalization_cache = Arc::new(PersonalizationCache::new(
        config.clicks_path.clone(),
        config.personal_model_path.clone(),
    ));

    let news_and_more = Arc::new(crate::live::Live::from_config(config)?);

    let config = Arc::new(config.clone());

    let server = Server::http(bind)
        .map_err(|e| crate::error::NexusError::Other(format!("failed to bind {bind}: {e}")))?;

    info!("Nexus search API listening on http://{bind}");
    println!("Nexus search API listening on http://{bind}");
    println!("  GET /search?q=<query>&limit=<n>&offset=<n>");
    println!("  GET /health");
    println!("  GET /metrics");
    println!("  GET /opensearch.xml");
    if let Some(ref dir) = frontend_dir {
        println!("  Web interface: http://{bind}/ (files from {})", dir.display());
    } else {
        println!("  Web interface: http://{bind}/");
    }

    // By the time someone has typed a query, suggestions are ready.
    let first = live.current();
    std::thread::spawn(move || {
        first.suggesters.for_mode(&first.index, search::SearchMode::Web);
    });

    let first_news = Arc::clone(&news_and_more);
    std::thread::spawn(move || first_news.as_ref().as_ref().map(|live| live.news("", None, 0, 0, None).total));

    for request in server.incoming_requests() {
        let news_and_more = Arc::clone(&news_and_more);
        let snapshot = live.current();
        let content_cache = Arc::clone(&content_cache);
        let ranking = Arc::clone(&ranking);
        let rate_limiter = Arc::clone(&rate_limiter);
        let search_queue = Arc::clone(&search_queue);
        let metrics = Arc::clone(&metrics);
        let personalization_cache = Arc::clone(&personalization_cache);
        let config = Arc::clone(&config);
        let f_dir = frontend_dir.clone();
        let options = Arc::clone(&options);
        std::thread::spawn(move || {
            handle_request(
                request,
                &snapshot.index,
                &content_cache,
                &ranking,
                &rate_limiter,
                &snapshot.suggesters,
                &snapshot.results,
                &search_queue,
                &metrics,
                &personalization_cache,
                &config,
                f_dir,
                &options,
                news_and_more.as_ref().as_ref(),
                &snapshot.topics,
            );
        });
    }

    Ok(())
}

fn handle_request(
    request: tiny_http::Request,
    index: &Index,
    content_cache: &ContentCache,
    ranking: &crate::config::RankingConfig,
    rate_limiter: &RateLimiter,
    suggesters: &Suggesters,
    result_cache: &crate::api::result_cache::ResultCache<Arc<String>>,
    search_queue: &crate::api::request_queue::RequestQueue,
    metrics: &crate::observability::MetricsRegistry,
    personalization_cache: &PersonalizationCache,
    config: &Config,
    frontend_dir: Option<PathBuf>,
    options: &ServeOptions,
    live: Option<&crate::live::Live>,
    topics: &[&'static str],
) {
    metrics.counter("http_requests_total").inc();
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let path = if options.hides(path) { "/hidden" } else { path };
    debug!("request: {} {}", request.method(), url);
    // `None` for an absent or disallowed Origin, in which case no CORS
    // headers may be sent.
    let cors_value = allowed_cors_value(
        header_value(&request, "Origin"),
        &config.security.cors_allowed_origins,
    );
    let send_cors = cors_value.is_some();
    let json_header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
        .expect("static header is always valid");
    let xml_header = Header::from_bytes(
        &b"Content-Type"[..],
        &b"application/opensearchdescription+xml"[..],
    )
    .expect("static header is always valid");

    let cors_header = Header::from_bytes(
        &b"Access-Control-Allow-Origin"[..],
        cors_value.unwrap_or("null").as_bytes(),
    )
        .expect("CORS header is always valid");

    if request.method() == &Method::Options {
        let mut response = Response::empty(204);
        if send_cors {
            response = response
                .with_header(cors_header)
                .with_header(
                    Header::from_bytes(
                        &b"Access-Control-Allow-Methods"[..],
                        &b"GET, OPTIONS"[..],
                    )
                    .expect("static header is always valid"),
                )
                .with_header(
                    Header::from_bytes(
                        &b"Access-Control-Allow-Headers"[..],
                        &b"Authorization, X-API-Key"[..],
                    )
                    .expect("static header is always valid"),
                );
        }
        let _ = request.respond(response);
        return;
    }

    if agents::handles(path) {
        let client = rate_limit_client_key(
            request.remote_addr(),
            options.client_ip_header.as_deref().and_then(|name| header_value(&request, name)),
        );
        let service = agents::Service {
            index,
            content_cache,
            ranking,
            config,
            personalization_cache,
            rate_limiter,
            options,
            live,
            suggesters,
        };
        let (path, query) = (path.to_string(), query.to_string());
        return service.respond(request, &path, &query, &client);
    }

    if !matches!(request.method(), Method::Get | Method::Head) {
        let body = serde_json::to_string(&ApiError {
            error: "only GET is supported".to_string(),
        })
        .unwrap_or_default();
        let mut response = Response::from_string(body)
            .with_status_code(405)
            .with_header(json_header);
        if send_cors {
            response = response.with_header(cors_header);
        }
        let _ = request.respond(response);
        return;
    }

    if is_protected_api_path(path) && !request_is_authorized(&request, config) {
        let body = serde_json::to_string(&ApiError {
            error: "missing or invalid API key".to_string(),
        })
        .unwrap_or_default();
        let mut response = Response::from_string(body)
            .with_status_code(401)
            .with_header(json_header);
        if send_cors {
            response = response.with_header(cors_header);
        }
        let _ = request.respond(response);
        return;
    }

    let client_ip = rate_limit_client_key(
        request.remote_addr(),
        options.client_ip_header.as_deref().and_then(|name| header_value(&request, name)),
    );

    match path {
        "/metrics" => {
            let body = metrics.render_prometheus();
            let text_header = Header::from_bytes(&b"Content-Type"[..], &b"text/plain; version=0.0.4"[..])
                .expect("static header is always valid");
            let mut response = Response::from_string(body).with_header(text_header);
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
        "/health" => {
            let body = serde_json::json!({
                "status": "ok",
                "documents": if options.public { index.web.len() } else { index.document_count() },
                "web_pages": index.web.len(),
                // Whether a Tor SOCKS5 proxy is configured (config.toml's
                // [tor] enabled = true), not a live reachability probe —
                // an actual connection check to the Tor network would add
                // real latency to every /health call, which is too
                // expensive for something the frontend polls on every
                // switch into Tor mode. `nexus tor --check` does the full
                // live check when you actually want it.
                "tor_configured": config.tor.enabled && !options.public,
                "api_keys": options.key_signer.is_some() && !config.security.api_require_auth,
                // Whether /news, /images, /card and /facts work here.
                "live": live.is_some(),
                "topics": topics,
                "ai_configured": config.ai.enabled && !config.ai.api_key.is_empty(),
            })
            .to_string();
            let mut response = Response::from_string(body).with_header(json_header);
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
        "/version" => {
            // Lets an open page notice that a newer one has been released.
            let body = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "build": assets::build_id(),
            })
            .to_string();
            let mut response = Response::from_string(body)
                .with_header(json_header)
                .with_header(static_header("Cache-Control", "no-store"));
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
        "/opensearch.xml" => {
            let scheme = match header_value(&request, "X-Forwarded-Proto") {
                Some("https") => "https",
                _ => "http",
            };
            let bind = request
                .headers()
                .iter()
                .find(|h| {
                    let field_str = h.field.as_str().as_str();
                    field_str.eq_ignore_ascii_case("Host")
                })
                .and_then(|h| Some(format!("{scheme}://{}", h.value.as_str())))
                .unwrap_or_else(|| "http://localhost:8080".to_string());
            let xml = opensearch::generate_opensearch_xml(&bind);
            let mut response = Response::from_string(xml).with_header(xml_header);
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
        "/news" | "/images" | "/card" | "/facts" => {
            let (status, body) = match live {
                None => (404, r#"{"error":"live information is turned off on this server"}"#.to_string()),
                Some(_) if !rate_limiter.consume_custom(&format!("live:{client_ip}"), 30, 60, 60) => {
                    (429, r#"{"error":"rate limit exceeded, please slow down"}"#.to_string())
                }
                Some(live) => {
                    let words = || suggesters.for_mode(index, search::SearchMode::Web);
                    answer_live(live, rate_limiter, path, &options.params(query), words)
                }
            };
            // Kept shorter than search results, as news go stale.
            let caching = match (status, options.public) {
                (200, true) => "public, max-age=120, s-maxage=600, stale-while-revalidate=600",
                _ => "no-store",
            };
            let mut response = Response::from_string(body)
                .with_status_code(status)
                .with_header(json_header)
                .with_header(static_header("Cache-Control", caching));
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
        "/suggest" => {
            let params = options.params(query);
            let prefix = params.get("prefix").cloned().unwrap_or_default();
            let limit: usize = params
                .get("limit")
                .and_then(|v| v.parse().ok())
                .unwrap_or(8);
            // The same default as `/search`.
            let mode = params
                .get("mode")
                .map(|mode| search::SearchMode::from_query_param(mode))
                .unwrap_or_default();
            let suggestions = suggesters.for_mode(index, mode).suggest(&prefix, limit);

            #[derive(Serialize)]
            struct SuggestResponse {
                suggestions: Vec<String>,
            }
            let body = serde_json::to_string(&SuggestResponse { suggestions }).unwrap_or_default();
            let mut response =
                Response::from_string(body).with_header(json_header).with_header(options.caching());
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
        "/search" => {
            if !rate_limiter.consume(&client_ip, 1) {
                let body = serde_json::to_string(&ApiError {
                    error: "rate limit exceeded, please slow down".to_string(),
                })
                .unwrap_or_default();
                let mut response = Response::from_string(body)
                    .with_status_code(429)
                    .with_header(json_header);
                if send_cors {
                    response = response.with_header(cors_header);
                }
                let _ = request.respond(response);
                return;
            }

            let params = options.params(query);
            let q = params.get("q").cloned().unwrap_or_default();
            debug!("search query: '{}'", q);
            if q.trim().is_empty() {
                let body = serde_json::to_string(&ApiError {
                    error: "missing required query parameter 'q'".to_string(),
                })
                .unwrap_or_default();
                let mut response = Response::from_string(body)
                    .with_status_code(400)
                    .with_header(json_header);
                if send_cors {
                    response = response.with_header(cors_header);
                }
                let _ = request.respond(response);
                return;
            }

            if let Err(e) = rate_limiter.validate_query(&q) {
                let body = serde_json::to_string(&ApiError { error: e }).unwrap_or_default();
                let mut response = Response::from_string(body)
                    .with_status_code(400)
                    .with_header(json_header);
                if send_cors {
                    response = response.with_header(cors_header);
                }
                let _ = request.respond(response);
                return;
            }

            let bang_table = crate::bangs::BangTable::builtin();
            if let Some(bang_match) = bang_table.resolve(&q) {
                info!("bang matched: {} -> {}", bang_match.name, bang_match.url);
                let location_header =
                    match Header::from_bytes(&b"Location"[..], bang_match.url.as_bytes()) {
                        Ok(h) => h,
                        Err(_) => {
                            let body = serde_json::to_string(&ApiError {
                                error: "failed to construct redirect".to_string(),
                            })
                            .unwrap_or_default();
                            let _ = request.respond(
                                Response::from_string(body)
                                    .with_status_code(500)
                                    .with_header(json_header),
                            );
                            return;
                        }
                    };
                let mut response = Response::from_string(format!(
                    "redirecting to {} ({})",
                    bang_match.name, bang_match.url
                ))
                .with_status_code(302)
                .with_header(location_header);
                if send_cors {
                    response = response.with_header(cors_header);
                }
                let _ = request.respond(response);
                return;
            }

            // Align limit / offset parameters with frontend
            let limit: usize = params
                .get("n")
                .or_else(|| params.get("limit"))
                .and_then(|v| v.parse().ok())
                .unwrap_or(10);
            let page: usize = params
                .get("p")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            let offset: usize = params
                .get("offset")
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| page.saturating_sub(1) * limit);

            if let Err(e) = rate_limiter.validate_pagination(offset, limit) {
                let body = serde_json::to_string(&ApiError { error: e }).unwrap_or_default();
                let mut response = Response::from_string(body)
                    .with_status_code(400)
                    .with_header(json_header);
                if send_cors {
                    response = response.with_header(cors_header);
                }
                let _ = request.respond(response);
                return;
            }

            // Cache check: a hit skips ranking entirely and returns the
            // exact same serialized response a fresh search would have
            // produced (the cache key includes every parameter that
            // affects the response body, built the same way the miss
            // path below stores it).
            let cache_extra: Vec<(&str, &str)> = params
                .iter()
                .filter(|(k, _)| k.as_str() != "q" && k.as_str() != "n" && k.as_str() != "limit" && k.as_str() != "p" && k.as_str() != "offset")
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let cache_key = crate::api::result_cache::cache_key(&q, offset, limit, &cache_extra);
            if let Some(cached_body) = result_cache.get(&cache_key) {
                metrics.counter("search_cache_hits_total").inc();
                let mut response = Response::from_string(cached_body.as_str().to_string())
                    .with_header(json_header)
                    .with_header(options.caching());
                if send_cors {
                    response = response.with_header(cors_header);
                }
                let _ = request.respond(response);
                return;
            }
            metrics.counter("search_cache_misses_total").inc();

            // Admission gate: bounds how many searches run the ranking
            // pipeline concurrently, independent of how many connections
            // are open (that's `rate_limiter`'s job) — see
            // `SEARCH_QUEUE_MAX_CONCURRENT`'s doc comment.
            let _permit = match search_queue.acquire(SEARCH_QUEUE_MAX_WAIT) {
                Some(permit) => permit,
                None => {
                    metrics.counter("search_queue_timeouts_total").inc();
                    let body = serde_json::to_string(&ApiError {
                        error: "search service is at capacity, please retry shortly".to_string(),
                    })
                    .unwrap_or_default();
                    let mut response = Response::from_string(body)
                        .with_status_code(503)
                        .with_header(json_header);
                    if send_cors {
                        response = response.with_header(cors_header);
                    }
                    let _ = request.respond(response);
                    return;
                }
            };

            let _span = crate::observability::Span::start(metrics.histogram("search_latency_ms"));
            let mode =
                params.get("mode").map(|mode| search::SearchMode::from_query_param(mode)).unwrap_or_default();
            let response = correcting_typos(&q, suggesters.for_mode(index, mode), |q| {
                run_search(
                    index,
                    content_cache,
                    ranking,
                    &config.ai,
                    personalization_cache,
                    q,
                    offset,
                    limit,
                    &params,
                )
            });
            let mut http_response = match response {
                Ok(mut body) => {
                    if offset == 0 {
                        let searched = body.corrected_to.as_deref().unwrap_or(&q);
                        let subjects = suggesters.for_mode(index, mode).continuations(searched, 3);
                        body.related = related_searches(searched, &body.results, subjects);
                        body.card = live.is_some() && crate::live::cards::parse(&q).is_some();
                    }
                    let serialized = serde_json::to_string(&body).unwrap_or_default();
                    result_cache.put(cache_key, Arc::new(serialized.clone()));
                    Response::from_string(serialized)
                        .with_header(json_header)
                        .with_header(options.caching())
                }
                Err(e) => {
                    metrics.counter("search_errors_total").inc();
                    let body = serde_json::to_string(&ApiError {
                        error: e.to_string(),
                    })
                    .unwrap_or_default();
                    Response::from_string(body)
                        .with_status_code(400)
                        .with_header(json_header)
                }
            };
            if send_cors {
                http_response = http_response.with_header(cors_header);
            }
            let _ = request.respond(http_response);
        }
        "/ask" => {
            if !rate_limiter.consume(&client_ip, 1) {
                let body = serde_json::to_string(&ApiError {
                    error: "rate limit exceeded, please slow down".to_string(),
                })
                .unwrap_or_default();
                let _ = request.respond(
                    Response::from_string(body).with_status_code(429).with_header(json_header),
                );
                return;
            }

            let params = options.params(query);
            let q = params.get("q").cloned().unwrap_or_default();
            if q.trim().is_empty() {
                let body = serde_json::to_string(&ApiError {
                    error: "missing required query parameter 'q'".to_string(),
                })
                .unwrap_or_default();
                let _ = request.respond(
                    Response::from_string(body).with_status_code(400).with_header(json_header),
                );
                return;
            }

            let response = run_ask(index, content_cache, ranking, &config.ai, &q, &params);
            let http_response = match response {
                Ok(body) => Response::from_string(serde_json::to_string(&body).unwrap_or_default())
                    .with_header(json_header),
                Err(e) => {
                    let body = serde_json::to_string(&ApiError { error: e.to_string() }).unwrap_or_default();
                    Response::from_string(body).with_status_code(503).with_header(json_header)
                }
            };
            let _ = request.respond(http_response);
        }
        path if path.starts_with("/view/") => {
            let file_path_str = &path["/view/".len()..];
            if let Some(file_path) = resolve_indexed_path(index, file_path_str) {
                if let Ok(content) = std::fs::read(&file_path) {
                    let extension = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");
                    let content_type = match extension {
                        "html" | "htm" => "text/html; charset=utf-8",
                        "css" => "text/css; charset=utf-8",
                        "js" => "application/javascript; charset=utf-8",
                        "json" => "application/json; charset=utf-8",
                        "txt" | "rs" | "toml" | "py" | "c" | "cpp" | "h" | "md" | "sh" | "go" | "yaml" | "yml" => "text/plain; charset=utf-8",
                        _ => "application/octet-stream",
                    };
                    let header = Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes()).unwrap();
                    // Indexed files are untrusted. The sandbox keeps a saved
                    // web page from running scripts as if it were part of
                    // Nexus, where it could read other indexed files.
                    let mut response = Response::from_data(content)
                        .with_header(header)
                        .with_header(static_header("Content-Security-Policy", "sandbox"))
                        .with_header(static_header("X-Content-Type-Options", "nosniff"));
                    if send_cors {
                        response = response.with_header(cors_header);
                    }
                    let _ = request.respond(response);
                    return;
                }
            }
            let mut response = Response::from_string("File Not Found").with_status_code(404);
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
        "/view" => {
            // The text Nexus stored when it crawled a page.
            let params = options.params(query);
            let cached = params
                .get("url")
                .and_then(|url| index.store.id_for_path(std::path::Path::new(url)))
                .filter(|id| index.web.get(*id).is_some_and(|page| !options.public || !page.is_onion()))
                .and_then(|id| content_cache.load(id).ok());
            let mut response = match cached {
                Some(text) => Response::from_string(text),
                None => Response::from_string("No cached copy of this page.").with_status_code(404),
            }
            .with_header(static_header("Content-Type", "text/plain; charset=utf-8"))
            .with_header(static_header("X-Content-Type-Options", "nosniff"));
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
        "/open" => {
            // This starts a program on the machine running Nexus, so only
            // that machine's own user may ask for it, and not through a link
            // or image on some other website.
            if !may_open_files(request.remote_addr(), header_value(&request, "Sec-Fetch-Site")) {
                let body = serde_json::to_string(&ApiError {
                    error: "files can only be opened from the computer Nexus runs on".to_string(),
                })
                .unwrap_or_default();
                let mut response = Response::from_string(body).with_status_code(403).with_header(json_header);
                if send_cors {
                    response = response.with_header(cors_header);
                }
                let _ = request.respond(response);
                return;
            }
            let params = options.params(query);
            let requested = params.get("path").cloned().unwrap_or_default();
            if requested.is_empty() {
                let body = serde_json::to_string(&ApiError {
                    error: "missing required query parameter 'path'".to_string(),
                })
                .unwrap_or_default();
                let mut response = Response::from_string(body).with_status_code(400).with_header(json_header);
                if send_cors {
                    response = response.with_header(cors_header);
                }
                let _ = request.respond(response);
                return;
            }

            let Some(file_path) = resolve_indexed_path(index, &requested) else {
                let body = serde_json::to_string(&ApiError {
                    error: "path not found in index (only indexed local files may be opened)".to_string(),
                })
                .unwrap_or_default();
                let mut response = Response::from_string(body).with_status_code(404).with_header(json_header);
                if send_cors {
                    response = response.with_header(cors_header);
                }
                let _ = request.respond(response);
                return;
            };

            match open_in_default_app(&file_path) {
                Ok(()) => {
                    let body = serde_json::json!({"status": "opened", "path": file_path.to_string_lossy()}).to_string();
                    let mut response = Response::from_string(body).with_header(json_header);
                    if send_cors {
                        response = response.with_header(cors_header);
                    }
                    let _ = request.respond(response);
                }
                Err(e) => {
                    let body = serde_json::to_string(&ApiError { error: e }).unwrap_or_default();
                    let mut response = Response::from_string(body).with_status_code(500).with_header(json_header);
                    if send_cors {
                        response = response.with_header(cors_header);
                    }
                    let _ = request.respond(response);
                }
            }
        }
        path if assets::find(path).is_some() => {
            let asset = assets::find(path).expect("checked by the match guard");
            let content = asset.load(frontend_dir.as_deref());
            let etag = assets::etag(&content);
            let unchanged = header_value(&request, "If-None-Match") == Some(etag.as_str());
            let mut response = if unchanged {
                Response::from_data(Vec::new()).with_status_code(304)
            } else {
                Response::from_data(content.into_owned())
            }
            .with_header(static_header("Content-Type", asset.content_type))
            .with_header(static_header("ETag", &etag))
            // "no-cache" lets the browser keep the file but makes it ask
            // whether it is still current, which costs one tiny 304.
            .with_header(static_header("Cache-Control", "no-cache"))
            // Vercel empties its cache with each deployment, so it need not
            // ask. It removes this header.
            .with_header(static_header(
                "Vercel-CDN-Cache-Control",
                if options.public { "max-age=86400" } else { "no-store" },
            ))
            .with_header(static_header("X-Content-Type-Options", "nosniff"))
            .with_header(static_header("Referrer-Policy", "no-referrer"))
            .with_header(static_header(
                "Content-Security-Policy",
                assets::CONTENT_SECURITY_POLICY,
            ));
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
        _ => {
            let body = serde_json::to_string(&ApiError {
                error: format!("not found: {}", url.split('?').next().unwrap_or_default()),
            })
            .unwrap_or_default();
            let mut response = Response::from_string(body)
                .with_status_code(404)
                .with_header(json_header);
            if send_cors {
                response = response.with_header(cors_header);
            }
            let _ = request.respond(response);
        }
    }
}

/// Answers `/news`, `/images`, `/card` and `/facts` with a status and JSON.
fn answer_live<'a>(
    live: &crate::live::Live,
    rate_limiter: &RateLimiter,
    path: &str,
    params: &HashMap<String, String>,
    words: impl Fn() -> &'a crate::autocomplete::Autocomplete,
) -> (u16, String) {
    const PER_PAGE: usize = 20;
    const MAX_PAGE: usize = 50;
    let failure = |status, error: String| (status, serde_json::to_string(&ApiError { error }).unwrap_or_default());
    let query = params.get("q").map(|q| q.trim()).unwrap_or_default();
    let page = params.get("p").and_then(|p| p.parse().ok()).unwrap_or(1).clamp(1, MAX_PAGE);
    if query.is_empty() && path != "/news" {
        return failure(400, "missing required query parameter 'q'".to_string());
    }
    if let Err(e) = rate_limiter.validate_query(query) {
        return failure(400, e);
    }
    let answer = match path {
        "/news" => {
            let topic = params.get("topic").map(String::as_str).filter(|topic| !topic.is_empty());
            let found = live.news(query, topic, (page - 1) * PER_PAGE, PER_PAGE, Some(words()));
            Ok(serde_json::to_string(&found).unwrap_or_default())
        }
        "/images" => live.images(query, page),
        "/facts" => live.facts(query).map(|facts| facts.unwrap_or_else(|| "null".to_string())),
        _ => live.card(query).map(|card| card.unwrap_or_else(|| "null".to_string())),
    };
    answer.map_or_else(
        |e| {
            log::warn!("{path}: {e}");
            failure(502, "the service behind this is not answering, please try again".to_string())
        },
        |body| (200, body),
    )
}

/// Runs a search with `run`, and if no page has all the words as typed but the
/// query has a typo, the corrected search instead.
fn correcting_typos(
    query: &str,
    words: &crate::autocomplete::Autocomplete,
    run: impl Fn(&str) -> Result<ApiResponse>,
) -> Result<ApiResponse> {
    let mut found = run(query)?;
    let Some(correct) = words.correct(query) else { return Ok(found) };
    if found.complete_count == 0 {
        if let Some(mut better) = run(&correct).ok().filter(|better| better.total > 0) {
            better.query = query.to_string();
            better.corrected_to = Some(correct);
            return Ok(better);
        }
    }
    found.did_you_mean = Some(correct);
    Ok(found)
}

fn run_search(
    index: &Index,
    content_cache: &ContentCache,
    ranking: &crate::config::RankingConfig,
    ai_config: &crate::config::AiConfig,
    personalization_cache: &PersonalizationCache,
    query_str: &str,
    offset: usize,
    limit: usize,
    params: &HashMap<String, String>,
) -> Result<ApiResponse> {
    let started = std::time::Instant::now();
    let ast = crate::query::parse(query_str)?;
    // Nearly every page there is would be no answer.
    let only_excludes = match &ast {
        QueryNode::Not(_) => true,
        QueryNode::And(parts) => parts.iter().all(|part| matches!(part, QueryNode::Not(_))),
        _ => false,
    };
    if only_excludes {
        return Err(crate::error::NexusError::Other(
            "this only says what to leave out; add a word to search for".to_string(),
        ));
    }

    // Served from `personalization_cache` rather than re-read from disk
    // on every request — see that type's doc comment for the tradeoff.
    // A click recorded via `nexus click` still shows up within
    // `PERSONALIZATION_REFRESH_INTERVAL`, not necessarily on the very
    // next request.
    let (clicks, personal_model) = personalization_cache.get();
    let frequently_clicked_kind = crate::ranking::adaptive::most_frequently_clicked_kind(&clicks, index);
    let personalization = crate::search::Personalization {
        model: &personal_model,
        frequently_clicked_kind,
    };

    // Parse and apply frontend filters to search AST
    let mut filter_nodes = Vec::new();
    if let Some(filetype) = params.get("filetype") {
        filter_nodes.extend(filetype_filter(filetype));
    }
    filter_nodes.extend(any_of_sites(site_list(params.get("site"))));
    if let Some(topic) = params.get("topic").filter(|topic| !topic.is_empty()) {
        let topic = topics::find(topic).ok_or_else(|| crate::error::NexusError::Other(format!("unknown topic: {topic}")))?;
        filter_nodes.extend(any_of_sites(topic.sites.iter().map(|site| site.to_string()).collect()));
    }
    filter_nodes.extend(any_of_sites(site_list(params.get("block"))).map(|sites| QueryNode::Not(Box::new(sites))));
    let mut ranking = ranking.clone();
    ranking.preferred_domains = site_list(params.get("prefer"));
    // Someone who writes AND means every word.
    ranking.partial_matches = !query_str.split_whitespace().any(|word| word == "AND");
    let ranking = &ranking;
    if let Some(date) = params.get("date") {
        if !date.is_empty() {
            let threshold_seconds = match date.as_str() {
                "h" => Some(3600),
                "d" => Some(86400),
                "w" => Some(86400 * 7),
                "m" => Some(86400 * 30),
                "y" => Some(86400 * 365),
                _ => None,
            };
            if let Some(secs) = threshold_seconds {
                filter_nodes.push(QueryNode::FilterModified(CompareOp::LessThan, secs));
            }
        }
    }

    let combined_ast = if filter_nodes.is_empty() {
        ast
    } else {
        let mut and_children = vec![ast];
        and_children.extend(filter_nodes);
        QueryNode::And(and_children)
    };

    let mode = params
        .get("mode")
        .map(|s| search::SearchMode::from_query_param(s))
        .unwrap_or_default();

    let outcome = search::search_personalized(
        index,
        &combined_ast,
        ranking,
        offset,
        limit,
        Some(&clicks),
        mode,
        &personalization,
        Some(&crate::entity::SearchContext::current_os()),
    );
    let mut results = outcome.results;
    let (mut total, mut local_count, mut web_count) = (outcome.total, outcome.local_count, outcome.web_count);
    let mut complete_count = outcome.complete_count;
    // Pages that happen to have the same numbers on them add nothing to
    // "5 miles in km".
    let instant_answer = crate::answers::try_answer(query_str);
    if instant_answer.as_ref().is_some_and(|answer| crate::answers::is_complete(answer, query_str)) {
        results.retain(|result| result.title_is_query);
        web_count = results.iter().filter(|result| result.is_web).count();
        (total, complete_count, local_count) = (results.len(), results.len(), results.len() - web_count);
    }
    let took_ms_pre_rerank = started.elapsed().as_secs_f64() * 1000.0;

    let terms: HashSet<String> = crate::query::collect_terms(&combined_ast);

    let rerank_requested = params.get("rerank").map(|v| v == "1" || v == "true").unwrap_or(false);
    let mut ai_reranked = false;
    if rerank_requested {
        if let Ok(Some(client)) = crate::ai::LlmClient::from_config(ai_config) {
            let candidates: Vec<crate::ai::RerankCandidate> = results
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let web_meta = index.web.get(r.doc_id);
                    let content = match web_meta {
                        Some(_) => content_cache.load(r.doc_id).ok(),
                        None => std::fs::read_to_string(&r.path).ok(),
                    };
                    let snippet = content
                        .as_deref()
                        .map(|c| snippet::generate_from_content(c, &terms).text)
                        .unwrap_or_default();
                    crate::ai::RerankCandidate { id: i, title: r.file_name.clone(), snippet }
                })
                .collect();

            if let Ok(order) = crate::ai::rerank(&client, query_str, &candidates) {
                let original = std::mem::take(&mut results);
                results = order.into_iter().map(|i| original[i].clone()).collect();
                ai_reranked = true;
            }
            // On any rerank error (network failure, malformed response),
            // `results` is left in its original order — reranking is a
            // best-effort enhancement, never a hard requirement for
            // search to return results.
        }
    }
    let took_ms = if rerank_requested { started.elapsed().as_secs_f64() * 1000.0 } else { took_ms_pre_rerank };

    let summary = if offset == 0 { summarize(index, content_cache, &results, query_str) } else { None };
    // A word that is on every other page takes too long to look for twice.
    let site_links = if offset == 0 && total < 20_000 && !params.contains_key("site") {
        site_links(&results, index, |site| {
            let within = QueryNode::And(vec![combined_ast.clone(), QueryNode::FilterSite(site.to_string())]);
            search::search_personalized(
                index, &within, ranking, 0, 50, None, mode, &personalization,
                Some(&crate::entity::SearchContext::current_os()),
            )
            .results
        })
    } else {
        Vec::new()
    };
    let results = results
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let web_meta = index.web.get(r.doc_id);
            let metadata = index.store.get(r.doc_id);
            let content = match web_meta {
                Some(_) => content_cache.load(r.doc_id).ok(),
                None => std::fs::read_to_string(&r.path).ok(),
            };
            let snippet_text = content
                .map(|c| {
                    // Saved pages start with their title, which the result
                    // already shows above the excerpt.
                    let body = c.trim_start();
                    let body = web_meta.and_then(|_| body.strip_prefix(r.file_name.trim())).unwrap_or(body);
                    snippet::generate_from_content(body, &terms).text.replace("[update]", "")
                })
                .unwrap_or_default();

            let extension = metadata.map(|m| m.extension.clone()).unwrap_or_default();
            let size_bytes = metadata.map(|m| m.size_bytes).unwrap_or(0);
            let size_str = human_bytes(size_bytes);
            let date_str = chrono::Utc.timestamp_opt(r.modified_unix, 0)
                .single()
                .map(|dt| dt.format("%Y-%m-%d").to_string())
                .unwrap_or_default();

            let url = if web_meta.is_some() {
                r.path.to_string_lossy().to_string()
            } else {
                format!("/view/{}", urlencoding::encode(&r.path.to_string_lossy()))
            };

            let reliability = web_meta.map(|m| {
                crate::ranking::reliability::compute(m, m.in_degree(), index.web.len(), ranking)
            });

            ApiResult {
                rank: offset + i + 1,
                url,
                path: r.path.to_string_lossy().to_string(),
                title: r.file_name.clone(),
                score: r.score,
                snippet: snippet_text,
                match_count: r.match_count,
                missing: r.missing.clone(),
                is_web: r.is_web,
                is_onion: r.is_onion,
                source_type: if r.is_web { "web".to_string() } else { "fs".to_string() },
                domain: web_meta.map(|m| m.domain.clone()),
                size: size_str,
                date: date_str,
                filetype: extension,
                why: r.explanation.summary_line(),
                reliability,
                explanation: r.explanation.reasons(),
            }
        })
        .collect::<Vec<_>>();

    let has_more = offset + results.len() < total;

    Ok(ApiResponse {
        query: query_str.to_string(),
        mode: format!("{:?}", mode).to_lowercase(),
        total,
        local_count,
        web_count,
        complete_count,
        took_ms,
        results,
        has_more,
        ai_reranked,
        summary,
        site_links,
        instant_answer: instant_answer.as_ref().map(InstantAnswerJson::from),
        did_you_mean: None,
        corrected_to: None,
        related: Vec::new(),
        card: false,
    })
}

#[derive(Debug, Serialize)]
struct AskSource {
    id: usize,
    title: String,
    url: String,
    cited: bool,
}

#[derive(Debug, Serialize)]
struct AskResponse {
    query: String,
    answer: String,
    sources: Vec<AskSource>,
    ungrounded_sentences_dropped: usize,
    ai_reranked: bool,
    took_ms: f64,
}

/// Handles `GET /ask`: retrieves candidates the same way `/search` does,
/// optionally reranks them, then asks the configured LLM for a
/// citation-grounded summary. Returns `Err` (surfaced as HTTP 503, "AI
/// unavailable" rather than "your search is broken") if AI isn't
/// configured or the LLM call itself fails — a missing/failed AI feature
/// should never look like a generic server error.
fn run_ask(
    index: &Index,
    content_cache: &ContentCache,
    ranking: &crate::config::RankingConfig,
    ai_config: &crate::config::AiConfig,
    query_str: &str,
    params: &HashMap<String, String>,
) -> Result<AskResponse> {
    let started = std::time::Instant::now();

    let Some(client) = crate::ai::LlmClient::from_config(ai_config)? else {
        return Err(crate::error::NexusError::Other(
            "AI features aren't configured on this server (set [ai] enabled = true and api_key in config.toml)".to_string(),
        ));
    };

    let mode = params
        .get("mode")
        .map(|s| search::SearchMode::from_query_param(s))
        .unwrap_or_default();
    let use_rerank = params.get("rerank").map(|v| v == "1" || v == "true").unwrap_or(false);

    let ast = crate::query::parse(query_str)?;
    let candidate_limit = ai_config.rerank_top_n.max(ai_config.summary_max_sources);
    let outcome = search::search(index, &ast, ranking, 0, candidate_limit, None, mode, Some(&crate::entity::SearchContext::current_os()));

    if outcome.results.is_empty() {
        return Ok(AskResponse {
            query: query_str.to_string(),
            answer: String::new(),
            sources: Vec::new(),
            ungrounded_sentences_dropped: 0,
            ai_reranked: false,
            took_ms: started.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let terms: HashSet<String> = crate::query::collect_terms(&ast);
    let load_content = |r: &search::engine::SearchResult| -> Option<String> {
        if index.web.get(r.doc_id).is_some() {
            content_cache.load(r.doc_id).ok()
        } else {
            std::fs::read_to_string(&r.path).ok()
        }
    };

    let mut ordered: Vec<&search::engine::SearchResult> = outcome.results.iter().collect();
    let mut ai_reranked = false;

    if use_rerank {
        let candidates: Vec<crate::ai::RerankCandidate> = ordered
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let snippet = load_content(r)
                    .as_deref()
                    .map(|c| snippet::generate_from_content(c, &terms).text)
                    .unwrap_or_default();
                crate::ai::RerankCandidate { id: i, title: r.file_name.clone(), snippet }
            })
            .collect();
        if let Ok(order) = crate::ai::rerank(&client, query_str, &candidates) {
            ordered = order.into_iter().map(|i| ordered[i]).collect();
            ai_reranked = true;
        }
    }

    let sources: Vec<crate::ai::SummarySource> = ordered
        .iter()
        .take(ai_config.summary_max_sources)
        .enumerate()
        .map(|(i, r)| {
            let snippet = load_content(r)
                .as_deref()
                .map(|c| snippet::generate_from_content(c, &terms).text)
                .unwrap_or_default();
            crate::ai::SummarySource {
                id: i + 1,
                title: r.file_name.clone(),
                snippet,
                url_or_path: r.path.to_string_lossy().to_string(),
            }
        })
        .collect();

    let summary = crate::ai::summarize(&client, query_str, &sources)?;

    let ask_sources = sources
        .iter()
        .map(|s| AskSource {
            id: s.id,
            title: s.title.clone(),
            url: s.url_or_path.clone(),
            cited: summary.cited_source_ids.contains(&s.id),
        })
        .collect();

    Ok(AskResponse {
        query: query_str.to_string(),
        answer: summary.text,
        sources: ask_sources,
        ungrounded_sentences_dropped: summary.ungrounded_sentences_dropped,
        ai_reranked,
        took_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Resolves a `/view/` or `/open` path parameter to an actual filesystem
/// path — but only if that exact path is already present in the index as
/// a local (non-web) document.
///
/// This is the path-traversal protection for both endpoints: rather than
/// attempting to sanitize an arbitrary attacker-controlled path string
/// (blocklisting `..`, symlink checks, etc. — an easy category of bugs to
/// get subtly wrong), only paths that are already known-good (because
/// they came from indexing a real, explicitly-added folder) are ever
/// served or opened. A request for `/view/%2Fetc%2Fpasswd` or
/// `/open?path=../../etc/passwd` simply won't match anything in the
/// index and gets a 404, regardless of how the traversal is encoded.
fn resolve_indexed_path(index: &Index, raw_path_param: &str) -> Option<PathBuf> {
    let decoded = urlencoding::decode(raw_path_param).ok()?;
    if decoded.contains("..") {
        return None;
    }
    let candidate = PathBuf::from(decoded.as_ref());
    let doc_id = index.store.id_for_path(&candidate)?;
    let metadata = index.store.get(doc_id)?;
    if index.web.get(doc_id).is_some() {
        // It's a web document (its "path" is a URL, not a filesystem
        // path) — never valid for /view or /open.
        return None;
    }
    if metadata.path.exists() && metadata.path.is_file() {
        Some(metadata.path.clone())
    } else {
        None
    }
}

/// Opens `path` in the OS's default application for its file type.
fn open_in_default_app(path: &std::path::Path) -> std::result::Result<(), String> {
    let launcher = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        // Not `cmd /C start`: cmd would run whatever follows an `&` in a
        // file name as a command.
        "explorer"
    } else if cfg!(target_os = "android") {
        "termux-open"
    } else {
        "xdg-open"
    };
    let result = std::process::Command::new(launcher).arg(path).spawn();

    match result {
        Ok(mut child) => {
            // Don't block the request thread waiting for the opened
            // application to exit (a text editor or browser can stay
            // open indefinitely) — just confirm the launcher command
            // itself started successfully, then let it run detached.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(())
        }
        Err(e) => Err(format!("failed to launch default application: {e}")),
    }
}

fn parse_query_string(query: &str) -> std::collections::HashMap<String, String> {
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, DocumentMetadata};

    fn index_with_local_file() -> (Index, PathBuf) {
        let dir = std::env::temp_dir().join(format!("nexus-api-test-{}-{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("notes.txt");
        std::fs::write(&file_path, "hello from a real indexed file").unwrap();

        let mut index = Index::new();
        let metadata = DocumentMetadata {
            path: file_path.clone(),
            file_name: "notes.txt".to_string(),
            extension: "txt".to_string(),
            size_bytes: 30,
            modified_unix: 0,
            token_count: 0,
            acl: crate::entity::Acl::public(),
        };
        index.index_document(Document {
            metadata,
            content: "hello from a real indexed file".to_string(),
        });

        (index, file_path)
    }

    fn index_web_document(index: &mut Index, url: &str, title: &str, content: &str) -> crate::document::DocId {
        let doc_id = index.index_document(Document {
            metadata: DocumentMetadata {
                path: PathBuf::from(url),
                file_name: title.to_string(),
                extension: "html".to_string(),
                size_bytes: content.len() as u64,
                modified_unix: 0,
                token_count: 0,
                acl: crate::entity::Acl::public(),
            },
            content: content.to_string(),
        });
        let domain = url::Url::parse(url).unwrap().host_str().unwrap().to_string();
        index.web.insert(
            doc_id,
            crate::webdoc::WebPageMeta {
                url: url.to_string(),
                domain,
                title: title.to_string(),
                meta_description: String::new(),
                lang: None,
                author: None,
                content_type: "html".to_string(),
                fetched_unix: 0,
                etag: None,
                last_modified: None,
                redirect_chain: Vec::new(),
                simhash: 0,
                depth: 0,
                outgoing: Vec::new(),
                incoming: Vec::new(),
                pagerank: 0.0,
                spam_score: 0.0,
                policy_flag: None,
            },
        );
        doc_id
    }

    #[test]
    fn answers_are_shown_only_if_the_article_says_so() {
        let tokyo = "Tokyo, officially the Tokyo Metropolis, is the capital and most populous city of Japan. It is large.";
        assert!(says_so(tokyo, "capital of japan"));
        assert!(says_so(tokyo, "What is the capital of Japan?"));
        assert!(!says_so(tokyo, "capital of korea"));
        assert!(!says_so("This is a song written in 1984 by two authors.", "author of 1984"));
        assert!(!says_so(tokyo, "tokyo"));
    }

    #[test]
    fn resolves_a_path_that_is_actually_indexed() {
        let (index, file_path) = index_with_local_file();
        let resolved = resolve_indexed_path(&index, &file_path.to_string_lossy());
        assert_eq!(resolved, Some(file_path.clone()));
        std::fs::remove_dir_all(file_path.parent().unwrap()).ok();
    }

    #[test]
    fn rejects_path_traversal_attempts() {
        let (index, file_path) = index_with_local_file();
        // Even if an attacker guesses the real indexed path's directory
        // and appends a traversal sequence, the literal ".." check plus
        // the "must match an indexed path exactly" rule both reject it.
        let traversal = format!("{}/../../../etc/passwd", file_path.parent().unwrap().display());
        assert!(resolve_indexed_path(&index, &traversal).is_none());
        assert!(resolve_indexed_path(&index, "../../../etc/passwd").is_none());
        assert!(resolve_indexed_path(&index, "/etc/passwd").is_none());
        std::fs::remove_dir_all(file_path.parent().unwrap()).ok();
    }

    #[test]
    fn rejects_paths_not_present_in_the_index() {
        let (index, file_path) = index_with_local_file();
        let sibling = file_path.parent().unwrap().join("not-indexed.txt");
        std::fs::write(&sibling, "not part of the index").unwrap();
        assert!(resolve_indexed_path(&index, &sibling.to_string_lossy()).is_none());
        std::fs::remove_dir_all(file_path.parent().unwrap()).ok();
    }

    #[test]
    fn rejects_web_document_paths() {
        let mut index = Index::new();
        let metadata = DocumentMetadata {
            path: PathBuf::from("https://example.com/page"),
            file_name: "Example Page".to_string(),
            extension: "html".to_string(),
            size_bytes: 10,
            modified_unix: 0,
            token_count: 0,
            acl: crate::entity::Acl::public(),
        };
        let doc_id = index.index_document(Document {
            metadata,
            content: "web content".to_string(),
        });
        index.web.insert(
            doc_id,
            crate::webdoc::WebPageMeta {
                url: "https://example.com/page".to_string(),
                domain: "example.com".to_string(),
                title: "Example Page".to_string(),
                meta_description: String::new(),
                lang: None,
                author: None,
                content_type: "html".to_string(),
                fetched_unix: 0,
                etag: None,
                last_modified: None,
                redirect_chain: Vec::new(),
                simhash: 0,
                depth: 0,
                outgoing: Vec::new(),
                incoming: Vec::new(),
                pagerank: 0.0,
                spam_score: 0.0,
                policy_flag: None,
            },
        );

        assert!(resolve_indexed_path(&index, "https://example.com/page").is_none());
    }

    #[test]
    fn empty_path_param_is_rejected() {
        let index = Index::new();
        assert!(resolve_indexed_path(&index, "").is_none());
    }

    #[test]
    fn live_search_personalizes_before_the_requested_page_is_selected() {
        let mut index = Index::new();
        let ordinary_id = index_web_document(
            &mut index,
            "https://example.com/a",
            "Ordinary Rust",
            "rust ownership borrowing",
        );
        let preferred_id = index_web_document(
            &mut index,
            "https://example.edu/z",
            "Academic Rust",
            "rust ownership borrowing",
        );
        let work_dir = std::env::temp_dir().join(format!(
            "nexus-api-personalization-test-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&work_dir).unwrap();
        let model_path = work_dir.join("personal-ranking.json");
        let mut model = crate::ranking::adaptive::PersonalRankingModel::new();
        let ordinary_features = crate::ranking::adaptive::Features {
            is_edu_or_gov_domain: false,
            source_matches_frequently_clicked_kind: false,
            recency_normalized: 0.0,
            base_score_normalized: 0.5,
        };
        let preferred_features = crate::ranking::adaptive::Features {
            is_edu_or_gov_domain: true,
            ..ordinary_features
        };
        for _ in 0..100 {
            model.train_one(&ordinary_features, 0.0);
            model.train_one(&preferred_features, 1.0);
        }
        model.save(&model_path).unwrap();
        let personalization = PersonalizationCache::new(
            work_dir.join("clicks.nxc"),
            model_path,
        );
        let response = run_search(
            &index,
            &ContentCache::new(work_dir.join("content-cache")),
            &crate::config::RankingConfig::default(),
            &crate::config::AiConfig::default(),
            &personalization,
            "rust",
            0,
            1,
            &HashMap::from([("mode".to_string(), "web".to_string())]),
        )
        .unwrap();

        assert_eq!(response.total, 2);
        assert_eq!(response.results.len(), 1);
        assert_eq!(response.results[0].title, "Academic Rust");
        assert_ne!(ordinary_id, preferred_id);
        std::fs::remove_dir_all(work_dir).ok();
    }

    #[test]
    fn cors_allows_only_configured_origins_or_an_explicit_wildcard() {
        let allowed = vec!["https://search.example".to_string()];
        assert_eq!(
            allowed_cors_value(Some("https://search.example"), &allowed),
            Some("https://search.example")
        );
        assert_eq!(allowed_cors_value(Some("https://other.example"), &allowed), None);
        assert_eq!(allowed_cors_value(None, &allowed), None);
        assert_eq!(
            allowed_cors_value(Some("https://other.example"), &["*".to_string()]),
            Some("*")
        );
    }

    #[test]
    fn api_key_parsing_accepts_only_supported_header_forms() {
        assert_eq!(api_key_from_headers(Some("key"), Some("Bearer ignored")), Some("key"));
        assert_eq!(api_key_from_headers(None, Some("Bearer key")), Some("key"));
        assert_eq!(api_key_from_headers(None, Some("Basic key")), None);
        assert_eq!(api_key_from_headers(None, Some("Bearer   ")), None);
        assert!(constant_time_key_eq("expected", "expected"));
        assert!(!constant_time_key_eq("expected", "different"));
        assert!(!constant_time_key_eq("short", "longer"));
    }

    #[test]
    fn protected_paths_exclude_health_and_frontend_assets() {
        assert!(is_protected_api_path("/search"));
        assert!(is_protected_api_path("/view/tmp-file"));
        assert!(!is_protected_api_path("/health"));
        assert!(!is_protected_api_path("/app.js"));
    }

    #[test]
    fn server_picks_up_a_newly_saved_index_and_survives_a_broken_one() {
        let dir = std::env::temp_dir().join(format!("nexus-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bin");
        let live = LiveIndex::open(path.clone(), false).unwrap();
        assert_eq!(live.current().index.document_count(), 0);
        assert!(!live.refresh(), "nothing saved yet");

        let (index, file) = index_with_local_file();
        crate::storage::save(&index, &path).unwrap();
        let before = live.current();
        assert!(live.refresh());
        assert_eq!(live.current().index.document_count(), 1);
        assert_eq!(before.index.document_count(), 0, "running requests keep their snapshot");
        assert!(!live.refresh(), "unchanged file is not loaded again");

        std::fs::write(&path, b"not an index").unwrap();
        assert!(!live.refresh());
        assert_eq!(live.current().index.document_count(), 1);
        let _ = std::fs::remove_file(file);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn web_suggestions_never_contain_words_from_local_files() {
        let (mut index, file) = index_with_local_file();
        index_web_document(&mut index, "https://example.com/", "Hello page", "hedgehog hello");
        let suggesters = Suggesters::default();
        let suggest = |mode| suggesters.for_mode(&index, mode).suggest("h", 10);
        assert_eq!(suggest(search::SearchMode::Web), ["hedgehog", "hello"]);
        assert_eq!(suggest(search::SearchMode::Local), ["hello"]);
        assert!(suggest(search::SearchMode::Tor).is_empty());
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn only_the_local_user_may_open_files() {
        let local: std::net::SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let mapped: std::net::SocketAddr = "[::ffff:127.0.0.1]:5000".parse().unwrap();
        let phone: std::net::SocketAddr = "192.168.1.20:5000".parse().unwrap();
        assert!(may_open_files(Some(&local), None));
        assert!(may_open_files(Some(&mapped), Some("same-origin")));
        assert!(!may_open_files(Some(&local), Some("cross-site")));
        assert!(!may_open_files(Some(&phone), Some("same-origin")));
        assert!(!may_open_files(None, None));
    }

    #[test]
    fn filetype_parameter_accepts_one_or_several_extensions() {
        assert_eq!(filetype_filter(" , "), None);
        assert_eq!(filetype_filter(".PDF"), Some(QueryNode::FilterExt("pdf".into())));
        assert_eq!(
            filetype_filter("rs, py"),
            Some(QueryNode::Or(vec![
                QueryNode::FilterExt("rs".into()),
                QueryNode::FilterExt("py".into()),
            ]))
        );
    }

    #[test]
    fn rate_limit_identity_is_the_peer_unless_a_proxy_header_is_configured() {
        let peer: std::net::SocketAddr = "192.0.2.9:44321".parse().unwrap();
        assert_eq!(rate_limit_client_key(Some(&peer), None), "192.0.2.9");
        assert_eq!(rate_limit_client_key(None, None), "unknown");
        assert_eq!(rate_limit_client_key(Some(&peer), Some("1.2.3.4, 198.51.100.7")), "198.51.100.7");
        assert_eq!(rate_limit_client_key(Some(&peer), Some("not an address")), "192.0.2.9");
    }

    #[test]
    fn public_servers_hide_local_files_and_machine_access() {
        let public = ServeOptions { public: true, ..Default::default() };
        let private = ServeOptions::default();
        for path in ["/open", "/metrics", "/view/C%3A%5Cnotes.txt"] {
            assert!(public.hides(path) && !private.hides(path), "{path}");
        }
        for path in ["/", "/search", "/suggest", "/view", "/health"] {
            assert!(!public.hides(path), "{path}");
        }
        assert_eq!(public.params("q=a&mode=local")["mode"], "web");
        assert_eq!(private.params("q=a&mode=local")["mode"], "local");
    }

    #[test]
    fn one_site_does_not_fill_the_first_page() {
        let mut index = Index::new();
        for page in 0..8 {
            let url = format!("https://www{page}.big.example/{page}");
            index_web_document(&mut index, &url, "Language", "language language language guide");
        }
        for host in ["one.example", "two.example", "three.example"] {
            index_web_document(&mut index, &format!("https://{host}/"), "Language", "language language and other words");
        }
        let dir = std::env::temp_dir().join(format!("nexus-spread-{}", std::process::id()));
        let personalization = PersonalizationCache::new(dir.join("clicks"), dir.join("model"));
        let sites = |params: &[(&str, &str)], offset| -> Vec<String> {
            let params = params.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            let response = run_search(
                &index,
                &ContentCache::new(dir.join("cache")),
                &crate::config::RankingConfig::default(),
                &crate::config::AiConfig::default(),
                &personalization,
                "language",
                offset,
                5,
                &params,
            )
            .unwrap();
            response.results.into_iter().map(|r| crate::webdoc::site_of(&r.domain.unwrap()).to_string()).collect()
        };
        let first = sites(&[], 0);
        assert_eq!(first.iter().filter(|site| *site == "big.example").count(), 2, "{first:?}");
        // Nothing is lost, only moved to later pages.
        assert_eq!(first.len() + sites(&[], 5).len() + sites(&[], 10).len(), 11);
        // Asking for the site, or preferring it, shows as much of it as fits.
        assert_eq!(sites(&[("site", "big.example")], 0), ["big.example"; 5]);
        assert_eq!(sites(&[("prefer", "big.example")], 0), ["big.example"; 5]);
    }

    #[test]
    fn sites_can_be_blocked_preferred_or_selected_as_a_group() {
        let mut index = Index::new();
        for host in ["a.example", "b.example", "sub.c.example"] {
            index_web_document(&mut index, &format!("https://{host}/"), "Rust", "rust ownership borrowing");
        }
        let dir = std::env::temp_dir().join(format!("nexus-sites-{}", std::process::id()));
        let personalization = PersonalizationCache::new(dir.join("clicks"), dir.join("model"));
        let domains = |name: &str, value: &str| -> Vec<String> {
            run_search(
                &index,
                &ContentCache::new(dir.join("cache")),
                &crate::config::RankingConfig::default(),
                &crate::config::AiConfig::default(),
                &personalization,
                "rust",
                0,
                10,
                &HashMap::from([(name.to_string(), value.to_string())]),
            )
            .unwrap()
            .results
            .into_iter()
            .map(|result| result.domain.unwrap())
            .collect()
        };
        assert_eq!(domains("block", "https://www.a.example/page, c.example"), ["b.example"]);
        assert_eq!(domains("prefer", "c.example")[0], "sub.c.example");
        assert_eq!(domains("prefer", "b.example")[0], "b.example");
        assert_eq!(domains("site", "a.example,b.example").len(), 2);
        assert_eq!(domains("site", " , ").len(), 3);
        assert!(domains("topic", "recipes").is_empty());
    }
}
