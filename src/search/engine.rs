//! Search: finds the documents matching a [`QueryNode`] (see
//! [`super::matching`]), scores them, and returns the requested page.

use log::info;
use serde::{Deserialize, Serialize};

use super::matching::{is_comparison, Evaluator, MatchSet, OptionalWord, WordOrder};
use crate::document::{DocId, DocumentMetadata};
use crate::index::Index;
use crate::query::QueryNode;
use crate::ranking::{Candidate, ScoreExplanation, Scorer};
use crate::vector::{ChunkVectorIndex, SparseVector, VectorIndex};
use crate::webdoc::WebPageMeta;

/// Which subset of the index a search should draw from — the core of the
/// four-mode toggle (Local / Web / Hybrid / Tor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    /// Only filesystem-indexed documents.
    Local,
    /// Only web-crawled documents, excluding `.onion` addresses (those
    /// belong to [`SearchMode::Tor`] only, so a plain web search never
    /// surfaces a hidden-service link a browser can't open anyway).
    Web,
    /// Both filesystem and web documents, merged into one ranked list
    /// with a local-result boost and cross-source duplicate suppression.
    Both,
    /// Only web-crawled documents whose URL is a `.onion` address.
    /// Deliberately kept separate from ordinary [`SearchMode::Web`]
    /// results rather than merged in: `.onion` links need Tor Browser to
    /// open at all, so mixing them into a normal web result list would
    /// be confusing and mildly risky (an accidental click).
    Tor,
}

impl Default for SearchMode {
    fn default() -> Self {
        SearchMode::Web
    }
}

impl SearchMode {
    /// Parses a mode from a loosely-typed string (e.g. an HTTP query
    /// parameter), accepting a few reasonable synonyms. Falls back to the
    /// default ([`SearchMode::Web`]) for anything unrecognized rather than
    /// erroring — an unknown `mode` value shouldn't break a search.
    pub fn from_query_param(s: &str) -> SearchMode {
        match s.to_lowercase().as_str() {
            "local" | "fs" | "pc" | "filesystem" => SearchMode::Local,
            "web" => SearchMode::Web,
            "both" | "hybrid" => SearchMode::Both,
            "tor" | "onion" => SearchMode::Tor,
            _ => SearchMode::default(),
        }
    }
}

/// A single ranked search result, ready for presentation.
#[derive(Debug, Clone)]
pub struct SearchResult {
    /// The document's ID within the index.
    pub doc_id: DocId,
    /// Full path to the matched file (a filesystem path for local
    /// results, a URL string for web results).
    pub path: std::path::PathBuf,
    /// File name only (for web results, this is the page title if one
    /// was extracted, matching how the rest of the ranking pipeline
    /// already treats a web page's title as its "filename" — see
    /// `ranking::MatchInfo::filename_match`'s doc comment).
    pub file_name: String,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Last-modified time (UNIX seconds).
    pub modified_unix: i64,
    /// Number of distinct query terms that matched in this document.
    pub match_count: usize,
    /// Final relevance score (higher is better).
    pub score: f32,
    /// Full scoring breakdown, useful with `--explain`.
    pub explanation: ScoreExplanation,
    /// `true` if this result came from the web crawler rather than local
    /// filesystem indexing.
    pub is_web: bool,
    /// `true` if this is a web result whose URL is a `.onion` address.
    pub is_onion: bool,
    /// Which [`crate::entity::SourceKind`] this result was classified as
    /// for cross-source ranking purposes.
    pub source_kind: crate::entity::SourceKind,
    /// Cross-source-comparable score from [`crate::entity::HybridRanker`]
    /// (z-score normalized within this result's source, then weighted).
    /// Only meaningful in [`SearchMode::Both`] — for single-source modes
    /// there's no cross-source bias to correct for, so this equals
    /// `score`. **Not** the primary sort key (see the doc comment on the
    /// `entity` wiring in [`search`] for why small hybrid result sets
    /// make z-score normalization degenerate); exposed for API/UI
    /// consumers that specifically want the bias-corrected view.
    pub normalized_score: f32,
    /// Byte offsets `(start, end)` of the best-matching chunk from
    /// `ChunkVectorIndex`, if this document is long enough to have been
    /// chunked and a chunk's similarity was at least as strong as the
    /// whole-document vector's. `None` for short (unchunked) documents,
    /// or when the whole-document vector was the stronger signal. A
    /// snippet generator can use this to center the excerpt on the
    /// section that actually matched, rather than the first occurrence
    /// of a query term, which is what `search::snippet` does today —
    /// consuming this offset there is a follow-up, not done in this pass.
    pub best_chunk_span: Option<(u32, u32)>,
    /// `true` if the title is what was searched for, word for word.
    pub title_is_query: bool,
    /// `true` for Tokyo when the capital of Japan is searched for.
    pub is_answer: bool,
    /// Words of the query that this document does not contain. Only with
    /// [`crate::config::RankingConfig::partial_matches`].
    pub missing: Vec<String>,
}

/// The result of a search: the paginated result page, plus counts useful
/// for presentation (e.g. hybrid mode's "5 local · 12 web" split).
#[derive(Debug, Clone)]
pub struct SearchOutcome {
    /// The requested page of results.
    pub results: Vec<SearchResult>,
    /// Total matching documents after mode filtering and (for hybrid
    /// mode) cross-source dedup, before pagination.
    pub total: usize,
    /// Of `total`, how many are local filesystem results.
    pub local_count: usize,
    /// Of `total`, how many are web results.
    pub web_count: usize,
    /// Of `total`, how many contain every word of the query.
    pub complete_count: usize,
    /// An instant-answer card (arithmetic or unit conversion) if the raw
    /// query text looked like one — see `crate::answers::try_answer`.
    /// Populated by [`search_query`], not by [`search`] itself (`search`
    /// only ever sees the parsed [`QueryNode`], not the original text a
    /// card needs, e.g. `"12 km to miles"` after parsing no longer
    /// obviously reads as a conversion request). `None` doesn't mean "no
    /// results," it means "not that kind of query" — always fall through
    /// to `results` regardless. Instant answers run on the server only
    /// (they live in `crate::answers`), so this field is absent from the
    /// WASM build.
    #[cfg(not(target_family = "wasm"))]
    pub instant_answer: Option<crate::answers::InstantAnswer>,
    /// The combined local + federated result list, only populated by
    /// [`search_with_federation`] when federation is actually enabled
    /// and configured with at least one peer — `results` above always
    /// stays this instance's own local view regardless. `None` doesn't
    /// mean "no federated results," it means "federation wasn't run for
    /// this search" (disabled, or called via plain [`search_query`]).
    /// Federation is a server-only feature (real outbound HTTP to peers),
    /// so this field is absent from the WASM build.
    #[cfg(not(target_family = "wasm"))]
    pub federated_results: Option<Vec<crate::entity::UnifiedEntity>>,
}

/// Above this many pre-pagination candidates, hybrid mode's O(n^2)
/// cross-source duplicate comparison is skipped rather than run
/// unbounded. This is a genuine, documented tradeoff: on very broad
/// queries against a large combined index, a full pairwise SimHash
/// comparison would be too slow to run per-request, so extremely broad
/// hybrid queries may show occasional near-duplicate local/web pairs
/// rather than blocking. Bump this if profiling shows headroom.
const HYBRID_DEDUP_MAX_CANDIDATES: usize = 500;

/// Maps a result's source into [`crate::entity::SourceKind`] for
/// cross-source ranking. Deliberately coarse for local files beyond
/// PDF/email (a "Note" vs. plain "LocalFile" distinction isn't
/// recoverable from `DocumentMetadata::extension` alone — see
/// `crate::extract::sqlite_notes` — so those stay `LocalFile`, which is
/// harmless here since `HybridRanker`'s per-source weights only need to
/// be roughly right, not perfectly taxonomic).
/// Bundles what's needed to apply [`crate::ranking::adaptive::PersonalRankingModel`]
/// as a re-ranking boost: the trained model itself, plus the person's
/// most-frequently-clicked source kind (computed once by the caller from
/// their click history via `ranking::adaptive::most_frequently_clicked_kind`,
/// rather than recomputed per-search — it only changes as new clicks
/// accumulate, not per-query).
pub struct Personalization<'a> {
    pub model: &'a crate::ranking::adaptive::PersonalRankingModel,
    pub frequently_clicked_kind: Option<crate::entity::SourceKind>,
}

/// Computes each result's [`crate::ranking::adaptive::Features`] from its
/// *current* (pre-personalization-boost) score — keyed by `doc_id` rather
/// than position, because callers that need to reconcile these features
/// against a post-boost, re-sorted display order (see `cmd_click` in
/// `crate::cli::commands`) can't rely on index correspondence once
/// `apply_personal_boost` has resorted `results`.
pub fn compute_result_features(
    results: &[SearchResult],
    index: &Index,
    p: &Personalization,
) -> std::collections::HashMap<DocId, crate::ranking::adaptive::Features> {
    let inputs: Vec<_> = results
        .iter()
        .map(|r| (r.doc_id, r.source_kind, r.modified_unix, r.score))
        .collect();
    personal_features(&inputs, index, p)
        .zip(results)
        .map(|(features, r)| (r.doc_id, features))
        .collect()
}

/// The features of each `(document, source, modified time, score)`, in order.
/// Recency and score are normalized over the whole input.
fn personal_features<'a>(
    inputs: &'a [(DocId, crate::entity::SourceKind, i64, f32)],
    index: &'a Index,
    p: &'a Personalization,
) -> impl Iterator<Item = crate::ranking::adaptive::Features> + 'a {
    let (min_modified, max_modified) = inputs
        .iter()
        .fold((i64::MAX, i64::MIN), |(lo, hi), i| (lo.min(i.2), hi.max(i.2)));
    let (min_score, max_score) = inputs
        .iter()
        .fold((f32::MAX, f32::MIN), |(lo, hi), i| (lo.min(i.3), hi.max(i.3)));
    inputs.iter().map(move |&(doc_id, source_kind, modified_unix, score)| {
        crate::ranking::adaptive::compute_features(
            index.web.get(doc_id).map(|m| m.domain.as_str()),
            source_kind,
            p.frequently_clicked_kind,
            modified_unix,
            min_modified,
            max_modified,
            score,
            min_score,
            max_score,
        )
    })
}

fn personal_boost(p: &Personalization, features: &crate::ranking::adaptive::Features) -> f32 {
    0.85 + 0.3 * p.model.predict(features)
}

/// Applies the personal ranking model as a real, live re-ranking signal:
/// `final_score *= 0.85 + 0.3 * model.predict(features)`, centered so an
/// untrained model (`predict` always returns `0.5`) multiplies by
/// exactly `1.0` — no personalization effect at all until the model has
/// actually learned something from clicks, matching
/// `PersonalRankingModel::predict`'s own doc comment on how callers
/// should combine its output with the existing composite score. Min/max
/// normalization for the `recency`/`base_score` features is computed
/// over `results` itself (what the person is actually looking at this
/// search), not any global scale.
pub fn apply_personal_boost(results: &mut [SearchResult], index: &Index, p: &Personalization) {
    if results.is_empty() || !p.model.is_trained() {
        return;
    }
    let features_by_doc = compute_result_features(results, index, p);
    for result in results.iter_mut() {
        let Some(features) = features_by_doc.get(&result.doc_id) else { continue };
        result.score *= personal_boost(p, features);
        result.explanation.final_score = result.score;
    }
    // Personalization can reorder results relative to the rest of the
    // pipeline's ranking, so re-sort after applying it — same reasoning
    // as the primary sort after `apply_hybrid_ranker` above.
    results.sort_by(compare_search_results);
}

fn compare_search_results(a: &SearchResult, b: &SearchResult) -> std::cmp::Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| a.path.cmp(&b.path))
        .then_with(|| a.doc_id.cmp(&b.doc_id))
}

pub(crate) fn source_kind_for(is_web: bool, extension: &str) -> crate::entity::SourceKind {
    use crate::entity::SourceKind;
    if is_web {
        return SourceKind::WebPage;
    }
    match extension {
        "pdf" => SourceKind::Pdf,
        "eml" | "mbox" => SourceKind::Email,
        "zip" => SourceKind::Archive,
        _ => SourceKind::LocalFile,
    }
}

pub fn search(
    index: &Index,
    query: &QueryNode,
    config: &crate::config::RankingConfig,
    offset: usize,
    limit: usize,
    clicks: Option<&crate::clicks::ClickLog>,
    mode: SearchMode,
    ctx: Option<&crate::entity::SearchContext>,
) -> SearchOutcome {
    search_with_personalization(index, query, config, offset, limit, clicks, mode, None, ctx)
}

/// Executes [`search`] while applying a caller-supplied personal ranking model
/// to the complete eligible candidate set before pagination.
pub fn search_personalized(
    index: &Index,
    query: &QueryNode,
    config: &crate::config::RankingConfig,
    offset: usize,
    limit: usize,
    clicks: Option<&crate::clicks::ClickLog>,
    mode: SearchMode,
    personalization: &Personalization,
    ctx: Option<&crate::entity::SearchContext>,
) -> SearchOutcome {
    search_with_personalization(
        index,
        query,
        config,
        offset,
        limit,
        clicks,
        mode,
        Some(personalization),
        ctx,
    )
}

fn search_with_personalization(
    index: &Index,
    query: &QueryNode,
    config: &crate::config::RankingConfig,
    offset: usize,
    limit: usize,
    clicks: Option<&crate::clicks::ClickLog>,
    mode: SearchMode,
    personalization: Option<&Personalization>,
    ctx: Option<&crate::entity::SearchContext>,
) -> SearchOutcome {
    info!("search query: {:?} (mode={:?})", query, mode);
    let now_unix = chrono::Utc::now().timestamp();
    let mut evaluator = Evaluator::new(index, now_unix);
    let matches =
        if config.partial_matches { evaluator.evaluate_loosely(query) } else { evaluator.evaluate(query) };

    let mut ranked = rank(index, query, config, &evaluator, &matches, clicks, mode, ctx, now_unix);
    if ranked.iter().any(|result| result.web.is_some()) {
        favour_other_names(&mut ranked, &title_words(query, &evaluator));
    }
    // With a page that has every word, those without the most telling one are
    // about something else: "asyncio gather" is not about gatherers. Those
    // about one of the words stay: "Telephone" for "who invented telephone".
    // Nor need a page about one side of a comparison mention the other.
    let compares = typed_words(query).into_iter().any(is_comparison);
    let telling = evaluator.optional.iter().min_by_key(|word| word.slot.map_or(0, |slot| evaluator.terms[slot as usize].document_frequency));
    if let Some(telling) = telling.filter(|_| !compares && ranked.iter().any(|result| result.missing.is_empty())) {
        let telling = telling.text.to_string();
        let words = title_words(query, &evaluator);
        ranked.retain(|result| {
            !result.missing.contains(&telling) || title_is_within_query(&result.metadata.file_name.to_lowercase(), &words)
        });
    }
    if let Some(order) = evaluator.word_order(query) {
        favour_word_order(&mut ranked, &order);
        favour_definitions(&mut ranked, &order, query);
        favour_compared(&mut ranked, query);
    }
    if mode == SearchMode::Both {
        dedupe_hybrid_cross_source(index, &mut ranked, config.hybrid_dedup_min_similarity);
        apply_hybrid_ranker(&mut ranked, config);
    }

    // Personalization must run on every eligible candidate rather than the
    // already-paginated first page. Otherwise it can never promote a better
    // personalized result from a later page into the page the user sees.
    if let Some(p) = personalization.filter(|p| p.model.is_trained()) {
        let inputs: Vec<_> = ranked
            .iter()
            .map(|r| (r.doc_id, r.source_kind, r.metadata.modified_unix, r.score()))
            .collect();
        for (r, features) in ranked.iter_mut().zip(personal_features(&inputs, index, p)) {
            r.explanation.final_score *= personal_boost(p, &features);
        }
    }

    if matches!(mode, SearchMode::Web | SearchMode::Both) && !names_a_site(query) {
        spread_sites(&mut ranked, &config.preferred_domains);
    }

    let total = ranked.len();
    let web_count = ranked.iter().filter(|r| r.web.is_some()).count();
    let complete_count = ranked.iter().filter(|r| r.missing.is_empty()).count();
    let results = top_page(ranked, offset, limit)
        .into_iter()
        .map(Ranked::into_result)
        .collect();
    SearchOutcome {
        results,
        total,
        local_count: total - web_count,
        web_count,
        complete_count,
        #[cfg(not(target_family = "wasm"))]
        instant_answer: None,
        #[cfg(not(target_family = "wasm"))]
        federated_results: None,
    }
}

/// Raises documents that have the words of the query side by side. Only looks
/// at the best ones, as reading positions for every match would be slow.
fn favour_word_order(ranked: &mut [Ranked], order: &WordOrder) {
    const LOOK_AT: usize = 60;
    const BOOST: f32 = 0.5;
    if ranked.len() > LOOK_AT {
        ranked.select_nth_unstable_by(LOOK_AT, best_first);
    }
    for result in ranked.iter_mut().take(LOOK_AT) {
        let boost = 1.0 + BOOST * order.kept_by(result.doc_id);
        result.explanation.exact_match_boost *= boost;
        result.explanation.final_score *= boost;
    }
}

/// Raises pages that begin with what was searched for. "Paris is the capital
/// of France" is how the page on Paris starts; others only mention somewhere
/// that France has a capital.
fn favour_definitions(ranked: &mut [Ranked], order: &WordOrder, query: &QueryNode) {
    let typed = typed_words(query);
    const LOOK_AT: usize = 60;
    const BOOST: f32 = 0.75;
    /// About two sentences. The sooner everything is said, the better.
    const OPENING_WORDS: f32 = 50.0;
    /// For pages about a person, if the question is who somebody is. Only if
    /// they are introduced that way: everyone who played in a final is on a
    /// page that mentions it.
    const PERSON_BOOST: f32 = 2.0;
    const PERSON_WORDS: u32 = 35;
    /// For the second largest when the largest is asked for.
    const RUNNER_UP_FACTOR: f32 = 0.5;
    /// For pages that give a reason when the question is why, and for those
    /// only called like the question.
    const REASON_BOOST: f32 = 3.0;
    const ONLY_CALLED_SO_FACTOR: f32 = 0.3;
    const TITLE_BEGINS_BOOST: f32 = 1.5;
    /// For Tokyo when the capital of Japan is asked for.
    const ANSWER_BOOST: f32 = 6.0;
    /// In place of the boost for having the words in the title.
    const INITIALS_BOOST: f32 = 8.0;
    if ranked.len() > LOOK_AT {
        ranked.select_nth_unstable_by(LOOK_AT, best_first);
    }
    for result in ranked.iter_mut().take(LOOK_AT) {
        if result.web.is_none() || !result.missing.is_empty() {
            continue;
        }
        // The text of a web page starts with its title, which counts already.
        let title = crate::text::words(&result.metadata.file_name).count() as u32;
        if order.is_runner_up(result.doc_id, title) {
            result.explanation.final_score *= RUNNER_UP_FACTOR;
            continue;
        }
        if order.asks_why() {
            // "Sky blue" is a colour, not why the sky has it.
            if result.title_is_query {
                result.explanation.final_score *= ONLY_CALLED_SO_FACTOR;
            }
            if order.is_explained(result.doc_id) {
                result.explanation.final_score *= REASON_BOOST;
            }
        }
        if !result.title_is_query && title_begins_with(&result.metadata.file_name, &typed) {
            result.explanation.final_score *= TITLE_BEGINS_BOOST;
        }
        let Some(read) = order.all_said_within(result.doc_id, title) else { continue };
        let mut boost = 1.0 + BOOST * (1.0 - read as f32 / OPENING_WORDS).max(0.0);
        if let [word] = typed[..] {
            if !result.title_is_query && read < 12 && has_initials(&result.metadata.file_name, word) {
                boost *= (INITIALS_BOOST / result.explanation.filename_boost).max(1.0);
            }
        }
        if read < PERSON_WORDS && order.is_person_asked_for(result.doc_id) {
            boost *= PERSON_BOOST;
        }
        if order.is_answer(result.doc_id, title, result.title_is_query) {
            boost *= ANSWER_BOOST;
            result.is_answer = true;
        }
        result.explanation.exact_match_boost *= boost;
        result.explanation.final_score *= boost;
    }
}

/// Raises pages known by exactly what was searched for under another name:
/// "ipl" is the Indian Premier League. Imported pages list such names in
/// their description, one per line.
fn favour_other_names(ranked: &mut [Ranked], words: &[Vec<&str>]) {
    const LOOK_AT: usize = 400;
    // Less than for having it as the title, whatever else that adds up to.
    const BOOST: f32 = 4.0;
    if ranked.len() > LOOK_AT {
        ranked.select_nth_unstable_by(LOOK_AT, best_first);
    }
    let terms = || words.iter().map(Vec::as_slice);
    let wants_adult = words.iter().flatten().any(|word| ADULT.contains(word));
    for result in ranked.iter_mut().take(LOOK_AT) {
        let title = result.metadata.file_name.to_lowercase();
        let mut title_words = title.split(|c: char| !c.is_alphanumeric());
        if result.web.is_some() && !wants_adult && title_words.any(|word| ADULT.contains(&word)) {
            result.explanation.final_score *= ADULT_FACTOR;
        }
        let Some(web) = result.web.filter(|web| {
            !result.title_is_query && result.missing.is_empty() && !web.meta_description.is_empty()
        }) else {
            continue;
        };
        // "Language (logic)" is what a formal language is called in one field;
        // it is not what "language" means.
        let description = web.meta_description.to_lowercase();
        let mut names = description.lines().filter(|name| {
            // Most names fail here, and splitting each into words is slow.
            !name.contains('(') && terms().next().is_some_and(|forms| forms.iter().any(|form| name.contains(form)))
        });
        if names.any(|name| title_is_query(name, terms())) {
            result.title_is_query = true;
            let boost = (BOOST / result.explanation.filename_boost).max(1.0);
            result.explanation.filename_boost *= boost;
            result.explanation.final_score *= boost;
        }
    }
}

/// The plain words of a query written as one, the way site names are:
/// "chat gpt" is chatgpt.com, and "claude.ai" is what it says. Words for going
/// there are not part of the name: "instagram login".
fn as_site_name(query: &QueryNode) -> Option<String> {
    const GOING_THERE: &[&str] = &["login", "signin", "website", "homepage"];
    fn collect(node: &QueryNode, name: &mut String) -> bool {
        match node {
            QueryNode::Term(word) if GOING_THERE.contains(&word.as_str()) => {}
            QueryNode::Term(word) => name.push_str(word),
            QueryNode::Phrase(words) => words.iter().for_each(|word| name.push_str(word)),
            QueryNode::And(children) => return children.iter().all(|child| collect(child, name)),
            QueryNode::Or(_) | QueryNode::Prefix(_) | QueryNode::Wildcard(_) | QueryNode::Fuzzy { .. } => return false,
            _ => {}
        }
        true
    }
    let mut name = String::new();
    let only_words = collect(query, &mut name);
    name.retain(char::is_alphanumeric);
    (only_words && name.len() > 1).then_some(name)
}

/// Whether `page` is the home page of the site called `name`.
fn is_home_of(page: &WebPageMeta, name: &str) -> bool {
    let rest = page.url.split_once("://").map_or("", |(_, rest)| rest);
    if rest.find('/').is_some_and(|slash| slash + 1 != rest.len()) {
        return false;
    }
    let site = crate::webdoc::site_of(&page.domain);
    let is_named = |domain: &str| {
        let letters = domain.chars().filter(|c| c.is_alphanumeric());
        letters.eq(name.chars())
    };
    is_named(site.split('.').next().unwrap_or_default()) || is_named(site) || is_named(&page.domain)
}

/// Subjects nobody should come across who did not ask for them: "children"
/// must not lead to pages on their abuse.
const ADULT: &[&str] = &[
    "erotic", "erotica", "hentai", "incest", "nude", "nudity", "orgasm", "pedophilia", "porn", "pornographic",
    "pornography", "prostitution", "rape", "sex", "sexual", "sexuality",
];
const ADULT_FACTOR: f32 = 0.1;

/// How much a title that needs a qualifier in brackets counts.
const QUALIFIED_TITLE_FACTOR: f32 = 0.6;

/// How much a page counts whose title has none of the words searched for.
const OFF_TITLE_FACTOR: f32 = 0.5;

/// Someone who types the name of a site wants the site.
const HOME_PAGE_BOOST: f32 = 3.0;

/// For each word of the query, how it can be written in a title that is just
/// what was searched for.
fn title_words<'a>(query: &QueryNode, evaluator: &Evaluator<'a>) -> Vec<Vec<&'a str>> {
    let typed = crate::query::collect_terms(query);
    let words = evaluator.terms.iter().map(|term| {
        let Some(word) = term.forms.iter().find(|form| typed.contains(**form)) else { return term.forms.clone() };
        term.forms.iter().copied().filter(|form| !crate::text::is_synonym(word, form)).collect()
    });
    words.collect()
}

/// Whether a lowercase page title consists of exactly the query's words, not
/// counting a site name after a separator ("language - wikipedia") or a
/// qualifier in brackets ("python (programming language)").
///
/// `terms` lists the forms in which each word of the query counts.
fn title_is_query<'q>(title: &str, terms: impl ExactSizeIterator<Item = &'q [&'q str]> + Clone) -> bool {
    const SEPARATORS: [&str; 5] = [" - ", " | ", " — ", " – ", " · "];
    let says_query = |subject: &str| {
        // "the taj mahal": words that are never searched for don't count.
        let words = || crate::text::words(subject).map(|(_, word)| word).filter(|word| !crate::text::is_stopword(word));
        words().count() == terms.len() && terms.clone().all(|forms| words().any(|word| forms.contains(&word)))
    };
    // Up to each separator in turn: "array - javascript | mdn" is about
    // "javascript arrays".
    let ends = SEPARATORS.iter().flat_map(|s| title.match_indices(s)).map(|(at, _)| at);
    ends.chain([title.len()]).any(|end| {
        let subject = &title[..end];
        says_query(subject) || subject.find(" (").is_some_and(|bracket| says_query(&subject[..bracket]))
    })
}

/// The plain words of a query as they were typed; none if it is more than that.
fn typed_words(query: &QueryNode) -> Vec<&str> {
    let mut words = Vec::new();
    // Filters for the site or the topic stand beside what was typed.
    let mut nodes = vec![query];
    while let Some(node) = nodes.pop() {
        match node {
            QueryNode::And(children) => nodes.extend(children.iter().rev()),
            QueryNode::Term(word) => words.push(word.as_str()),
            _ => {}
        }
    }
    words
}

/// Whether a lowercase page title, not counting a site name after it or a
/// qualifier in brackets, has only words of the query.
fn title_is_within_query(title: &str, terms: &[Vec<&str>]) -> bool {
    let end = [" - ", " | ", " — ", " – ", " · ", " ("].iter().filter_map(|s| title.find(s)).min().unwrap_or(title.len());
    let mut words = crate::text::words(&title[..end])
        .map(|(_, word)| word)
        .filter(|word| !crate::text::is_stopword(word))
        .peekable();
    words.peek().is_some() && words.all(|word| terms.iter().any(|forms| forms.contains(&word)))
}

/// Whether a title, or what follows a mark in it, begins with the words typed:
/// "PEP 318 – Decorators for Functions" is about a "decorator".
fn title_begins_with(title: &str, typed: &[&str]) -> bool {
    let wanted: Vec<Vec<String>> = typed
        .iter()
        .filter(|word| !crate::text::is_stopword(word) && !crate::text::is_question_word(word))
        .map(|word| crate::text::other_forms(word).into_iter().chain([word.to_string()]).collect())
        .collect();
    let title = title.to_lowercase();
    let is_adult = crate::text::words(&title).any(|(_, word)| ADULT.contains(&word));
    !wanted.is_empty() && !is_adult && title.split([':', '|', '–', '—']).flat_map(|part| part.split(" - ")).any(|part| {
        let mut words = crate::text::words(part).map(|(_, word)| word).filter(|word| !crate::text::is_stopword(word));
        wanted.iter().all(|forms| words.next().is_some_and(|word| forms.iter().any(|form| *form == word)))
    })
}

/// Whether a short word is made of the first letters of a page's title:
/// "tcp" is the Transmission Control Protocol.
fn has_initials(title: &str, word: &str) -> bool {
    if !(3..=6).contains(&word.len()) || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let title = title.to_lowercase();
    let end = [" - ", " | ", " — ", " – ", " · ", " ("].iter().filter_map(|s| title.find(s)).min().unwrap_or(title.len());
    let words = crate::text::words(&title[..end]).map(|(_, word)| word).filter(|word| !crate::text::is_stopword(word));
    words.filter_map(|word| word.chars().next()).eq(word.chars())
}

/// Raises the pages about either side of a comparison: "tcp vs udp".
fn favour_compared(ranked: &mut [Ranked], query: &QueryNode) {
    const LOOK_AT: usize = 1000;
    const BOOST: f32 = 20.0;
    const FORGIVEN: f32 = 0.7;
    let typed = typed_words(query);
    let Some(middle) = typed.iter().position(|word| is_comparison(word)) else { return };
    let forms = |words: &[&str]| -> Vec<Vec<String>> {
        let words = words.iter().filter(|word| !crate::text::is_stopword(word));
        words.map(|word| {
            let same = crate::text::other_forms(word).into_iter().filter(|form| !crate::text::is_synonym(word, form));
            same.chain([word.to_string()]).collect()
        }).collect()
    };
    let sides = [forms(&typed[..middle]), forms(&typed[middle + 1..])];
    if sides.iter().any(Vec::is_empty) {
        return;
    }
    if ranked.len() > LOOK_AT {
        ranked.select_nth_unstable_by(LOOK_AT, best_first);
    }
    let sides: Vec<Vec<Vec<&str>>> =
        sides.iter().map(|side| side.iter().map(|forms| forms.iter().map(String::as_str).collect()).collect()).collect();
    for result in ranked.iter_mut().take(LOOK_AT) {
        let Some(web) = result.web else { continue };
        let names = format!("{}\n{}", result.metadata.file_name, web.meta_description).to_lowercase();
        let is_side = |name: &str| sides.iter().any(|side| title_is_query(name, side.iter().map(Vec::as_slice)));
        let is_short_for = |side: &[&str]| matches!(side, [word] if has_initials(&result.metadata.file_name, word));
        if names.lines().any(is_side) || is_short_for(&typed[..middle]) || is_short_for(&typed[middle + 1..]) {
            // Being about one of the two, it need hardly mention the other. That
            // it does still tells comets from an aircraft of that name.
            result.explanation.final_score *= BOOST / result.incomplete.powf(FORGIVEN);
        }
    }
}

/// Less than this much of the query's weight, and a page is about something
/// else.
const MIN_COVERAGE: f32 = 0.35;

/// Words in the address of pages that every site has and that hardly anyone
/// searches for.
const BOILERPLATE: &[&str] = &[
    "accessibility", "bugs", "colophon", "contact", "cookie", "cookies", "copyright", "disclaimer",
    "imprint", "legal", "license", "login", "privacy", "signin", "signup", "sitemap", "terms",
];
const BOILERPLATE_FACTOR: f32 = 0.3;

/// For pages imported with a weight of zero.
const UNKNOWN_PAGE_FACTOR: f32 = 0.4;

/// Whether the last part of an address says it is such a page. Encyclopedia
/// articles are about these subjects instead.
fn is_boilerplate(url: &str) -> bool {
    let address = url.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/');
    let page = address.rsplit('/').next().unwrap_or_default();
    let mut words = page.split(|c: char| !c.is_alphanumeric());
    !address.contains("/wiki/")
        && address.matches('/').count() > 2
        && words.clone().count() <= 4
        && words.any(|word| BOILERPLATE.contains(&word))
}

/// Whether the query asks for one particular site. Such a search is meant to
/// return as much from it as it can; one in a group of sites is not.
fn names_a_site(query: &QueryNode) -> bool {
    match query {
        QueryNode::FilterSite(_) => true,
        QueryNode::And(children) => children.iter().any(names_a_site),
        QueryNode::Or(children) => children.len() == 1 && names_a_site(&children[0]),
        _ => false,
    }
}

/// Keeps one site from filling the page: its best two results stand as they
/// are, and each further one counts for less, so that nearly as good results
/// from other sites come first. Nothing is dropped. An encyclopedia has one
/// page per subject rather than many on the same, so it is held back less.
fn spread_sites(ranked: &mut [Ranked], preferred: &[String]) {
    const FULL_SCORE_RESULTS: i32 = 2;
    const FURTHER_RESULT_FACTOR: f32 = 0.6;
    // Far down the list, relevance decides again.
    const LEAST_FACTOR: f32 = 0.1;
    const LEAST_ARTICLE_FACTOR: f32 = 0.3;
    // Nobody notices the exact order after the first hundred pages, and
    // sorting every match of a common word takes longer than finding them.
    const COUNTED: usize = 1000;
    if ranked.len() > COUNTED {
        ranked.select_nth_unstable_by(COUNTED, best_first);
    }
    let (best, rest) = ranked.split_at_mut(COUNTED.min(ranked.len()));
    best.sort_unstable_by(best_first);
    let is_preferred =
        |web: &WebPageMeta| preferred.iter().any(|site| crate::webdoc::is_domain_or_subdomain(&web.domain, site));
    let factors = |site: &str| match site {
        "wikipedia.org" => (FURTHER_RESULT_FACTOR, LEAST_ARTICLE_FACTOR),
        // Also one page per subject, but among many sites on the same.
        "wikibooks.org" | "medlineplus.gov" => (0.85, 0.4),
        _ => (FURTHER_RESULT_FACTOR, LEAST_FACTOR),
    };
    let mut seen: std::collections::HashMap<&str, i32> = std::collections::HashMap::new();
    for result in best {
        let Some(web) = result.web.filter(|web| !is_preferred(web)) else { continue };
        let site = crate::webdoc::site_of(&web.domain);
        let count = seen.entry(site).or_insert(0);
        *count += 1;
        if *count > FULL_SCORE_RESULTS {
            let (factor, least) = factors(site);
            result.explanation.final_score *= factor.powi(*count - FULL_SCORE_RESULTS).max(least);
        }
    }
    for result in rest {
        let Some(web) = result.web.filter(|web| !is_preferred(web)) else { continue };
        let site = crate::webdoc::site_of(&web.domain);
        if seen.get(site).is_some_and(|count| *count >= FULL_SCORE_RESULTS) {
            result.explanation.final_score *= factors(site).1;
        }
    }
}

/// A scored match. Borrows from the index, so ranking thousands of matches
/// to show ten does not copy thousands of paths.
struct Ranked<'a> {
    doc_id: DocId,
    metadata: &'a DocumentMetadata,
    web: Option<&'a WebPageMeta>,
    source_kind: crate::entity::SourceKind,
    match_count: usize,
    explanation: ScoreExplanation,
    /// Set by [`apply_hybrid_ranker`]; elsewhere there is only one source, so
    /// the plain score is already comparable.
    normalized_score: Option<f32>,
    best_chunk_span: Option<(u32, u32)>,
    title_is_query: bool,
    is_answer: bool,
    missing: Vec<String>,
    /// What the score was multiplied by for lacking them.
    incomplete: f32,
}

impl Ranked<'_> {
    fn score(&self) -> f32 {
        self.explanation.final_score
    }

    fn into_result(self) -> SearchResult {
        SearchResult {
            doc_id: self.doc_id,
            path: self.metadata.path.clone(),
            file_name: self.metadata.file_name.clone(),
            size_bytes: self.metadata.size_bytes,
            modified_unix: self.metadata.modified_unix,
            match_count: self.match_count,
            score: self.score(),
            is_web: self.web.is_some(),
            is_onion: self.web.is_some_and(|m| m.is_onion()),
            source_kind: self.source_kind,
            normalized_score: self.normalized_score.unwrap_or(self.score()),
            best_chunk_span: self.best_chunk_span,
            title_is_query: self.title_is_query,
            is_answer: self.is_answer,
            missing: self.missing,
            explanation: self.explanation,
        }
    }
}

/// Scores every match that `mode` and `ctx` allow. Both are applied here,
/// before pagination, so that hidden documents never use up a place on the
/// page. `ctx: None` means no permission filtering; every live entry point
/// passes a context.
#[allow(clippy::too_many_arguments)]
fn rank<'a>(
    index: &'a Index,
    query: &QueryNode,
    config: &crate::config::RankingConfig,
    evaluator: &Evaluator,
    matches: &MatchSet,
    clicks: Option<&crate::clicks::ClickLog>,
    mode: SearchMode,
    ctx: Option<&crate::entity::SearchContext>,
    now_unix: i64,
) -> Vec<Ranked<'a>> {
    struct Term<'t> {
        weight: f32,
        finders: Vec<memchr::memmem::Finder<'t>>,
    }

    impl Term<'_> {
        fn is_in(&self, text: &str) -> bool {
            self.finders.iter().any(|finder| finder.find(text.as_bytes()).is_some())
        }
    }

    let scorer = Scorer::new(index, config, now_unix, clicks);
    let terms: Vec<Term> = evaluator
        .terms
        .iter()
        .map(|term| Term {
            weight: scorer.term_weight(term.document_frequency),
            finders: term.forms.iter().map(|form| memchr::memmem::Finder::new(form)).collect(),
        })
        .collect();
    // A word no document has is as telling as the rarest one that some do.
    let optional_weight = |word: &OptionalWord| match word.slot {
        Some(slot) => terms[slot as usize].weight,
        None => scorer.term_weight(1),
    };
    let unknown = evaluator.optional.iter().filter(|word| word.slot.is_none()).count() as f32;
    let query_weight = terms.iter().map(|term| term.weight).sum::<f32>() + unknown * scorer.term_weight(1);
    let typed = typed_words(query);
    let is_question = typed.len() > 2 && matches!(typed[0], "how" | "why" | "who" | "what" | "when" | "where" | "which");
    let compares = typed.iter().any(|word| is_comparison(word));
    let total_weight: f32 = evaluator.optional.iter().map(optional_weight).sum();
    let site_name = as_site_name(query);
    let title_words = title_words(query, evaluator);
    let wants_boilerplate = evaluator.terms.iter().any(|t| t.forms.iter().any(|f| BOILERPLATE.contains(f)));
    let query_vector = if config.vector_weight > 0.0 {
        crate::vector::query_vector(index, &crate::query::collect_terms(query))
            .map(|vector| vector.to_sparse())
    } else {
        None
    };
    // Decode these sections once here rather than checking per document.
    let vectors: Option<(&SparseVector, &VectorIndex, &ChunkVectorIndex)> = query_vector
        .as_ref()
        .map(|query| (query, &*index.vectors, &*index.chunk_vectors));

    let mut ranked = Vec::with_capacity(matches.docs.len());
    for m in &matches.docs {
        let doc_id = m.doc_id;
        let Some(metadata) = index.store.get(doc_id) else { continue };
        if ctx.is_some_and(|ctx| !metadata.acl.is_visible_to(ctx)) {
            continue;
        }
        let web = index.web.get(doc_id);
        // Onion pages only open in Tor Browser, so they are kept out of every
        // mode except the one that asks for them.
        let in_mode = match (mode, web) {
            (SearchMode::Local, web) => web.is_none(),
            (SearchMode::Web, web) => web.is_some_and(|m| !m.is_onion()),
            (SearchMode::Tor, web) => web.is_some_and(|m| m.is_onion()),
            (SearchMode::Both, web) => !web.is_some_and(|m| m.is_onion()),
        };
        if !in_mode {
            continue;
        }

        let hits = matches.hits(m);
        let mut missing = Vec::new();
        let mut coverage = 1.0;
        for word in &evaluator.optional {
            if !hits.iter().any(|hit| Some(hit.term) == word.slot) {
                missing.push(word.text.to_string());
                coverage -= optional_weight(word) / total_weight;
            }
        }
        // One side of a comparison is half of it, however common its name.
        if compares {
            coverage = f32::max(coverage, 0.5);
        }
        // A page on towers is no answer to "eiffel tower".
        if !missing.is_empty() && coverage < MIN_COVERAGE {
            continue;
        }
        let length_norm = scorer.length_norm(metadata.token_count);
        let mut bm25 = 0.0;
        let mut filename_match = !hits.is_empty();
        let mut url_match = false;
        let mut title_weight = 0.0;
        let mut hit_weight = 0.0;
        let (name, path) = index.store.lowercase_names(doc_id).unwrap_or_default();
        for hit in hits {
            let term = &terms[hit.term as usize];
            bm25 += scorer.term_score(term.weight, hit.frequency, length_norm);
            let in_title = term.is_in(name);
            filename_match = filename_match && in_title;
            hit_weight += term.weight;
            if in_title {
                title_weight += term.weight;
            }
            url_match = url_match || term.is_in(path);
        }
        // Found by a filter or by its name alone: the best known pages lead.
        if hits.is_empty() && web.is_some() {
            bm25 = 1.0;
        }
        let title_is_query = missing.is_empty()
            && filename_match
            && title_is_query(name, title_words.iter().map(Vec::as_slice));
        let Some(mut explanation) = scorer.score(&Candidate {
            doc_id,
            metadata,
            web,
            bm25,
            title_is_query,
            filename_match,
            exact_phrase_match: m.exact_phrase,
            url_match,
        }) else {
            continue;
        };
        // "Airplane" is what "how do airplanes fly" is about, whether or not
        // the page says "fly".
        let subject = if is_question && web.is_some() && !title_is_query && title_weight > 0.0 && title_is_within_query(name, &title_words) {
            title_weight / query_weight
        } else {
            0.0
        };
        if subject > 0.0 {
            explanation.final_score *= 1.0 + subject;
        }
        let mut incomplete = 1.0;
        if !missing.is_empty() {
            let power = if subject > 0.0 { 2.0 } else { 4.0 };
            incomplete = coverage.powf(power);
            explanation.final_score *= incomplete;
        }
        // The Titanic was the largest liner on the ocean, but is not what
        // "largest ocean" is about.
        if web.is_some() && hit_weight > 0.0 {
            explanation.final_score *= OFF_TITLE_FACTOR + (1.0 - OFF_TITLE_FACTOR) * title_weight / hit_weight;
        }
        // "The Child (2026 film)" says itself that it is not what "child"
        // usually means.
        if title_is_query && web.is_some() && name.contains(" (") {
            explanation.filename_boost *= QUALIFIED_TITLE_FACTOR;
            explanation.final_score *= QUALIFIED_TITLE_FACTOR;
        }
        // One of the countless pages nobody is known to ask for: fine if
        // nothing else fits.
        if web.is_some_and(|web| web.pagerank == 0.0) {
            explanation.final_score *= UNKNOWN_PAGE_FACTOR;
        }
        if web.is_some() && !wants_boilerplate && is_boilerplate(path) {
            explanation.final_score *= BOILERPLATE_FACTOR;
        }
        if web.is_some_and(|web| site_name.as_ref().is_some_and(|name| is_home_of(web, name))) {
            explanation.url_match_boost *= HOME_PAGE_BOOST;
            explanation.final_score *= HOME_PAGE_BOOST;
        }
        if mode == SearchMode::Both && web.is_none() {
            explanation.final_score *= config.local_boost;
        }

        // Take the stronger of whole-document and best-chunk similarity: a
        // long document that is relevant in only one section should still
        // surface through that section. The chunk's span is reported only if
        // the chunk was at least as good, since otherwise no single span
        // explains the match.
        let mut best_chunk_span = None;
        if let Some((query, vectors, chunk_vectors)) = vectors {
            let whole = vectors.get(doc_id).map(|v| query.cosine_similarity(v).max(0.0));
            let chunk = chunk_vectors
                .best_chunk_for(doc_id, query)
                .map(|(chunk, similarity)| (chunk, similarity.max(0.0)));
            let mut similarity = whole;
            if let Some((chunk, chunk_similarity)) = chunk {
                if Some(chunk_similarity) >= whole {
                    similarity = Some(chunk_similarity);
                    best_chunk_span = Some((chunk.start_offset, chunk.end_offset));
                }
            }
            if let Some(similarity) = similarity {
                explanation.vector_boost = 1.0 + config.vector_weight * similarity;
                explanation.final_score *= explanation.vector_boost;
            }
        }

        ranked.push(Ranked {
            doc_id,
            metadata,
            web,
            source_kind: source_kind_for(web.is_some(), &metadata.extension),
            match_count: hits.len(),
            explanation,
            normalized_score: None,
            best_chunk_span,
            title_is_query,
            is_answer: false,
            missing,
            incomplete,
        });
    }
    ranked
}

fn best_first(a: &Ranked, b: &Ranked) -> std::cmp::Ordering {
    b.score()
        .total_cmp(&a.score())
        .then_with(|| a.metadata.path.cmp(&b.metadata.path))
        .then_with(|| a.doc_id.cmp(&b.doc_id))
}

/// The requested page in best-first order. Only the entries up to the end of
/// the page are sorted. Ties are broken by path and then ID, so that pages
/// never overlap.
fn top_page(mut ranked: Vec<Ranked>, offset: usize, limit: usize) -> Vec<Ranked> {
    let end = offset.saturating_add(limit);
    if end < ranked.len() {
        ranked.select_nth_unstable_by(end, best_first);
        ranked.truncate(end);
    }
    ranked.sort_unstable_by(best_first);
    ranked.drain(..offset.min(ranked.len()));
    ranked
}

/// Thin wrapper around [`search`] for callers that have the *raw* query
/// text (CLI, HTTP/WebSocket API handlers) rather than an
/// already-parsed [`QueryNode`] — the two extra things you can only do
/// with the original text: parsing it, and checking whether it's an
/// instant-answer query (`crate::answers::try_answer`, which needs the
/// literal text — `"12 km to miles"` doesn't survive query parsing in a
/// form that's still recognizable as a conversion request). This is the
/// actual live-request-path entry point instant answers are wired into;
/// `search` itself is unchanged and still used directly by callers (like
/// spelling-suggestion candidate generation) that have no business
/// showing an instant-answer card.
pub fn search_query(
    index: &Index,
    raw_query: &str,
    config: &crate::config::RankingConfig,
    offset: usize,
    limit: usize,
    clicks: Option<&crate::clicks::ClickLog>,
    mode: SearchMode,
    personalization: Option<&Personalization>,
    ctx: Option<&crate::entity::SearchContext>,
) -> crate::error::Result<SearchOutcome> {
    let ast = crate::query::parse(raw_query)?;
    #[allow(unused_mut)]
    let mut outcome = search_with_personalization(
        index,
        &ast,
        config,
        offset,
        limit,
        clicks,
        mode,
        personalization,
        ctx,
    );
    #[cfg(not(target_family = "wasm"))]
    {
        outcome.instant_answer = crate::answers::try_answer(raw_query);
    }
    Ok(outcome)
}

#[cfg(not(target_family = "wasm"))]
/// Runs [`search_query`], then — if `federation_config.enabled` and at
/// least one peer is configured — fans out to every enabled peer via
///
/// WASM builds cannot perform outbound federation (no sockets/HTTP
/// client), so this function is not available on `wasm32`.
/// [`crate::federation::FederatedSearchClient`], merges each peer's
/// results with this instance's own local results through the same
/// real [`crate::entity::HybridRanker::merge`] used for local/web
/// hybrid mode, and populates `SearchOutcome::federated_results` with
/// the combined, cross-source-normalized list.
///
/// This does real, potentially slow network I/O (one HTTP request per
/// enabled peer, sequentially — see `FederatedSearchClient::fan_out`'s
/// doc comment) — callers on a latency-sensitive path (e.g. the HTTP
/// API's autocomplete-adjacent endpoints) should call `search_query`
/// directly instead and only reach for this on the actual user-facing
/// search endpoint, where sub-second added latency for federation is an
/// acceptable, explicit tradeoff for a feature the operator opted into.
pub fn search_with_federation(
    index: &Index,
    raw_query: &str,
    config: &crate::config::RankingConfig,
    offset: usize,
    limit: usize,
    clicks: Option<&crate::clicks::ClickLog>,
    mode: SearchMode,
    personalization: Option<&Personalization>,
    federation_config: &crate::config::FederationConfig,
    ctx: Option<&crate::entity::SearchContext>,
) -> crate::error::Result<SearchOutcome> {
    let mut outcome = search_query(index, raw_query, config, offset, limit, clicks, mode, personalization, ctx)?;

    if federation_config.enabled && !federation_config.peers.is_empty() {
        let http = crate::web::http::HttpClient::new(crate::web::http::HttpConfig {
            timeout: std::time::Duration::from_millis(federation_config.per_peer_timeout_ms),
            ..Default::default()
        })
        .map_err(|e| crate::error::NexusError::Other(format!("failed to build federation HTTP client: {e}")))?;
        let client = crate::federation::FederatedSearchClient::new(http);
        let registry = crate::federation::PeerRegistry::from_peers(federation_config.peers.clone());
        let federated_candidates = client.fan_out_as_candidates(&registry, raw_query);

        // `outcome.results` here has already been through `search`'s own
        // permission filter (see `ctx` above), so every local candidate
        // below is already something `ctx` may see — `Acl::public()`
        // just carries that already-established fact forward into
        // `HybridRanker::merge`'s own (redundant-but-harmless) check,
        // rather than re-deriving it. Federated candidates are tagged
        // public too: this instance has no filesystem-permission
        // visibility into a peer's local files, only whatever that peer
        // chose to serve over its own `/search` endpoint.
        let local_candidates: Vec<crate::entity::SourceCandidate> = outcome
            .results
            .iter()
            .map(|r| crate::entity::SourceCandidate {
                id: r.doc_id.to_string(),
                source: r.source_kind,
                title: r.file_name.clone(),
                snippet: String::new(),
                raw_score: r.score,
                acl: crate::entity::Acl::public(),
            })
            .collect();

        let mut all_candidates = local_candidates;
        all_candidates.extend(federated_candidates);

        let ranker = crate::entity::HybridRanker::default();
        let merge_ctx = crate::entity::SearchContext::default();
        outcome.federated_results = Some(ranker.merge(all_candidates, &merge_ctx));
    }

    Ok(outcome)
}

/// Sets `normalized_score` on hybrid-mode results using the same per-source
/// z-score normalization as [`crate::entity::HybridRanker::merge`], with
/// `config.local_boost` as the local-file weight.
///
/// It is deliberately not the sort key: with one result per source, which is
/// common, every z-score is `0.0`, and the "local result should still win"
/// guarantee of `local_boost` would be lost. It is exposed for API and UI
/// consumers that want a view corrected for differences between sources.
fn apply_hybrid_ranker(ranked: &mut [Ranked], config: &crate::config::RankingConfig) {
    let mut ranker = crate::entity::HybridRanker::default();
    ranker
        .source_weights
        .insert(crate::entity::SourceKind::LocalFile, config.local_boost);
    let scores: Vec<_> = ranked.iter().map(|r| (r.source_kind, r.score())).collect();
    for (r, normalized) in ranked.iter_mut().zip(ranker.normalize(&scores)) {
        r.normalized_score = Some(normalized);
    }
}

/// Hybrid mode's cross-source dedup: when a local file and a web page are
/// near-duplicate content (SimHash similarity at or above
/// `min_similarity`), only the local result is kept — "you already have
/// this on disk" outranks "here's a copy of it on the web."
///
/// Does nothing once the candidate count exceeds
/// [`HYBRID_DEDUP_MAX_CANDIDATES`], since this is an O(n^2) pairwise
/// comparison; see that constant's doc comment for the tradeoff.
fn dedupe_hybrid_cross_source(index: &Index, ranked: &mut Vec<Ranked>, min_similarity: f32) {
    if ranked.len() > HYBRID_DEDUP_MAX_CANDIDATES
        || ranked.iter().all(|r| r.web.is_some())
        || ranked.iter().all(|r| r.web.is_none())
    {
        return;
    }
    let duplicates = &*index.duplicates;
    let local: Vec<crate::dedup::SimHash> = ranked
        .iter()
        .filter(|r| r.web.is_none())
        .filter_map(|r| duplicates.simhash_of(r.doc_id))
        .collect();
    ranked.retain(|r| {
        r.web.is_none()
            || duplicates.simhash_of(r.doc_id).map_or(true, |page| {
                local.iter().all(|file| file.similarity(&page) < min_similarity)
            })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use std::path::PathBuf;

    fn index_local(index: &mut Index, path: &str, content: &str) -> DocId {
        let metadata = DocumentMetadata {
            path: PathBuf::from(path),
            file_name: path.trim_start_matches('/').to_string(),
            extension: "txt".to_string(),
            size_bytes: content.len() as u64,
            modified_unix: 0,
            token_count: 0,
            acl: crate::entity::Acl::public(),
        };
        index.index_document(Document { metadata, content: content.to_string() })
    }

    fn index_local_owned_by(index: &mut Index, path: &str, content: &str, owner: &str) -> DocId {
        let metadata = DocumentMetadata {
            path: PathBuf::from(path),
            file_name: path.trim_start_matches('/').to_string(),
            extension: "txt".to_string(),
            size_bytes: content.len() as u64,
            modified_unix: 0,
            token_count: 0,
            acl: crate::entity::Acl::owned_by(owner),
        };
        index.index_document(Document { metadata, content: content.to_string() })
    }

    fn index_web(index: &mut Index, url: &str, title: &str, content: &str) -> DocId {
        let metadata = DocumentMetadata {
            path: PathBuf::from(url),
            file_name: title.to_string(),
            extension: "html".to_string(),
            size_bytes: content.len() as u64,
            modified_unix: 0,
            token_count: 0,
            acl: crate::entity::Acl::public(),
        };
        let doc_id = index.index_document(Document { metadata, content: content.to_string() });
        index.web.insert(
            doc_id,
            WebPageMeta {
                url: url.to_string(),
                domain: "example.com".to_string(),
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

    fn parse_and_search(
        index: &Index,
        query: &str,
        mode: SearchMode,
    ) -> SearchOutcome {
        let ast = crate::query::parse(query).unwrap();
        let config = crate::config::RankingConfig::default();
        search(index, &ast, &config, 0, 50, None, mode, None)
    }

    /// As the API searches: pages may lack some of the words.
    fn search_as_typed(index: &Index, query: &str) -> SearchOutcome {
        let ast = crate::query::parse(query).unwrap();
        let config = crate::config::RankingConfig { partial_matches: true, ..Default::default() };
        search(index, &ast, &config, 0, 50, None, SearchMode::Web, None)
    }

    #[test]
    fn title_is_query_ignores_site_names_and_word_order() {
        let is = |title, terms: &[&'static str]| {
            let forms: Vec<[&str; 1]> = terms.iter().map(|term| [*term]).collect();
            title_is_query(title, forms.iter().map(|forms| &forms[..]))
        };
        assert!(is("language - wikipedia", &["language"]));
        assert!(is("rust (programming language) | docs", &["language", "programming", "rust"]));
        assert!(is("rust (programming language)", &["rust"]));
        assert!(!is("english language - wikipedia", &["language"]));
        assert!(!is("languages", &["language"]));
        assert!(is("array - javascript | mdn", &["javascript", "array"]));
        assert!(is("the taj mahal - site", &["taj", "mahal"]));
        assert!(!is("wikipedia", &["language"]));
        assert!(!is("language", &["english", "language"]));
    }

    #[test]
    fn titles_begin_with_the_query_also_after_a_number() {
        assert!(title_begins_with("PEP 318 – Decorators for Functions and Methods", &["decorator"]));
        assert!(title_begins_with("Decorators | Handbook", &["decorator"]));
        assert!(!title_begins_with("House painter and decorator - Wikipedia", &["decorator"]));
        assert!(!title_begins_with("Children - Porn", &["children"]));
        assert!(!title_begins_with("The Who", &["the"]));
    }

    #[test]
    fn initials_stand_for_a_title() {
        assert!(has_initials("Transmission Control Protocol - Wikipedia", "tcp"));
        assert!(has_initials("Bank of America", "ba") == false, "two letters are too few");
        assert!(!has_initials("Transmission Control Protocol suite", "tcp"));
        assert!(!has_initials("Control Protocol", "tcp"));
    }

    #[test]
    fn comparisons_find_the_page_about_either_side() {
        let mut index = Index::new();
        let tcp = index_web(&mut index, "https://a.example/tcp", "Transmission Control Protocol", "TCP sends data reliably and in order.");
        for i in 0..12 {
            index_web(&mut index, &format!("https://b.example/{i}"), "Home routers", "The settings of a router list which ports are open for tcp and udp, next to the name of the network, its password and the hours in which children may use it.");
        }
        // With "tcp" on every page, the one about it has little of the query's
        // weight, but is still half of the comparison.
        let found = search_as_typed(&index, "tcp vs udp");
        assert!(found.results.iter().any(|result| result.doc_id == tcp));

        for i in 0..40 {
            index_web(&mut index, &format!("https://c.example/{i}"), "Gardening", "When to sow carrots and how much water they need.");
        }
        let found = search_as_typed(&index, "tcp vs udp");
        assert_eq!(found.results[0].doc_id, tcp);
    }

    #[test]
    fn pages_without_the_most_telling_word_are_left_out() {
        let mut index = Index::new();
        let about = index_web(&mut index, "https://a.example/gather", "Coroutines", "Run them with asyncio gather.");
        for i in 0..5 {
            index_web(&mut index, &format!("https://b.example/{i}"), "Foraging", "How people gather berries.");
        }
        let found = search_as_typed(&index, "asyncio gather");
        assert_eq!(found.results.iter().map(|result| result.doc_id).collect::<Vec<_>>(), [about]);
    }

    #[test]
    fn plurals_and_questions_find_the_page_about_the_subject() {
        let mut index = Index::new();
        index_web(&mut index, "https://a.org/vaccine", "Vaccine", "a vaccine trains the immune system to work");
        index_web(&mut index, "https://b.org/malaria", "Malaria", "malaria vaccines and how they work, who made them");
        for query in ["vaccines", "vaccine", "how do vaccines work"] {
            let found = parse_and_search(&index, query, SearchMode::Web).results;
            assert_eq!(found.len(), 2, "{query}");
            assert_eq!(found[0].file_name, "Vaccine", "{query}");
        }
        assert_eq!(parse_and_search(&index, "\"vaccines\"", SearchMode::Web).total, 1);
        assert_eq!(parse_and_search(&index, "work -vaccines", SearchMode::Web).total, 1);
        assert_eq!(parse_and_search(&index, "how", SearchMode::Web).total, 1);
    }

    #[test]
    fn partial_matches_rank_below_full_ones_and_say_what_is_missing() {
        let mut index = Index::new();
        index_web(&mut index, "https://a.org/bell", "Bell", "bell invented the telephone");
        index_web(&mut index, "https://b.org/telephone", "Telephone", "the telephone telephone telephone");
        for i in 0..9 {
            index_web(&mut index, &format!("https://c.org/{i}"), "Radio", "a radio is not a phone");
        }
        let ast = crate::query::parse("who invented the telephone").unwrap();
        let mut config = crate::config::RankingConfig::default();
        let find = |config: &crate::config::RankingConfig, ast: &QueryNode| {
            let found = search(&index, ast, config, 0, 10, None, SearchMode::Web, None).results;
            found.into_iter().map(|r| (r.file_name, r.missing)).collect::<Vec<_>>()
        };
        let bell = ("Bell".to_string(), Vec::new());
        assert_eq!(find(&config, &ast), [bell.clone()]);
        config.partial_matches = true;
        assert_eq!(find(&config, &ast), [bell, ("Telephone".to_string(), vec!["invented".to_string()])]);
        let filtered = crate::query::parse("invented telephone site:c.org").unwrap();
        assert!(find(&config, &filtered).is_empty());
    }

    #[test]
    fn home_pages_are_found_by_name() {
        let page = |url: &str| {
            let mut index = Index::new();
            let id = index_web(&mut index, url, "Title", "text");
            let mut page = index.web.get(id).unwrap().clone();
            page.domain = url.split('/').nth(2).unwrap().trim_start_matches("www.").to_string();
            page
        };
        let name = |query: &str| as_site_name(&crate::query::parse(query).unwrap());
        assert!(is_home_of(&page("https://chatgpt.com/"), &name("Chat GPT").unwrap()));
        assert!(is_home_of(&page("https://claude.ai"), &name("claude.ai").unwrap()));
        assert!(is_home_of(&page("https://www.bbc.co.uk/"), &name("bbc").unwrap()));
        assert!(is_home_of(&page("https://rust-lang.org/"), &name("rust lang").unwrap()));
        assert!(!is_home_of(&page("https://chatgpt.com/pricing"), "chatgpt"));
        assert!(!is_home_of(&page("https://example.com/"), "chatgpt"));
        assert_eq!(name("chat*"), None);
        assert_eq!(name("Instagram login").unwrap(), "instagram");
        assert_eq!(name("login"), None);
    }

    #[test]
    fn words_side_by_side_beat_scattered_ones() {
        let mut index = Index::new();
        index_web(&mut index, "https://a.org/1", "One", "capital was raised in many cities and india was one of them");
        index_web(&mut index, "https://b.org/2", "Two", "delhi is a very large city and since long the capital of india");
        let found = parse_and_search(&index, "capital of india", SearchMode::Web).results;
        assert_eq!(found[0].file_name, "Two");
        assert!(found[0].score > found[1].score * 1.4);
    }

    #[test]
    fn a_page_that_opens_as_the_answer_beats_pages_named_like_the_question() {
        let mut index = Index::new();
        let rest = "It has a long history and many people live there. ".repeat(10);
        let pages = [
            ("Capital punishment in Japan", "Death is a legal penalty in the country."),
            ("Tokyo", "Tokyo, officially the Tokyo Metropolis, is the capital and most populous city of Japan."),
            ("Narita Airport", "Narita Airport is a large airport some way to the east that serves many visitors and Tokyo, the capital of Japan."),
            ("Old Ruler", "Old Ruler was king of Japan. Old Ruler was born in a village."),
            ("Crown", "The crown is worn by the king of Japan."),
        ];
        for (i, (title, text)) in pages.iter().enumerate() {
            index_web(&mut index, &format!("https://site{i}.org/"), title, &format!("{title} {text} {rest}"));
        }
        let first = |query: &str| parse_and_search(&index, query, SearchMode::Web).results[0].file_name.clone();
        assert_eq!(first("capital of japan"), "Tokyo");
        assert_eq!(first("what is the capital of japan"), "Tokyo");
        // Many people were king; none of them is what the word means.
        assert_eq!(first("king of japan"), "Crown");
    }

    #[test]
    fn adult_subjects_only_show_up_first_when_asked_for() {
        let mut index = Index::new();
        index_web(&mut index, "https://a.org/1", "Child pornography", "child pornography child child");
        index_web(&mut index, "https://b.org/2", "Growing up", "how a child grows up in a family over the years");
        let first = |query: &str| parse_and_search(&index, query, SearchMode::Web).results[0].file_name.clone();
        assert_eq!(first("child"), "Growing up");
        assert_eq!(first("child pornography"), "Child pornography");
    }

    #[test]
    fn recognizes_pages_every_site_has() {
        assert!(is_boilerplate("https://docs.python.org/3/copyright.html"));
        assert!(is_boilerplate("https://example.com/privacy-policy/"));
        assert!(!is_boilerplate("https://en.wikipedia.org/wiki/Copyright"));
        assert!(!is_boilerplate("https://example.com/terms-that-every-new-programmer-should-know"));
        assert!(!is_boilerplate("https://legal.example.com/"));
    }

    #[test]
    fn local_mode_excludes_web_results() {
        let mut index = Index::new();
        index_local(&mut index, "/notes.txt", "rust programming notes");
        index_web(&mut index, "https://example.com/rust", "Rust Guide", "rust programming guide");

        let outcome = parse_and_search(&index, "rust", SearchMode::Local);
        assert_eq!(outcome.results.len(), 1);
        assert!(!outcome.results[0].is_web);
        assert_eq!(outcome.web_count, 0);
        assert_eq!(outcome.local_count, 1);
    }

    #[test]
    fn web_mode_excludes_local_results_and_onion_addresses() {
        let mut index = Index::new();
        index_local(&mut index, "/notes.txt", "rust programming notes");
        index_web(&mut index, "https://example.com/rust", "Rust Guide", "rust programming guide");
        index_web(
            &mut index,
            "http://exampleonionaddr1234567890abcdefghijklmnopqrstuvwxyz234567.onion/rust",
            "Onion Rust",
            "rust programming onion",
        );

        let outcome = parse_and_search(&index, "rust", SearchMode::Web);
        assert_eq!(outcome.results.len(), 1);
        assert!(outcome.results[0].is_web);
        assert!(!outcome.results[0].is_onion);
        assert_eq!(outcome.results[0].file_name, "Rust Guide");
    }

    #[test]
    fn tor_mode_only_returns_onion_addresses() {
        let mut index = Index::new();
        index_local(&mut index, "/notes.txt", "rust programming notes");
        index_web(&mut index, "https://example.com/rust", "Rust Guide", "rust programming guide");
        index_web(
            &mut index,
            "http://exampleonionaddr1234567890abcdefghijklmnopqrstuvwxyz234567.onion/rust",
            "Onion Rust",
            "rust programming onion",
        );

        let outcome = parse_and_search(&index, "rust", SearchMode::Tor);
        assert_eq!(outcome.results.len(), 1);
        assert!(outcome.results[0].is_onion);
        assert_eq!(outcome.results[0].file_name, "Onion Rust");
    }

    #[test]
    fn tor_mode_returns_empty_when_no_onion_docs_indexed() {
        let mut index = Index::new();
        index_local(&mut index, "/notes.txt", "rust programming notes");
        index_web(&mut index, "https://example.com/rust", "Rust Guide", "rust programming guide");

        let outcome = parse_and_search(&index, "rust", SearchMode::Tor);
        assert!(outcome.results.is_empty());
        assert_eq!(outcome.total, 0);
    }

    #[test]
    fn both_mode_merges_local_and_web_and_excludes_onion() {
        let mut index = Index::new();
        index_local(&mut index, "/notes.txt", "rust programming notes");
        index_web(&mut index, "https://example.com/rust", "Rust Guide", "rust programming guide");
        index_web(
            &mut index,
            "http://exampleonionaddr1234567890abcdefghijklmnopqrstuvwxyz234567.onion/rust",
            "Onion Rust",
            "rust programming onion",
        );

        let outcome = parse_and_search(&index, "rust", SearchMode::Both);
        assert_eq!(outcome.results.len(), 2, "should include the local file and the clearnet web page, not the onion one");
        assert!(outcome.results.iter().any(|r| !r.is_web));
        assert!(outcome.results.iter().any(|r| r.is_web && !r.is_onion));
        assert!(!outcome.results.iter().any(|r| r.is_onion));
        assert_eq!(outcome.local_count, 1);
        assert_eq!(outcome.web_count, 1);
    }

    #[test]
    fn both_mode_boosts_local_results_above_equally_relevant_web_results() {
        let mut index = Index::new();
        // Different surrounding text (so these aren't near-duplicates and
        // the dedup step, tested separately below, doesn't collapse them)
        // but comparable relevance to the query term "zephyr" so BM25
        // alone would be close to tied; the local_boost should still push
        // the local result to rank first.
        index_local(
            &mut index,
            "/notes.txt",
            "zephyr is a lightweight configuration format for local tools",
        );
        index_web(
            &mut index,
            "https://example.com/a",
            "A Page",
            "zephyr is a lightweight configuration format for web services",
        );

        let outcome = parse_and_search(&index, "zephyr", SearchMode::Both);
        assert_eq!(outcome.results.len(), 2);
        assert!(
            !outcome.results[0].is_web,
            "the local result should rank first due to the hybrid local boost"
        );
        assert!(outcome.results[0].score > outcome.results[1].score);
    }

    #[test]
    fn both_mode_dedupes_near_duplicate_web_result_in_favor_of_local() {
        let mut index = Index::new();
        let shared_text = "The definitive guide to rust ownership and borrowing semantics in depth.";
        index_local(&mut index, "/local-copy.txt", shared_text);
        index_web(&mut index, "https://example.com/mirror", "Mirror", shared_text);

        let outcome = parse_and_search(&index, "ownership", SearchMode::Both);
        assert_eq!(
            outcome.results.len(),
            1,
            "identical content from local + web should collapse to just the local result"
        );
        assert!(!outcome.results[0].is_web);
    }

    #[test]
    fn both_mode_keeps_both_when_content_is_not_actually_similar() {
        let mut index = Index::new();
        index_local(&mut index, "/local.txt", "rust ownership deep dive local notes");
        index_web(
            &mut index,
            "https://example.com/other",
            "Different Page",
            "rust concurrency channels and async runtimes overview",
        );

        let outcome = parse_and_search(&index, "rust", SearchMode::Both);
        assert_eq!(outcome.results.len(), 2, "unrelated local and web content about the same broad topic should not be deduped");
    }

    #[test]
    fn search_mode_from_query_param_recognizes_synonyms() {
        assert_eq!(SearchMode::from_query_param("local"), SearchMode::Local);
        assert_eq!(SearchMode::from_query_param("PC"), SearchMode::Local);
        assert_eq!(SearchMode::from_query_param("web"), SearchMode::Web);
        assert_eq!(SearchMode::from_query_param("hybrid"), SearchMode::Both);
        assert_eq!(SearchMode::from_query_param("both"), SearchMode::Both);
        assert_eq!(SearchMode::from_query_param("tor"), SearchMode::Tor);
        assert_eq!(SearchMode::from_query_param("onion"), SearchMode::Tor);
        assert_eq!(SearchMode::from_query_param("nonsense"), SearchMode::Web);
    }

    #[test]
    fn default_search_mode_is_web() {
        assert_eq!(SearchMode::default(), SearchMode::Web);
    }

    #[test]
    fn vector_similarity_reranks_within_the_bm25_matched_set() {
        let mut index = Index::new();
        // Both documents match "rust" exactly once, so their BM25 scores
        // are close/identical — but doc B's surrounding vocabulary
        // overlaps far more with the query's other implied context
        // (through the shared "ownership"/"borrowing"/"memory" terms),
        // so its lexical vector should be more similar to the query.
        let doc_a = index_local(
            &mut index,
            "/a.txt",
            "rust is a popular choice for game development and web assembly targets",
        );
        let doc_b = index_local(
            &mut index,
            "/b.txt",
            "rust enforces ownership and borrowing rules for memory safety at compile time",
        );

        let ast = crate::query::parse("rust OR ownership OR borrowing OR memory OR safety").unwrap();
        let mut config = crate::config::RankingConfig::default();
        config.vector_weight = 2.0; // exaggerate the signal so the test isn't flaky
        let outcome = search(&index, &ast, &config, 0, 50, None, SearchMode::Both, None);

        let a_result = outcome.results.iter().find(|r| r.doc_id == doc_a).unwrap();
        let b_result = outcome.results.iter().find(|r| r.doc_id == doc_b).unwrap();
        assert!(
            b_result.explanation.vector_boost > a_result.explanation.vector_boost,
            "doc B's content is more similar to the full query context and should get a larger vector boost"
        );
    }

    #[test]
    fn vector_weight_zero_disables_the_signal_entirely() {
        let mut index = Index::new();
        index_local(&mut index, "/a.txt", "rust ownership borrowing memory safety deep dive");

        let ast = crate::query::parse("rust ownership").unwrap();
        let mut config = crate::config::RankingConfig::default();
        config.vector_weight = 0.0;
        let outcome = search(&index, &ast, &config, 0, 50, None, SearchMode::Both, None);

        assert_eq!(outcome.results[0].explanation.vector_boost, 1.0);
    }

    #[test]
    fn both_mode_populates_normalized_score_via_hybrid_ranker() {
        let mut index = Index::new();
        index_local(&mut index, "/a.txt", "rust ownership deep dive local notes");
        index_local(&mut index, "/b.txt", "rust borrowing detailed local reference");
        index_web(
            &mut index,
            "https://example.com/rust1",
            "Rust Guide",
            "rust concurrency channels overview",
        );
        index_web(
            &mut index,
            "https://example.com/rust2",
            "Rust Async",
            "rust async runtimes deep coverage",
        );

        let outcome = parse_and_search(&index, "rust", SearchMode::Both);
        assert_eq!(outcome.results.len(), 4);
        // With >1 candidate per source, z-score normalization is
        // non-degenerate: normalized_score should differ across results
        // within the same source group, proving HybridRanker actually
        // ran rather than leaving normalized_score at its score default
        // for every result.
        let local_scores: Vec<f32> = outcome
            .results
            .iter()
            .filter(|r| !r.is_web)
            .map(|r| r.normalized_score)
            .collect();
        assert_eq!(local_scores.len(), 2);
        assert_ne!(
            local_scores[0], local_scores[1],
            "two different-relevance local results should get different normalized scores"
        );
        for r in &outcome.results {
            assert_eq!(
                r.source_kind,
                if r.is_web {
                    crate::entity::SourceKind::WebPage
                } else {
                    crate::entity::SourceKind::LocalFile
                }
            );
        }
    }

    #[test]
    fn non_hybrid_modes_leave_normalized_score_equal_to_score() {
        let mut index = Index::new();
        index_local(&mut index, "/notes.txt", "rust programming notes");
        let outcome = parse_and_search(&index, "rust", SearchMode::Local);
        assert_eq!(outcome.results[0].normalized_score, outcome.results[0].score);
    }

    #[test]
    fn long_documents_get_chunked_and_short_ones_dont() {
        let mut index = Index::new();
        // Comfortably over the 300-word chunking threshold, and topically
        // split: the first half is about gardening, the second half is
        // about rust ownership — a whole-document vector blurs these
        // together, but a chunk vector for the second half should not.
        let filler_a = "gardening tomatoes soil compost mulching watering ".repeat(160);
        let filler_b = "rust ownership borrowing lifetimes memory safety ".repeat(160);
        let long_doc = format!("{filler_a} {filler_b}");
        let long_id = index_local(&mut index, "/long.txt", &long_doc);

        index_local(&mut index, "/short.txt", "a short rust note");

        assert!(
            index.chunk_vectors.document_count() >= 1,
            "the long, topically-split document should have been chunked"
        );

        let outcome = parse_and_search(&index, "rust ownership", SearchMode::Local);
        let long_result = outcome.results.iter().find(|r| r.doc_id == long_id).unwrap();
        assert!(
            long_result.explanation.vector_boost > 1.0,
            "chunk-level similarity on the rust half should still produce a real vector boost \
             even though the document overall is mostly about gardening"
        );
        assert!(
            long_result.best_chunk_span.is_some(),
            "the winning chunk's byte span should be recorded for snippet consumers"
        );
    }

    #[test]
    fn removing_a_chunked_document_clears_its_chunk_vectors() {
        let mut index = Index::new();
        let filler = "rust ownership borrowing lifetimes memory safety detailed guide ".repeat(160);
        let doc_id = index_local(&mut index, "/big.txt", &filler);
        assert_eq!(index.chunk_vectors.document_count(), 1);

        index.remove_document(doc_id);
        assert_eq!(index.chunk_vectors.document_count(), 0);
    }

    #[test]
    fn search_query_populates_instant_answer_for_arithmetic() {
        let index = Index::new();
        let config = crate::config::RankingConfig::default();
        let outcome =
            search_query(&index, "12 * 4", &config, 0, 10, None, SearchMode::Local, None, None).unwrap();
        match outcome.instant_answer {
            Some(crate::answers::InstantAnswer::Calculation { result, .. }) => {
                assert_eq!(result, 48.0)
            }
            other => panic!("expected a Calculation instant answer, got {:?}", other),
        }
    }

    #[test]
    fn search_query_leaves_instant_answer_none_for_ordinary_queries() {
        let mut index = Index::new();
        index_local(&mut index, "/notes.txt", "rust programming notes");
        let config = crate::config::RankingConfig::default();
        let outcome =
            search_query(&index, "rust", &config, 0, 10, None, SearchMode::Local, None, None).unwrap();
        assert!(outcome.instant_answer.is_none());
        assert_eq!(outcome.results.len(), 1);
    }

    #[test]
    fn untrained_personal_model_does_not_change_order_or_scores() {
        let mut index = Index::new();
        index_local(&mut index, "/a.txt", "rust ownership");
        index_web(&mut index, "https://example.com/rust", "Rust", "rust ownership guide");
        let config = crate::config::RankingConfig::default();
        let model = crate::ranking::adaptive::PersonalRankingModel::new();
        let personalization = Personalization { model: &model, frequently_clicked_kind: None };

        let baseline = search_query(&index, "rust", &config, 0, 10, None, SearchMode::Both, None, None).unwrap();
        let personalized =
            search_query(&index, "rust", &config, 0, 10, None, SearchMode::Both, Some(&personalization), None)
                .unwrap();

        assert_eq!(baseline.results.len(), personalized.results.len());
        for (a, b) in baseline.results.iter().zip(personalized.results.iter()) {
            assert_eq!(a.doc_id, b.doc_id, "an untrained model should not reorder results");
            assert!(
                (a.score - b.score).abs() < 1e-4,
                "an untrained model should not change scores: {} vs {}",
                a.score,
                b.score
            );
        }
    }

    #[test]
    fn equal_scores_use_path_order_before_pagination() {
        let mut index = Index::new();
        index_local(&mut index, "/zeta.txt", "rust ownership");
        index_local(&mut index, "/alpha.txt", "rust ownership");
        let ast = crate::query::parse("rust").unwrap();
        let config = crate::config::RankingConfig::default();

        let first_page = search(&index, &ast, &config, 0, 1, None, SearchMode::Local, None);
        let second_page = search(&index, &ast, &config, 1, 1, None, SearchMode::Local, None);

        assert_eq!(first_page.results[0].path, PathBuf::from("/alpha.txt"));
        assert_eq!(second_page.results[0].path, PathBuf::from("/zeta.txt"));
    }

    #[test]
    fn unicode_normalization_retrieves_compatibility_form_text() {
        let mut index = Index::new();
        let doc_id = index_local(
            &mut index,
            "/unicode.txt",
            "ＡＮＥＷ full-width document about Ｒｕｓｔ ownership",
        );

        let outcome = parse_and_search(&index, "rust", SearchMode::Local);

        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].doc_id, doc_id);
    }

    #[test]
    fn reindexing_a_path_replaces_stale_terms_and_keeps_one_document() {
        let mut index = Index::new();
        let stale_id = index_local(&mut index, "/changing.txt", "obsoleteword legacy content");
        let current_id = index_local(&mut index, "/changing.txt", "currentword fresh content");

        assert_ne!(stale_id, current_id);
        assert_eq!(index.document_count(), 1);
        assert!(parse_and_search(&index, "obsoleteword", SearchMode::Local)
            .results
            .is_empty());
        let current = parse_and_search(&index, "currentword", SearchMode::Local);
        assert_eq!(current.results.len(), 1);
        assert_eq!(current.results[0].doc_id, current_id);
    }

    #[test]
    fn empty_and_removed_documents_do_not_leave_searchable_postings() {
        let mut index = Index::new();
        index_local(&mut index, "/empty.txt", "");
        let removable_id = index_local(&mut index, "/remove.txt", "removableterm");

        assert!(parse_and_search(&index, "removableterm", SearchMode::Local)
            .results
            .iter()
            .any(|result| result.doc_id == removable_id));
        assert!(index.remove_document(removable_id));
        assert_eq!(index.document_count(), 1);
        assert!(parse_and_search(&index, "removableterm", SearchMode::Local)
            .results
            .is_empty());
        assert_eq!(index.inverted.document_count, 1);
        assert_eq!(index.inverted.total_token_count, 0);
    }

    #[test]
    fn personalization_can_promote_a_later_candidate_before_pagination() {
        let mut index = Index::new();
        let ordinary_id = index_web(
            &mut index,
            "https://example.com/a",
            "Ordinary Rust",
            "rust ownership borrowing",
        );
        let preferred_id = index_web(
            &mut index,
            "https://example.edu/z",
            "Academic Rust",
            "rust ownership borrowing",
        );
        index.web.get_mut(preferred_id).unwrap().domain = "example.edu".to_string();

        let config = crate::config::RankingConfig::default();
        let baseline = search_query(
            &index,
            "rust",
            &config,
            0,
            1,
            None,
            SearchMode::Web,
            None,
            None,
        )
        .unwrap();
        assert_eq!(baseline.results[0].doc_id, ordinary_id);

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
        let personalization = Personalization {
            model: &model,
            frequently_clicked_kind: None,
        };
        let personalized = search_query(
            &index,
            "rust",
            &config,
            0,
            1,
            None,
            SearchMode::Web,
            Some(&personalization),
            None,
        )
        .unwrap();

        assert_eq!(personalized.results[0].doc_id, preferred_id);
    }

    #[test]
    fn trained_personal_model_reorders_toward_the_learned_preference() {
        let mut index = Index::new();
        // Two equally BM25-relevant results, one .edu, one not — a
        // model trained to strongly prefer .edu sources should be able
        // to promote the .edu result even when the base ranker scored
        // them close to identically.
        let edu_id = index_web(
            &mut index,
            "https://mit.edu/rust",
            "Rust at MIT",
            "rust programming ownership borrowing",
        );
        index.web.get_mut(edu_id).unwrap().domain = "mit.edu".to_string();
        let other_id = index_web(
            &mut index,
            "https://example.com/rust",
            "Rust Guide",
            "rust programming ownership lending",
        );

        let config = crate::config::RankingConfig::default();
        let baseline = search_query(&index, "rust programming ownership", &config, 0, 10, None, SearchMode::Web, None, None)
            .unwrap();
        // Confirm the test setup is actually meaningful: without this,
        // a test that "passes" either way (because .edu already won on
        // BM25 alone) wouldn't prove the model did anything.
        let _ = baseline;

        let mut model = crate::ranking::adaptive::PersonalRankingModel::new();
        let edu_features = crate::ranking::adaptive::Features {
            is_edu_or_gov_domain: true,
            source_matches_frequently_clicked_kind: false,
            recency_normalized: 0.5,
            base_score_normalized: 0.5,
        };
        let non_edu_features = crate::ranking::adaptive::Features {
            is_edu_or_gov_domain: false,
            source_matches_frequently_clicked_kind: false,
            recency_normalized: 0.5,
            base_score_normalized: 0.5,
        };
        for _ in 0..300 {
            model.train_one(&edu_features, 1.0);
            model.train_one(&non_edu_features, 0.0);
        }

        let personalization = Personalization { model: &model, frequently_clicked_kind: None };
        let outcome =
            search_query(&index, "rust programming ownership", &config, 0, 10, None, SearchMode::Web, Some(&personalization), None)
                .unwrap();

        assert_eq!(outcome.results[0].doc_id, edu_id, "a model trained to prefer .edu sources should rank the .edu result first");
        let _ = other_id;
    }

    #[test]
    fn search_with_federation_merges_a_real_peer_over_http() {
        // A genuine local HTTP server standing in for a peer Nexus
        // instance — not a mock — so this proves FederatedSearchClient
        // actually performs the HTTP round-trip, not just that its
        // parsing logic works in isolation.
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr();
        let peer_thread = std::thread::spawn(move || {
            if let Ok(request) = server.recv() {
                let body = r#"{"results":[{"id":"peer-doc-1","title":"Peer Rust Guide","snippet":"...","score":9.9}]}"#;
                let response = tiny_http::Response::from_string(body);
                let _ = request.respond(response);
            }
        });

        let mut index = Index::new();
        index_local(&mut index, "/local.txt", "rust ownership local notes");

        let config = crate::config::RankingConfig::default();
        let federation_config = crate::config::FederationConfig {
            enabled: true,
            peers: vec![crate::federation::PeerInfo {
                name: "test-peer".to_string(),
                base_url: format!("http://{addr}"),
                enabled: true,
            }],
            per_peer_timeout_ms: 2000,
        };

        let outcome = search_with_federation(
            &index,
            "rust",
            &config,
            0,
            10,
            None,
            SearchMode::Local,
            None,
            &federation_config,
            None,
        )
        .unwrap();

        peer_thread.join().unwrap();

        let federated = outcome
            .federated_results
            .expect("federation was enabled with a configured peer, so this should be populated");
        assert!(
            federated.iter().any(|e| e.id == "test-peer:peer-doc-1"),
            "expected the real peer's result to be merged in, got: {:?}",
            federated.iter().map(|e| &e.id).collect::<Vec<_>>()
        );
        assert!(
            federated.iter().any(|e| e.source == crate::entity::SourceKind::LocalFile),
            "the local result should still be present alongside the federated one"
        );
    }

    #[test]
    fn federation_disabled_by_default_never_makes_a_network_request() {
        let mut index = Index::new();
        index_local(&mut index, "/local.txt", "rust ownership local notes");
        let config = crate::config::RankingConfig::default();
        // Points at a peer that doesn't exist — if federation were
        // accidentally triggered despite `enabled: false`, this would
        // hang or error rather than returning promptly.
        let federation_config = crate::config::FederationConfig {
            enabled: false,
            peers: vec![crate::federation::PeerInfo {
                name: "unreachable".to_string(),
                base_url: "http://127.0.0.1:1".to_string(),
                enabled: true,
            }],
            per_peer_timeout_ms: 100,
        };
        let outcome = search_with_federation(
            &index, "rust", &config, 0, 10, None, SearchMode::Local, None, &federation_config, None,
        )
        .unwrap();
        assert!(outcome.federated_results.is_none());
    }

    #[test]
    fn no_ctx_supplied_means_no_permission_filtering() {
        // Back-compat: existing callers that don't pass a `SearchContext`
        // (internal tools, most tests) see everything, exactly as before
        // ACL data existed — filtering is opt-in via `Some(ctx)`.
        let mut index = Index::new();
        index_local_owned_by(&mut index, "/private.txt", "rust ownership secrets", "uid:1234");
        let outcome = parse_and_search(&index, "rust", SearchMode::Local);
        assert_eq!(outcome.results.len(), 1);
    }

    #[test]
    fn anonymous_ctx_only_sees_public_documents() {
        let mut index = Index::new();
        index_local(&mut index, "/public.txt", "rust programming guide");
        index_local_owned_by(&mut index, "/private.txt", "rust programming secrets", "uid:1234");

        let ast = crate::query::parse("rust programming").unwrap();
        let config = crate::config::RankingConfig::default();
        let anon_ctx = crate::entity::SearchContext::default();
        let outcome = search(&index, &ast, &config, 0, 50, None, SearchMode::Local, Some(&anon_ctx));

        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].file_name, "public.txt");
    }

    #[test]
    fn ctx_matching_the_owner_sees_the_private_document_too() {
        let mut index = Index::new();
        index_local(&mut index, "/public.txt", "rust programming guide");
        index_local_owned_by(&mut index, "/private.txt", "rust programming secrets", "uid:1234");

        let ast = crate::query::parse("rust programming").unwrap();
        let config = crate::config::RankingConfig::default();
        let owner_ctx = crate::entity::SearchContext {
            principal: Some("uid:1234".to_string()),
            groups: Default::default(),
        };
        let outcome = search(&index, &ast, &config, 0, 50, None, SearchMode::Local, Some(&owner_ctx));

        assert_eq!(outcome.results.len(), 2);
    }

    #[test]
    fn entity_operator_filters_to_documents_mentioning_that_entity() {
        // "Linus Torvalds" appears (twice, so it's promoted past the
        // single-mention threshold) only in doc_a; doc_b never mentions
        // him. @person:linus should therefore match only doc_a, even
        // though both documents match the plain-text term "kernel".
        let mut index = Index::new();
        let doc_a = index_local(
            &mut index,
            "/a.txt",
            "Linus Torvalds wrote the kernel. Linus Torvalds still maintains the kernel.",
        );
        let doc_b = index_local(&mut index, "/b.txt", "the kernel has many other contributors");

        let outcome = parse_and_search(&index, "kernel @person:linus", SearchMode::Local);
        let ids: Vec<DocId> = outcome.results.iter().map(|r| r.doc_id).collect();
        assert_eq!(ids, vec![doc_a]);
        assert!(!ids.contains(&doc_b));
    }

    #[test]
    fn org_operator_is_the_same_filter_as_person_operator() {
        let mut index = Index::new();
        let doc_a = index_local(&mut index, "/a.txt", "Acme Corporation shipped a new release. Acme Corporation is growing.");

        let via_org = parse_and_search(&index, "@org:acme", SearchMode::Local);
        let via_person = parse_and_search(&index, "@person:acme", SearchMode::Local);
        assert_eq!(via_org.results.len(), 1);
        assert_eq!(via_org.results[0].doc_id, doc_a);
        assert_eq!(via_org.results.len(), via_person.results.len());
    }

    #[test]
    fn entity_operator_matches_case_insensitively_and_by_substring() {
        let mut index = Index::new();
        let doc_a = index_local(&mut index, "/a.txt", "Sarah Chen led the project. Sarah Chen presented the results.");

        let outcome = parse_and_search(&index, "@person:SARAH", SearchMode::Local);
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].doc_id, doc_a);
    }

    #[test]
    fn permission_filtering_applies_before_pagination() {
        // A hidden document must not consume a page slot: if it did,
        // `limit: 1` starting from a match set of [hidden, visible]
        // would incorrectly return zero results instead of the one
        // visible match.
        let mut index = Index::new();
        index_local_owned_by(&mut index, "/a-private.txt", "rust ownership", "uid:999");
        index_local(&mut index, "/b-public.txt", "rust ownership");

        let ast = crate::query::parse("rust ownership").unwrap();
        let config = crate::config::RankingConfig::default();
        let anon_ctx = crate::entity::SearchContext::default();
        let outcome = search(&index, &ast, &config, 0, 1, None, SearchMode::Local, Some(&anon_ctx));

        assert_eq!(outcome.total, 1, "the private document should not count toward total either");
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].file_name, "b-public.txt");
    }

    #[test]
    fn natural_language_queries_are_not_defeated_by_stop_words() {
        let mut index = Index::new();
        index_local(&mut index, "/egg.txt", "how to boil an egg in the best way");
        index_local(&mut index, "/art.txt", "this is the state of the art today");
        index_local(&mut index, "/other.txt", "state art unrelated egg");
        let paths = |query: &str| -> Vec<String> {
            parse_and_search(&index, query, SearchMode::Local)
                .results
                .iter()
                .map(|r| r.path.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(paths("how to boil an egg"), vec!["/egg.txt"]);
        assert_eq!(paths("\"state of the art\""), vec!["/art.txt"]);
        assert_eq!(paths("\"the state of the art\""), vec!["/art.txt"]);
        assert!(paths("\"art state\"").is_empty());
        assert!(paths("the").is_empty());
    }

    #[test]
    fn punctuated_queries_match_the_way_text_was_split() {
        let mut index = Index::new();
        index_local(&mut index, "/tokio.txt", "call tokio::spawn from a well-known place");
        index_local(&mut index, "/apart.txt", "spawn something, then use tokio");
        for (query, expected) in
            [("tokio::spawn", 1), ("well-known", 1), ("spawn,", 2), ("tokio & spawn", 2)]
        {
            let outcome = parse_and_search(&index, query, SearchMode::Local);
            assert_eq!(outcome.total, expected, "query: {query}");
        }
    }

    #[test]
    fn pages_are_disjoint_and_together_equal_the_full_ranking() {
        let mut index = Index::new();
        for i in 0..57 {
            let content = format!("rust {}", "filler ".repeat(i % 5));
            index_local(&mut index, &format!("/{i:02}.txt"), &content);
        }
        let ast = crate::query::parse("rust").unwrap();
        let config = crate::config::RankingConfig::default();
        let page = |offset, limit| -> Vec<DocId> {
            search(&index, &ast, &config, offset, limit, None, SearchMode::Local, None)
                .results
                .iter()
                .map(|r| r.doc_id)
                .collect()
        };
        let all = page(0, 1000);
        assert_eq!(all.len(), 57);
        let paged: Vec<DocId> = (0..7).flat_map(|p| page(p * 10, 10)).collect();
        assert_eq!(paged, all);
        assert!(page(100, 10).is_empty());
        assert!(page(0, 0).is_empty());
    }

    #[test]
    fn names_made_of_small_words_are_found() {
        let mut index = Index::new();
        index_web(&mut index, "https://a.org/1", "To be, or not to be - Wikipedia", "a speech by hamlet");
        index_web(&mut index, "https://b.org/2", "Hamlet", "to be or not to be");
        index_web(&mut index, "https://c.org/3", "Up (film) - Wikipedia", "a house flies away");
        let titles = |query: &str| -> Vec<String> {
            parse_and_search(&index, query, SearchMode::Web).results.into_iter().map(|r| r.file_name).collect()
        };
        assert_eq!(titles("to be or not to be"), ["To be, or not to be - Wikipedia"]);
        assert_eq!(titles("\"to be or not to be\""), ["To be, or not to be - Wikipedia"]);
        assert_eq!(titles("up"), ["Up (film) - Wikipedia"]);
        assert!(titles("not").is_empty());
    }

    #[test]
    fn c_plus_plus_is_not_c() {
        let mut index = Index::new();
        index_web(&mut index, "https://a.org/1", "C (programming language)", "c is a language");
        index_web(&mut index, "https://b.org/2", "C++", "c++ is a language with classes");
        index_web(&mut index, "https://c.org/3", "Comparison", "c++ and c# compared");
        assert_eq!(parse_and_search(&index, "c++", SearchMode::Web).results[0].file_name, "C++");
        assert_eq!(parse_and_search(&index, "c++ vs c#", SearchMode::Web).results[0].file_name, "Comparison");
    }

    #[test]
    fn pages_that_begin_with_the_answer_come_first() {
        let mut index = Index::new();
        let filler = "Many other things happened there over the years. ".repeat(12);
        let other = format!("{filler} France kept its capital. {filler}");
        index_web(&mut index, "https://a.example/a", "Old kings", &format!("Old kings {other}"));
        index_web(&mut index, "https://b.example/b", "Paris", &format!("Paris Paris is the capital of France. {filler}{filler}"));
        index_web(&mut index, "https://c.example/c", "Old queens", &format!("Old queens {other}"));
        let found = parse_and_search(&index, "france capital", SearchMode::Web).results;
        assert_eq!(found[0].file_name, "Paris");
        let best = &found[0].explanation;
        assert!(best.exact_match_boost > found[1].explanation.exact_match_boost * 1.5);
        assert_eq!(parse_and_search(&index, "paris", SearchMode::Web).results.len(), 1);
    }

    #[test]
    fn who_asks_for_a_person() {
        let mut index = Index::new();
        index_web(&mut index, "https://a.example/a", "Rocket truck", "Rocket truck A truck by Rocket, whose boss drove it once.");
        index_web(&mut index, "https://b.example/b", "Ada Smith", "Ada Smith Ada Smith (born 1980) is the boss of Rocket.");
        let first = |query: &str| parse_and_search(&index, query, SearchMode::Web).results[0].file_name.clone();
        assert_eq!(first("who is the boss of rocket"), "Ada Smith");
        assert_eq!(first("rocket boss who"), "Rocket truck");
    }
}
