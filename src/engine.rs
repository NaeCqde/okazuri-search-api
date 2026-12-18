//! The search engine.
//!
//! The query is turned into romaji first, always, and what titles are matched with is the romaji. Two steps.
//! **Fetch**: the query is asked to the search of every site, the works on the list page it answers with
//! are read (the title as the page writes it, and the path of the work's page) and saved in the search
//! database with the romaji of the title. A site that finds works by their Japanese title (`SiteDef::japanese`)
//! is asked the query as it was written **and** its romaji when the query has Japanese in it; the other sites,
//! and every query without Japanese, are asked the romaji only. **Find**: the answer to a request is every saved
//! work, whatever query found it, whose romaji title has all the words of the romaji query (AND, any order).
//!
//! A query is fetched again only when its last fetch is old (`[search] ttl_hours`, a month): that is so for a request
//! (`live`) as well as for the prefetch. The sites are asked
//! at the same time (but a site is never asked twice within `min_delay_ms`), and a site that fails does
//! not stop the others: it is reported, and not asked again before `retry_failed_minutes`.

use crate::config::SearchConfig;
use crate::query::{has_japanese, normalize, restore_times, romaji, tidy, Terms};
use crate::romanizer::Romanizer;
use crate::sites::{self, is_challenge, Format, Link, Site, Support};
use crate::store::{Candidate, Candidates, NewWork, SearchStore, SiteState};
use crate::utils::{unix_now, Result};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};

/// A site that answers 429 is asked once more after the seconds of its Retry-After (this when it gives none), but
/// never after more than the longest wait.
/// An English text with fewer letters (squashed: no spaces or symbols) is not translated with the titles of Hitomi.La.
const MIN_ENGLISH_KEY_CHARS: usize = 4;
/// A Japanese text of no space and this many letters or less is one word (`is_one_word`).
const ONE_WORD_JAPANESE_CHARS: usize = 5;
const DEFAULT_RETRY_WAIT_SECS: u64 = 5;
const MAX_RETRY_WAIT_SECS: u64 = 30;

/// A site that has to be asked this slowly (`SiteDef::delay_ms`) or more is slow: it is asked one form of a query, and the
/// prefetch leaves it out (a round would wait for it at every query). A request asks it like the others.
const SLOW_SITE_MS: u64 = 10_000;

/// The User-Agent of a plain client, for the sites that challenge the ones of browsers (`plain_agent`).
const PLAIN_USER_AGENT: &str = "okazuri-search-api/1.0";

const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// A work found: the site, the title as the site writes it, and its page.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Hit {
    pub website: String,
    pub is_legal: bool,
    /// The path of the page, without the scheme and the domain.
    pub path: String,
    /// The address of the page (the domain of the site and the path).
    pub url: String,
    /// The title as the site writes it.
    pub title: String,
    /// The romaji of the title: what the query was matched with.
    pub title_romaji: String,
    /// The English title: the title itself when it is English, the English side of a title that has both (`English | 日本語`), or a
    /// saved translation (Hitomi.La's, else Google's); None when there is none. It is never asked for: only what is saved.
    /// `source` is `official` (the title, or Hitomi.La's, which is the work's own title) or `google` (a machine translation).
    pub title_english: Option<Translated>,
    /// The languages the title names (`language.rs`), as two-letter codes in the order it names them (`["zh", "en"]`); `[]` when it
    /// names none.
    pub language: Vec<String>,
    /// This request found the work on a site and saved it: it was not in the database before.
    pub is_new: bool,
}

/// A work that matched, as a place in a list of candidates: nothing of it is copied until it is in the answer.
#[derive(Debug, Clone, Copy)]
struct Item {
    /// Which list of candidates (0: the query, 1: the other title of it).
    set: u8,
    /// The place in the list.
    index: u32,
    /// The index of its site (`Engine::sites`).
    site: u16,
    is_new: bool,
}

/// The other title of a request.
struct OtherTitle {
    text: String,
    translated: Translated,
    /// The other title is in Japanese (the query is not).
    japanese: bool,
}

/// What the search before this one asked: the indexes (and which words), or the rows one by one.
struct Searched {
    indexed: bool,
    /// How many works of the answer are in `Merged::items` so far.
    items: usize,
}

/// The matching works of one search: the candidates they stand in, in the order of the answer.
struct Lite {
    set: Arc<Candidates>,
    items: Vec<Item>,
    /// Whether the indexes of the database were asked: `set` is then only the head of the answer (one work more than the limit). Otherwise
    /// `items` is all of it.
    indexed: bool,
    /// The answer but its works (`results` is empty).
    meta: Outcome,
}

/// The matching works of a request: the lists of candidates (the query, and its other title) and the places in them.
struct Merged {
    sets: Vec<Arc<Candidates>>,
    items: Vec<Item>,
    /// As `Lite::indexed`.
    indexed: bool,
    meta: Outcome,
}

/// The title of a work from the address of its page (`Engine::title_of`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleInfo {
    pub website: &'static str,
    /// The title the way the bot reads it (a saved work: as the site lists it).
    pub title: String,
    /// `database` (a saved work) or `page` (the page was asked for).
    pub source: &'static str,
    /// The Japanese title: the title itself, or the Japanese side of a title that has both (`English | 日本語`); None when it has none.
    pub title_japanese: Option<String>,
    pub title_romaji: String,
    /// As in a search result: `{text, source}`.
    pub title_english: Option<Translated>,
}

/// A query as the sites are asked it: with `×` written as `x`, and for the sites that need it (`keep_times`) with the `×`
/// put back (as it was typed, or where an `x` stands between capitals: `ExE`).
struct Plan {
    /// The tidied text, `×` as `x`.
    input: String,
    /// Its romaji.
    query: String,
    /// What is matched: the romaji of each word the user typed (split by spaces) with no space inside it, as the keys of the titles
    /// have none (`ふぃに` is `fi ni` as a query and `fini` here, not the two words `fi` and `ni` that almost any title has).
    words: String,
    /// The text and its romaji with the `×` in them; only for a text that has one to put.
    times: Option<(String, String)>,
}

impl Plan {
    /// The text and the romaji a site is asked.
    fn for_site(&self, site: &Site) -> (&str, &str) {
        match &self.times {
            Some((input, romaji)) if site.def.keep_times => (input, romaji),
            _ => (&self.input, &self.query),
        }
    }
}

/// `The Phaethon Assault` -> `Phaethon Assault`: the English of a title does not need the `The` that a translation puts in front.
fn without_the(english: &str) -> String {
    let trimmed = english.trim();

    match trimmed.split_once(char::is_whitespace) {
        Some((first, rest)) if first.eq_ignore_ascii_case("the") && !rest.trim().is_empty() => rest.trim().to_string(),
        _ => trimmed.to_string(),
    }
}

/// `Otokonoko (feminine-looking boy)` -> `Otokonoko`: Google adds a note in parentheses to a short word, and it is no part of a title. What is left
/// when nothing would be (`(a)`) is the text as it is.
fn without_notes(english: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;

    for c in english.chars() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }

    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");

    if out.is_empty() { english.trim().to_string() } else { out }
}

/// The two languages that are translated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Japanese,
    English,
}

impl Lang {
    pub fn code(self) -> &'static str {
        match self {
            Lang::Japanese => "ja",
            Lang::English => "en",
        }
    }

    /// `ja` or `en` (any case; `ja-JP`, `en-US` and the like too).
    pub fn parse(code: &str) -> Option<Lang> {
        match code.split(['-', '_']).next()?.to_ascii_lowercase().as_str() {
            "ja" => Some(Lang::Japanese),
            "en" => Some(Lang::English),
            _ => None,
        }
    }

    pub fn other(self) -> Lang {
        match self {
            Lang::Japanese => Lang::English,
            Lang::English => Lang::Japanese,
        }
    }

    /// The language of a text: Japanese when it has kana or kanji, English when its letters are all Latin (and it has some).
    /// Any other text (Korean, Cyrillic, a text of marks and digits) is not translated.
    pub fn of(text: &str) -> Option<Lang> {
        if crate::query::has_japanese(text) {
            return Some(Lang::Japanese);
        }

        let mut letters = text.chars().filter(|c| c.is_alphabetic()).peekable();

        (letters.peek().is_some() && letters.all(|c| c.is_ascii_alphabetic() || ('\u{00C0}'..='\u{024F}').contains(&c))).then_some(Lang::English)
    }
}

/// A translation of a text: the title of a work of Hitomi.La in English and in Japanese (`translate`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Translation {
    pub id: u32,
    pub url: String,
    pub english: String,
    pub japanese: String,
    /// The text is the whole title.
    pub exact: bool,
    /// `hitomi` (the titles of a work of Hitomi.La) or `google` (Google Translate, when Hitomi.La has nothing: `id` is 0 and
    /// `url` is empty).
    pub source: String,
}

impl Translation {
    /// The text in the language that is asked for.
    pub fn text(&self, lang: Lang) -> &str {
        match lang {
            Lang::Japanese => &self.japanese,
            Lang::English => &self.english,
        }
    }

    /// The row of the table `translations` (the key is put when it is saved).
    fn row(&self, position: i64) -> crate::entity::translation::Model {
        crate::entity::translation::Model {
            key: String::new(),
            gallery_id: i64::from(self.id),
            position,
            url: self.url.clone(),
            english: self.english.clone(),
            japanese: self.japanese.clone(),
            english_key: crate::hitomi::squash(&self.english),
            japanese_key: crate::hitomi::squash(&self.japanese),
            exact: self.exact,
            source: self.source.clone(),
        }
    }
}

impl From<crate::entity::translation::Model> for Translation {
    fn from(row: crate::entity::translation::Model) -> Self {
        Translation { id: row.gallery_id as u32, url: row.url, english: row.english, japanese: row.japanese, exact: row.exact, source: row.source }
    }
}

/// What `reromanize_works` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reromanized {
    /// Works looked at.
    pub works: usize,
    /// Works whose romaji came out different.
    pub changed: usize,
    /// Searches forgotten, to be done again.
    pub forgotten: usize,
}

/// What the sites were asked for a query.
#[derive(Debug, Default)]
pub struct Fetched {
    /// The indexes of the sites that were asked.
    pub asked: HashSet<usize>,
    /// The (site, path) of the works that were new.
    pub new: HashSet<(String, String)>,
}

/// What came of the search on one site.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SiteReport {
    pub website: String,
    /// `searched` (asked now), `cached` (asked less than `ttl_hours` ago, so the database answers), `failed` (a query
    /// failed), `not searched` (the request said not to ask the sites), `excluded` (the request left the site out of what is asked), or `disabled` (`[search] disabled_sites` names it, or it is Hitomi.La while its whole list is not saved: `error` says why; the saved works of the excluded and the disabled are still in the answer).
    pub status: &'static str,
    /// The queries the site is asked: the query as it was written and its romaji for a site that finds Japanese
    /// titles (when the query has Japanese in it), the romaji alone otherwise.
    pub queries: Vec<String>,
    /// How many works the last searches of the site listed (the sum over its queries).
    pub count: usize,
    pub error: Option<String>,
    pub searched_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Outcome {
    /// The query as it was sent (tidied up).
    pub input: String,
    /// The query as it was used: the romaji of the input. This is asked to the sites, and its words are matched
    /// with the romaji of the titles.
    pub query: String,
    /// The words every title has to have.
    pub terms: Vec<String>,
    /// Whether the answer has more works than `results` (and the offset before it): there is a next page. The number of works is not counted.
    pub has_more: bool,
    pub results: Vec<Hit>,
    pub sites: Vec<SiteReport>,
    /// The English title of the query that was searched too (the works of both are in `results`). None when the query has no
    /// Japanese in it, the translator has no title, or the request has no translator.
    pub translation: Option<Translated>,
    /// The Japanese title of a query without Japanese (English, or romaji) that was searched too (the works of both are in `results`):
    /// the same as `translation`, the other way. None when the query has Japanese in it or no letter, the translator has no title, or
    /// the request has no translator.
    pub translation_ja: Option<Translated>,
}

/// Where the English title of a query in Japanese comes from (`translator` of a search): the sites are asked for it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Translator {
    /// Hitomi.La, and Google Translate when Hitomi.La fails or has nothing.
    Auto,
    /// Hitomi.La only: when it has no English title, the English search is left out.
    Hitomi,
    /// Google Translate only.
    Google,
    /// No English search.
    None,
}

impl Translator {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "" | "auto" => Some(Translator::Auto),
            "hitomi" => Some(Translator::Hitomi),
            "google" => Some(Translator::Google),
            "none" => Some(Translator::None),
            _ => None,
        }
    }
}

/// An English (or Japanese) title with where it is from: the title that was searched too (`Outcome::translation`: `hitomi` or
/// `google`), or the English title of a result (`Hit::title_english`: `official` or `google`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Translated {
    pub text: String,
    pub source: String,
}

/// What a request does about the sites (`live`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    /// Asks nobody: the database answers, even when what it has is out of date.
    Off,
    /// Asks only the combinations of query and site that are missing or older than `ttl_hours` (a month); for the others
    /// the database answers (`cached`).
    Diff,
    /// Asks every site, whether its answer is up to date or not.
    Force,
}

impl Live {
    /// `off`, `diff` (or nothing) and `force`. `None` for anything else.
    pub fn parse(text: &str) -> Option<Live> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Live::Off),
            "diff" | "" => Some(Live::Diff),
            "force" => Some(Live::Force),
            _ => None,
        }
    }
}

/// A request to the engine.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// The words the titles have to have. This is also what the sites are asked.
    pub query: &'a str,
    /// Which sites are asked. The works that are new are saved, and the answer is from the database, which has them
    /// and what was saved before.
    pub live: Live,
    /// The most works in the answer.
    pub limit: usize,
    /// Where the English title of a query in Japanese comes from; the sites are searched for it too.
    pub translator: Translator,
    /// The sites (their indexes, `Engine::site_indexes`) that are left out: not asked, and their saved works are not in the
    /// answer.
    pub exclude: &'a [usize],
}

#[cfg(test)]
impl<'a> Request<'a> {
    pub fn new(query: &'a str) -> Self {
        Self { query, live: Live::Diff, limit: 100, translator: Translator::None, exclude: &[] }
    }
}

/// A site as `GET /okazuri/sites` lists it.
#[derive(Debug, Clone, Serialize)]
pub struct SiteInfo {
    pub name: &'static str,
    pub origin: String,
    pub is_legal: bool,
    pub support: &'static str,
    pub has_search: bool,
    /// The search finds works by their Japanese title, so a query in Japanese is asked as it is as well as in romaji.
    pub japanese: bool,
    /// Asked by a search, or read by the crawl, with the current settings (and the site can be read with a plain request at all).
    pub active: bool,
    /// The crawl of the whole list: `complete` (read to the end), `running`, `disabled` (it has a list to read, but the crawl is off or leaves the site out) or `unsupported` (no list to read).
    pub crawl: &'static str,
    pub note: &'static str,
}

pub struct Engine {
    sites: Vec<Site>,
    /// Indexes into `sites` of the ones that are searched.
    active: Vec<usize>,
    /// The sites that `[search] disabled_sites` names: not asked by a search or the prefetch (the crawl and the verification have `[crawl] disabled_sites`).
    off: Vec<bool>,
    /// The place of a searched site in the list, to put the works in the order of the sites.
    order: HashMap<&'static str, usize>,
    /// When the site was asked last, to keep `min_delay_ms` between two requests.
    gates: Vec<Mutex<Option<Instant>>>,
    /// The shortest time between two requests to each site: the one every request of the program keeps (`wait_turn`).
    delays: Vec<Duration>,
    store: Arc<SearchStore>,
    client: reqwest::Client,
    /// The cookies of the sites behind a Cloudflare challenge (`[cloudflare]`).
    cloudflare: Option<crate::cloudflare::Solver>,
    config: SearchConfig,
    permits: Semaphore,
    romanizer: Arc<Romanizer>,
}

impl Engine {
    pub fn new(config: &SearchConfig, store: Arc<SearchStore>, romanizer: Arc<Romanizer>) -> Arc<Self> {
        let sites = sites::all_with_origins(&config.site_origins).unwrap_or_else(|_| sites::all());
        Self::with_sites(sites, config, store, romanizer)
    }

    pub fn with_sites(
        sites: Vec<Site>,
        config: &SearchConfig,
        store: Arc<SearchStore>,
        romanizer: Arc<Romanizer>,
    ) -> Arc<Self> {
        let disabled: HashSet<String> = config.disabled_sites.iter().map(|n| n.to_lowercase()).collect();
        // `[cloudflare]`: the sites behind a challenge are read with the cookie of the server of the cookies (a missing address is checked when the engine is opened)
        let solver = crate::cloudflare::Solver::new(&config.cloudflare, Duration::from_secs(config.timeout_secs.max(1)), USER_AGENT).ok().flatten();
        let active: Vec<usize> = sites
            .iter()
            .enumerate()
            .filter(|(_, site)| {
                let searchable = site.def.search.is_some() && (site.def.support == Support::Ready || (site.def.support == Support::Cloudflare && solver.is_some()));

                searchable && !disabled.contains(&site.def.name.to_lowercase())
            })
            .map(|(index, _)| index)
            .collect();
        let order = active.iter().enumerate().map(|(place, &index)| (sites[index].def.name, place)).collect();
        // a 403 or a 500 is an answer to be told apart, not an error of the client
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs.max(1)))
            .user_agent(USER_AGENT)
            .build()
            .expect("the HTTP client");

        let delays = sites.iter().map(|site| Self::delay_of(site, config)).collect();

        let off = sites.iter().map(|site| disabled.contains(&site.def.name.to_lowercase())).collect();

        Arc::new(Self {
            off,
            delays,
            gates: sites.iter().map(|_| Mutex::new(None)).collect(),
            sites,
            active,
            order,
            store,
            client,
            cloudflare: solver,
            config: config.clone(),
            permits: Semaphore::new(config.concurrency.max(1)),
            romanizer,
        })
    }

    /// Where the token of Google Translate is made (`gtranslate::Bridge`; empty: nowhere).
    fn bridge(&self) -> crate::gtranslate::Bridge<'_> {
        crate::gtranslate::Bridge { url: &self.config.google_bridge_url, token: &self.config.google_bridge_token }
    }

    pub fn max_query_chars(&self) -> usize {
        self.config.max_query_chars
    }

    pub fn max_results(&self) -> usize {
        self.config.max_results
    }

    /// The query as it is asked and matched: tidied up, and in romaji if there is Japanese in it. Text that is
    /// romaji already stays as it is, so this can be done twice.
    pub fn romanize_query(&self, text: &str) -> Result<String> {
        Ok(normalize(&romaji(&normalize(text), &self.romanizer)?))
    }

    /// The romaji of each word of the text with the spaces inside the word taken out.
    fn joined_words(&self, text: &str) -> Result<String> {
        let mut words = Vec::new();

        for word in text.split_whitespace() {
            let romaji = romaji(word, &self.romanizer)?;
            words.push(normalize(&romaji.split_whitespace().collect::<String>()));
        }

        Ok(words.join(" "))
    }

    /// The index of a site by its name, searched or not (the crawl reads sites that have no search too).
    pub(crate) fn site_named(&self, name: &str) -> Option<usize> {
        self.sites.iter().position(|site| site.def.name == name)
    }

    /// Is the site one that `[search] disabled_sites` names? What is saved of it is still searched; it is not asked by a search or the prefetch.
    pub(crate) fn is_disabled(&self, index: usize) -> bool {
        self.off[index]
    }

    pub(crate) fn site(&self, index: usize) -> &Site {
        &self.sites[index]
    }

    pub(crate) fn store(&self) -> &Arc<SearchStore> {
        &self.store
    }

    /// The files of the index host of Hitomi.La, each one read after the turn of the site (`site` is its index).
    pub(crate) fn hitomi(&self, index: usize) -> HitomiFetch<'_> {
        HitomiFetch { engine: self, index }
    }

    /// The links of a page as works, with the romaji of their titles. The romaji is CPU work (the dictionary), so it is done
    /// on a thread of its own.
    pub(crate) async fn works_of(self: &Arc<Self>, links: Vec<Link>) -> std::result::Result<Vec<NewWork>, String> {
        let worker = self.clone();

        tokio::task::spawn_blocking(move || worker.with_romaji(links)).await.map_err(|e| e.to_string())
    }

    /// The works of a list page with the romaji of their titles, which is what a query is matched with. A title
    /// that cannot be converted is its own romaji.
    fn with_romaji(&self, links: Vec<Link>) -> Vec<NewWork> {
        links
            .into_iter()
            .map(|link| {
                // the language is read from the title with its flags; the title is kept without them
                let language = crate::language::detect(&link.title);
                let title = crate::language::strip_flags(&link.title);
                let converted = romaji(&title, &self.romanizer).unwrap_or_else(|_| title.clone());

                let mut extra = link.extra;
                if !extra.is_empty() {
                    // the uploader and the tags are romanized the same way, one line each
                    extra.romaji = extra.texts().iter().map(|text| romaji(text, &self.romanizer).unwrap_or_else(|_| text.clone())).collect();
                }

                NewWork { path: link.path, title, romaji: converted, language, extra }
            })
            .collect()
    }

    /// Makes the romaji of every saved work again, with the rules of this version of the program. A work whose romaji
    /// came out different is rewritten, and the searches that listed it are forgotten, so the prefetch (or the next
    /// request) asks the sites for them again. Does nothing to the works that came out the same, so it is cheap to do on
    /// every start.
    pub async fn reromanize_works(&self) -> Result<Reromanized> {
        const PAGE: u64 = 500;

        let mut done = Reromanized::default();
        let mut after: Option<(String, String)> = None;

        loop {
            let works = self.store.works_after(after.as_ref(), PAGE).await?;
            let Some(last) = works.last() else { break };

            after = Some((last.website.clone(), last.path.clone()));
            done.works += works.len();

            let changes: Vec<_> = works
                .into_iter()
                .filter_map(|work| {
                    let converted = romaji(&work.title, &self.romanizer).unwrap_or_else(|_| work.title.clone());

                    (converted != work.title_romaji).then_some((work, converted))
                })
                .collect();

            if !changes.is_empty() {
                done.changed += changes.len();
                done.forgotten += self.store.rewrite_romaji(&changes).await?;
            }

            // the server keeps answering between two pages
            tokio::task::yield_now().await;
        }

        Ok(done)
    }

    /// The indexes of the sites with these names (case does not matter), for `Request::exclude`. The name that is no site is
    /// the error.
    pub fn site_indexes(&self, names: &[String]) -> std::result::Result<Vec<usize>, String> {
        names
            .iter()
            .map(|name| {
                self.sites
                    .iter()
                    .position(|site| site.def.name.eq_ignore_ascii_case(name.trim()))
                    .ok_or_else(|| name.trim().to_string())
            })
            .collect()
    }

    /// `crawling`: the names (lower case) of the sites that this server's crawl reads; `done`: the sites whose crawl read the whole list.
    pub fn sites_info(&self, crawling: &HashSet<String>, done: &HashSet<String>) -> Vec<SiteInfo> {
        let readable: HashSet<&str> = crate::crawl::sources().into_iter().map(|(name, _)| name).collect();

        self.sites
            .iter()
            .enumerate()
            .map(|(index, site)| {
                let name = site.def.name;
                let crawl = if done.contains(name) {
                    "complete"
                } else if !readable.contains(name) {
                    "unsupported"
                } else if crawling.contains(&name.to_lowercase()) {
                    "running"
                } else {
                    "disabled"
                };

                SiteInfo {
                    name,
                    origin: site.origin().to_string(),
                    is_legal: site.def.legal,
                    support: if self.reads_through_cloudflare(site) { Support::Ready.as_str() } else { site.def.support.as_str() },
                    has_search: site.def.search.is_some(),
                    japanese: site.def.japanese,
                    active: self.active.contains(&index) || ((site.def.support == Support::Ready || self.reads_through_cloudflare(site)) && matches!(crawl, "complete" | "running")),
                    crawl,
                    note: site.def.note,
                }
            })
            .collect()
    }

    fn needs_search(&self, state: Option<&SiteState>, now: i64, refresh: bool) -> bool {
        let Some(state) = state else { return true };
        let age = now.saturating_sub(state.searched_at);
        let limit = if state.ok { self.config.ttl_hours * 3600 } else { self.config.retry_failed_minutes * 60 };

        refresh || age >= limit as i64
    }

    /// The queries a site is asked for a text: the text as written and its romaji when the text has Japanese in it and
    /// the site finds Japanese titles; the romaji alone otherwise.
    fn queries_for(&self, site: &Site, plan: &Plan) -> Vec<String> {
        let (input, romaji) = plan.for_site(site);
        let written = site.def.japanese && has_japanese(input) && input != romaji;

        if written && Self::is_slow(site) {
            vec![input.to_string()]
        } else if written {
            vec![input.to_string(), romaji.to_string()]
        } else {
            vec![romaji.to_string()]
        }
    }

    fn is_slow(site: &Site) -> bool {
        site.def.delay_ms >= SLOW_SITE_MS
    }

    /// The tidied text and its romaji, with `×` as `x` (and, for the sites that want it, as it is).
    fn plan(&self, text: &str) -> Result<Plan> {
        let input = normalize(text);
        let query = self.romanize_query(&input)?;
        let tidied = restore_times(&tidy(text));
        let kept = restore_times(&tidy(&romaji(&tidied, &self.romanizer)?));
        let times = (tidied != input || kept != query).then_some((tidied, kept));

        let words = self.joined_words(&input)?;

        Ok(Plan { input, query, words, times })
    }

    /// The sites to ask, each with the queries that are missing or old (all of them with `refresh`).
    async fn due(&self, plan: &Plan, refresh: bool, exclude: &[usize]) -> Result<Vec<(usize, Vec<String>)>> {
        let now = unix_now();
        let mut states: HashMap<String, HashMap<String, SiteState>> = HashMap::new();
        let mut due = Vec::new();
        // the sites whose list is read to its end are in the database already
        let crawled = if self.config.skip_crawled && !refresh { self.store.crawl_done().await? } else { Vec::new() };

        for &index in &self.active {
            // a site that the request leaves out is neither asked nor looked up
            if exclude.contains(&index) || crawled.iter().any(|name| name == self.sites[index].def.name) {
                continue;
            }

            let site = &self.sites[index];
            let mut missing = Vec::new();

            for text in self.queries_for(site, plan) {
                if !states.contains_key(&text) {
                    let known = self.store.states(&text).await?;
                    states.insert(text.clone(), known);
                }

                if self.needs_search(states[&text].get(site.def.name), now, refresh) {
                    missing.push(text);
                }
            }

            if !missing.is_empty() {
                due.push((index, missing));
            }
        }

        Ok(due)
    }

    /// Is the query fetched from every site (in every form a site is asked), and not too long ago? (The prefetch
    /// skips such a query.)
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn is_fresh(&self, query: &str) -> Result<bool> {
        self.is_fresh_without(query, &[]).await
    }

    /// Like `is_fresh`, without the sites in `exclude`.
    pub async fn is_fresh_without(&self, query: &str, exclude: &[usize]) -> Result<bool> {
        let plan = self.plan(query)?;

        Ok(self.due(&plan, false, exclude).await?.is_empty())
    }

    /// The searched sites whose whole list the crawl has read: their works are saved already, so the prefetch leaves them out and
    /// only asks the sites that have no list.
    pub async fn crawled_sites(&self) -> Result<Vec<usize>> {
        let done = self.store.crawl_done().await?;

        Ok(self.active.iter().copied().filter(|&index| done.iter().any(|name| name == self.sites[index].def.name)).collect())
    }

    /// Asks `query` to the sites whose answer is missing or older than `ttl_hours` (a failure: `retry_failed_minutes`),
    /// and saves the works that are new. A slow site is asked too: the prefetch is the job of the sites that have no whole list.
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn fetch(self: &Arc<Self>, query: &str) -> Result<Fetched> {
        self.fetch_with(query, false, &[]).await
    }

    /// Like `fetch`; with `refresh` every site is asked, whether its answer is up to date or not.
    pub async fn fetch_with(self: &Arc<Self>, query: &str, refresh: bool, exclude: &[usize]) -> Result<Fetched> {
        let plan = self.plan(query)?;

        if plan.query.is_empty() {
            return Err("the query is empty".into());
        }

        let mut fetched = Fetched::default();
        let mut tasks = tokio::task::JoinSet::new();

        for (index, texts) in self.due(&plan, refresh, exclude).await? {
            fetched.asked.insert(index);

            let engine = self.clone();
            tasks.spawn(async move { engine.search_site(index, texts).await });
        }

        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(new) => fetched.new.extend(new),
                Err(e) => log::error!("a search task died: {e}"),
            }
        }

        Ok(fetched)
    }

    /// The answer to a request: the sites are asked (unless the request says not to), and then the saved works
    /// whose title has every word of the query are the result.
    ///
    /// The works that match are places in the lists of candidates until the end: only the works of the answer (`limit`) are copied into a `Hit`
    /// (a word that 700,000 works have costs a few million copies otherwise).
    pub async fn search(self: &Arc<Self>, request: &Request<'_>) -> Result<Outcome> {
        let mut laps = crate::utils::Laps::new();
        let Merged { sets, items, mut meta, .. } = self.search_all(request).await?;
        laps.lap("search_all");

        // the search took one work more than the limit: when it is there, the answer goes on
        meta.has_more = items.len() > request.limit.max(1);
        meta.results = items.iter().take(request.limit.max(1)).map(|item| self.hit_of(&sets[item.set as usize], item)).collect();
        laps.lap("count");
        self.fill_english(&mut meta.results).await?;
        laps.lap("fill_english");

        text_log!(info, "timing of the search {:?} (live {:?}, {} works): {laps}", request.query, request.live, meta.results.len(); "timing of the search (live {:?}, {} works): {laps}", request.live, meta.results.len());

        Ok(meta)
    }

    /// The work of a place of a list of candidates, copied.
    fn hit_of(&self, set: &Candidates, item: &Item) -> Hit {
        let work = &set.works[item.index as usize];
        let site = &self.sites[item.site as usize];

        Hit {
            website: set.websites[work.site as usize].clone(),
            is_legal: site.def.legal,
            url: site.address(&work.path),
            path: work.path.clone(),
            title: work.title.clone(),
            title_romaji: work.title_romaji.clone(),
            title_english: None,
            language: work.language.as_deref().map(|codes| codes.split(',').map(str::to_string).collect()).unwrap_or_default(),
            is_new: item.is_new,
        }
    }

    /// `search` with every work in `items`: the works of the English (or Japanese) title are in it, once.
    async fn search_all(self: &Arc<Self>, request: &Request<'_>) -> Result<Merged> {
        let mut laps = crate::utils::Laps::new();

        // the indexes answer a query and its other title as one search: the works of either, the best score first (a work that has both is the
        // best, then the ones that have the query, then the ones that have only the other title)
        if let Some(other) = self.other_title(request).await {
            laps.lap("other title");

            if self.indexable(request.query) && self.indexable(&other.text) {
                let first = self.search_one(request, None, Some(&other.text)).await?;
                laps.lap("search of both titles");
                let mut merged = Merged { sets: vec![first.set], items: first.items, indexed: first.indexed, meta: first.meta };
                if other.japanese {
                    merged.meta.translation_ja = Some(other.translated);
                } else {
                    merged.meta.translation = Some(other.translated);
                }
                text_log!(info, "timing of the search of {:?} and its other title: {laps}", request.query; "timing of the search of both titles: {laps}");

                return Ok(merged);
            }
        }

        let first = self.search_one(request, None, None).await?;
        laps.lap("first search");
        let merged = Merged { sets: vec![first.set], items: first.items, indexed: first.indexed, meta: first.meta };
        let merged = self.search_all_more(request, merged, &mut laps).await;
        text_log!(info, "timing of the two searches of {:?}: {laps}", request.query; "timing of the two searches: {laps}");

        merged
    }

    /// Can the indexes answer the text (it has words of 3 characters or more, or letters)?
    fn indexable(&self, text: &str) -> bool {
        let Ok(plan) = self.plan(text) else { return false };

        Terms::new(&plan.words).matcher().is_some() && !self.sites.iter().any(|site| site.def.name.chars().count() < 3)
    }

    /// The other title of a request: the Japanese title of a query that is not in Japanese, the English title of one that is. None when the
    /// request does not translate, or the translation is the query itself.
    async fn other_title(self: &Arc<Self>, request: &Request<'_>) -> Option<OtherTitle> {
        if request.translator == Translator::None {
            return None;
        }

        // a query without Japanese: its Japanese title is searched too (the same as the English title of a query in Japanese)
        let (found, japanese) = if !crate::query::has_japanese(request.query) {
            if !request.query.chars().any(|c| c.is_ascii_alphabetic()) {
                return None;
            }

            let found = self.japanese_of(request.query, request.translator, request.live).await?;

            (Translated { text: found.japanese.trim().to_string(), source: found.source }, true)
        } else {
            // a failure leaves the English search out, not the search
            let found = self.english_of(request.query, request.translator, request.live).await?;

            (Translated { text: found.english.trim().to_string(), source: found.source }, false)
        };

        if found.text.is_empty() || crate::hitomi::squash(&found.text) == crate::hitomi::squash(request.query) {
            return None;
        }

        Some(OtherTitle { text: found.text.clone(), translated: found, japanese })
    }

    /// The search of the other title of a request (`search_all` does it for a query that is not in Japanese, and for one that is): the
    /// works that the answer does not have yet are put after it.
    async fn search_title(self: &Arc<Self>, request: &Request<'_>, text: &str, merged: &mut Merged) -> bool {
        // the indexes answer the other title too when they answered the first one: what the first found is left out, by the indexes
        let after = Searched {
            indexed: merged.indexed,
            items: merged.items.len(),
        };
        match self.search_one(&Request { query: text, translator: Translator::None, ..*request }, Some(after), None).await {
            Ok(more) => {
                // a work that is in the answer already (the same address) is not in it twice
                let known: HashSet<(&str, &str)> = merged.items.iter().map(|item| self.address_of(&merged.sets, item)).collect();
                let set = merged.sets.len() as u8;
                let added: Vec<Item> = more
                    .items
                    .into_iter()
                    .filter(|item| !known.contains(&self.address_of(std::slice::from_ref(&more.set), &Item { set: 0, ..*item })))
                    .map(|item| Item { set, ..item })
                    .collect();

                merged.items.extend(added);
                merged.sets.push(more.set);

                true
            }
            Err(e) => {
                // not a failure: the other title is left out when the indexes cannot answer it (a word that is a number...), so it is an info line: `[log] queries = errors` keeps the query out of it
                text_log!(info, "cannot search the title {text:?} of {:?}: {e}", request.query; "cannot search the other title of a query: {e}");

                false
            }
        }
    }

    /// The origin of the site and the path of a work: its address in two pieces, with no copy.
    fn address_of<'a>(&'a self, sets: &'a [Arc<Candidates>], item: &Item) -> (&'a str, &'a str) {
        (self.sites[item.site as usize].origin(), sets[item.set as usize].works[item.index as usize].path.as_str())
    }

    /// The rest of `search_all` when the indexes cannot answer the query and its other title as one: the other title is searched, and its works are put
    /// after the answer.
    async fn search_all_more(self: &Arc<Self>, request: &Request<'_>, mut merged: Merged, laps: &mut crate::utils::Laps) -> Result<Merged> {
        let Some(other) = self.other_title(request).await else { return Ok(merged) };
        laps.lap("other title");

        let searched = self.search_title(request, &other.text, &mut merged).await;
        laps.lap("search of the other title");
        if searched {
            if other.japanese {
                merged.meta.translation_ja = Some(other.translated);
            } else {
                merged.meta.translation = Some(other.translated);
            }
        }

        Ok(merged)
    }

    /// The search of one query (`search` does it for the English title too). The works are places in the candidates (`items`); `meta.results`
    /// is empty.
    async fn search_one(self: &Arc<Self>, request: &Request<'_>, after: Option<Searched>, other: Option<&str>) -> Result<Lite> {
        let mut laps = crate::utils::Laps::new();
        let plan = self.plan(request.query)?;
        let terms = Terms::new(&plan.words);
        laps.lap("plan");

        if terms.is_empty() {
            return Err("the query is empty".into());
        }

        // Hitomi.La is searched only when its whole list is saved: asked live (its index files, a few dozen requests) a search takes far too long
        let mut exclude: Vec<usize> = request.exclude.to_vec();
        let unlisted = self.hitomi_unlisted().await?;
        if let Some(index) = unlisted {
            exclude.push(index);
        }
        let exclude = exclude.as_slice();
        laps.lap("hitomi list");

        let fetched = match request.live {
            Live::Off => Fetched::default(),
            Live::Diff => self.fetch_with(request.query, false, exclude).await?,
            Live::Force => self.fetch_with(request.query, true, exclude).await?,
        };

        // the sites are asked for the other title too
        let fetched = match (other, request.live) {
            (Some(text), Live::Diff | Live::Force) => {
                let mut fetched = fetched;
                let more = self.fetch_with(text, request.live == Live::Force, exclude).await?;
                fetched.asked.extend(more.asked);
                fetched.new.extend(more.new);
                fetched
            }
            _ => fetched,
        };

        laps.lap("sites asked");

        // the indexes answer a search whose words they know (counts and the head of the answer in milliseconds); any other is read row by row.
        // The other title of a search that the indexes answered is asked of them too (what the first search found is left out)
        // (the trigram index has no key for a name of less than 3 characters: the sites of the tests have such names)
        let matcher = match &after {
            Some(after) if !after.indexed => None,
            _ if self.sites.iter().any(|site| site.def.name.chars().count() < 3) => None,
            _ => terms.matcher(),
        };
        if matcher.is_none() && after.as_ref().is_some_and(|after| after.indexed) {
            return Err("the indexes cannot answer the other title".into());
        }
        // the other title as one search with the query (`search_all` checked that the indexes answer it)
        let other_matcher = match other {
            Some(text) => Some(Terms::new(&self.plan(text)?.words).matcher().ok_or("the indexes cannot answer the other title")?),
            None => None,
        };

        let (candidates, items, indexed, rows) = match &matcher {
            Some(matcher) => {
                let mut matchers = vec![(matcher, 1.0_f32)];

                // a work of the other title (the translation of the query) scores less, so a work that has the query itself comes first (`[search.score] translation`)
                matchers.extend(other_matcher.as_ref().map(|other| (other, self.config.score.translation)));

                self.indexed_items(request, &matchers, after.as_ref(), &fetched).await?
            }
            None => {
                let (candidates, items) = self.scanned_items(&terms, &fetched).await?;
                laps.lap("candidates and match");
                let rows = candidates.len();

                (candidates, items, false, rows)
            }
        };
        laps.lap("found");

        // the works that have almost all the tags of the work the query names come after the works of that title (`[search.related]`): only the plain
        // indexed answer of the first page has them (a query that is one of the titles of the plan is answered on top of it, and that order decides)
        let (candidates, items) = match (self.config.related.enabled, indexed, after.is_none()) {
            (true, true, true) => self.related_items(request, &terms, matcher.as_ref(), &fetched, candidates, items).await?,
            _ => (candidates, items),
        };

        let reports = self.reports(&plan, &fetched.asked, request.live != Live::Off, exclude, request.exclude).await?;
        laps.lap("site reports");
        text_log!(info, "timing of the search of {:?} ({rows} candidates): {laps}", request.query; "timing of the search of a query ({rows} candidates): {laps}");

        let meta = Outcome {
            sites: {
                let mut sites = reports;
                if let Some(index) = unlisted.filter(|index| !request.exclude.contains(index)) {
                    sites.push(SiteReport {
                        website: self.sites[index].def.name.to_string(),
                        status: "disabled",
                        queries: Vec::new(),
                        count: 0,
                        error: Some("the whole list of the site is not saved yet".to_string()),
                        searched_at: None,
                    });
                }
                sites
            },
            input: plan.input,
            terms: terms.keys().into_iter().map(str::to_string).collect(),
            has_more: false,
            results: Vec::new(),
            query: plan.query,
            translation: None,
            translation_ja: None,
        };

        Ok(Lite { set: candidates, items, indexed, meta })
    }

    /// All the sites, in the order of the answer (the searched sites first).
    fn sites_in_order(&self) -> Vec<usize> {
        // the works that are saved of a site that is not asked (it is off in the config, excluded by the request, or its list is not whole yet)
        // are in the answer too, after the works of the sites that are asked
        let mut sites: Vec<usize> = (0..self.sites.len()).collect();
        sites.sort_by_key(|index| self.order.get(self.sites[*index].def.name).copied().unwrap_or(usize::MAX));

        sites
    }

    /// The works of the answer by reading the saved rows that have the words one by one (a word that is a number, a short piece that is not
    /// letters): the matching works as places in their candidates, in the order of the answer (the smallest row number first), once each address.
    async fn scanned_items(&self, terms: &Terms, fetched: &Fetched) -> Result<(Arc<Candidates>, Vec<Item>)> {
        let candidates = self.store.candidates(&terms.prefilters()).await?;

        // the searched site of each name the candidates have: found once, not for each of the rows (a site that is left out does not answer,
        // whatever was saved of it)
        let site_of: Vec<Option<usize>> = candidates
            .websites
            .iter()
            .map(|name| (0..self.sites.len()).find(|index| self.sites[*index].def.name == name))
            .collect();
        let nothing_is_new = fetched.new.is_empty();
        let mut items: Vec<Item> = Vec::new();

        // the candidates are the newest rows first: the answer is in the order of the indexes, the smallest row number first
        for (index, work) in candidates.works.iter().enumerate().rev() {
            let Some(site) = site_of[work.site as usize] else { continue };

            // the name has to be in the title outside its parentheses ("work (COMIC kairakuten 2018 8)" is a work of the issue)
            if terms.matches_key(&work.title_romaji, &work.title_key) {
                let is_new = !nothing_is_new && fetched.new.contains(&(candidates.websites[work.site as usize].clone(), work.path.clone()));

                items.push(Item { set: 0, index: index as u32, site: site as u16, is_new });
            }
        }

        let origins: Vec<String> = self.sites.iter().map(|site| site.origin().to_lowercase()).collect();
        let items = dedupe_items(&candidates.works, &origins, items);
        let items = rank_first(items, self.config.rank_window, |item| terms.answer_tier(&candidates.works[item.index as usize].title_romaji));

        Ok((candidates, items))
    }

    /// How many works have all the words of `query`, and how many of them each site has (the sites with none are left out). A search does not
    /// count (it only tells whether there is a next page): this is the `count` command. Returns (all, sites in the order of the answer).
    pub async fn count(&self, query: &str) -> Result<(usize, Vec<(&'static str, bool, usize)>)> {
        let plan = self.plan(query)?;
        let terms = Terms::new(&plan.words);
        let matcher = terms.matcher().ok_or("the indexes cannot count this query (no word of 3 letters or more)")?;
        let total = self.store.count_found(&matcher).await?;
        let found = self.store.count_found_by_site(&matcher).await?;
        let mut sites = Vec::new();

        for index in self.sites_in_order() {
            let name = self.sites[index].def.name;
            if let Some((_, count)) = found.iter().find(|(site, _)| site == name) {
                sites.push((name, self.sites[index].def.legal, *count));
            }
        }

        Ok((total, sites))
    }

    /// The works of the answer from the indexes of the database (nothing is counted): the smallest row number first (the first added first),
    /// whatever the site (one read; the same request has the same order every time), `request.limit` works and one more, which tells whether the answer goes on. `after` is
    /// an earlier search of the same request: its works are among those it finds again, so that many more are read. Returns the head as
    /// candidates and places, and how many rows were read.
    async fn indexed_items(
        &self,
        request: &Request<'_>,
        matchers: &[(&crate::query::Matcher, f32)],
        after: Option<&Searched>,
        fetched: &Fetched,
    ) -> Result<(Arc<Candidates>, Vec<Item>, bool, usize)> {
        // the places of the answer that the earlier search left; it has every one of its works in `Merged::items` when it did not fill the answer
        // (one work more than the limit: it tells whether the answer goes on)
        let spare = after.map_or(0, |after| after.items);
        let left = (request.limit.max(1) + 1).saturating_sub(spare);

        let mut websites: Vec<String> = Vec::new();
        let mut works: Vec<Candidate> = Vec::new();
        let mut items: Vec<Item> = Vec::new();

        if left > 0 {
            // the works of the earlier search that this one finds again are among the rows, so that many more are read
            // the index gives the best answers first (by score); the answer needs only `left + spare` of them
            let wanted = left + spare;
            let found = self.store.top_found(matchers, wanted).await?;

            for (name, mut row) in found.into_iter().take(wanted) {
                // the work of a site that is not in the list (it was removed from the code) is not in the answer
                let Some(index) = self.site_named(&name) else { continue };
                let place = match websites.iter().position(|known| *known == name) {
                    Some(place) => place,
                    None => {
                        websites.push(name.clone());
                        websites.len() - 1
                    }
                };
                row.site = place as u16;
                let is_new = !fetched.new.is_empty() && fetched.new.contains(&(name, row.path.clone()));

                items.push(Item { set: 0, index: works.len() as u32, site: index as u16, is_new });
                works.push(row);
            }
        }

        let rows = works.len();

        Ok((Arc::new(Candidates { works, websites }), items, true, rows))
    }

    /// The works that have almost all the tags of the work the query names (`[search.related]`): they come right after the works whose title is the
    /// query, and take places of the answer rather than adding to it (the page keeps its size, and whether the answer goes on is told as before).
    /// None is put in when the query is not the title of a saved work (a title that only starts with it, or has it in the middle, is not the work that
    /// was asked for), or that work has no tags.
    async fn related_items(
        &self,
        request: &Request<'_>,
        terms: &Terms,
        matcher: Option<&crate::query::Matcher>,
        fetched: &Fetched,
        candidates: Arc<Candidates>,
        mut items: Vec<Item>,
    ) -> Result<(Arc<Candidates>, Vec<Item>)> {
        // the title that is the query itself: the words of the query folded the way a title is (`title_key`), so `rashou mon` and `Rashou Mon` are the
        // same title, and the words next to each other that are letters of one word do not count
        let query = terms.keys().concat();
        let Some(target) = candidates.works.iter().find(|work| crate::query::title_key(&work.title_romaji) == query) else {
            return Ok((candidates, items));
        };
        let tags = self.store.tags_of(&candidates.websites[target.site as usize], &target.path).await?;

        if tags.is_empty() {
            return Ok((candidates, items));
        }

        let found = self.store.related_found(&tags, self.config.related.most).await?;
        let mut works = candidates.works.clone();
        let mut websites = candidates.websites.clone();
        // the address of every work of the answer: a related work that is there already keeps its place
        let mut known: HashSet<(u16, String)> = works.iter().map(|work| (work.site, work.path.clone())).collect();
        let mut related: Vec<Item> = Vec::new();

        for (name, mut work) in found {
            let Some(site) = self.site_named(&name) else { continue };
            let place = match websites.iter().position(|known| *known == name) {
                Some(place) => place,
                None => {
                    websites.push(name.clone());
                    websites.len() - 1
                }
            };
            work.site = place as u16;

            if !known.insert((work.site, work.path.clone())) {
                continue;
            }

            // a work that the query finds itself keeps its place in the answer: it is one of the works of the title, wherever its score puts it, and
            // putting it after the first one as well would show it twice (page by page too: the answer of a page is cut after this)
            if matcher.is_some_and(|matcher| matcher.accepts(&work.title_key, &work.title_romaji)) {
                continue;
            }
            let is_new = !fetched.new.is_empty() && fetched.new.contains(&(name, work.path.clone()));

            related.push(Item { set: 0, index: works.len() as u32, site: site as u16, is_new });
            works.push(work);
        }

        // the best work of that title stays first, the related works follow it, and everything else after them (a page is short: the works of the query
        // itself would fill it and leave no room for them if they came after every one of those)
        let after_the_title = items.iter().position(|item| terms.answer_tier(&candidates.works[item.index as usize].title_romaji) == 0).map_or(0, |place| place + 1);
        items.splice(after_the_title..after_the_title, related);
        // the page keeps its size and its one work more (the answer goes on when there is one): the related works take places of the rest
        items.truncate(request.limit.max(1) + 1);

        Ok((Arc::new(Candidates { works, websites }), items))
    }

    /// Whether Hitomi.La is one of the sites and its whole list is not saved yet (its crawl has not reached the end): its search and its
    /// translations are not used then.
    pub async fn hitomi_waits_for_its_list(&self) -> Result<bool> {
        let Some(site) = self.sites.iter().find(|site| site.def.format == Format::Hitomi) else { return Ok(false) };
        let done = self.store.crawl_done().await?;

        Ok(!done.iter().any(|name| name == site.def.name))
    }

    /// The index of Hitomi.La when it is one of the searched sites and its whole list is not saved (the crawl has not reached the end):
    /// it is not searched then.
    async fn hitomi_unlisted(&self) -> Result<Option<usize>> {
        let Some(&index) = self.active.iter().find(|&&index| self.sites[index].def.format == Format::Hitomi) else { return Ok(None) };
        let done = self.store.crawl_done().await?;

        Ok((!done.iter().any(|name| name == self.sites[index].def.name)).then_some(index))
    }

    /// Writes the English title of the works (`Hit::title_english`) from what is saved: no request to a site.
    async fn fill_english(&self, hits: &mut [Hit]) -> Result<()> {
        let key_of = |title: &str| crate::hitomi::squash(&crate::query::work_title(title, true));
        let mut wanted: Vec<String> = Vec::new();

        for hit in hits.iter_mut() {
            if let Some((english, _)) = crate::hitomi::title_pair(&hit.title) {
                // both titles are the work's own
                hit.title_english = Some(Translated { text: english, source: "official".to_string() });
            } else if !crate::query::has_japanese(&hit.title) {
                // a title in Latin letters, or in the language it names: only an English one is the English title
                if hit.language.is_empty() || hit.language.iter().any(|code| code == "en") {
                    hit.title_english = Some(Translated { text: hit.title.clone(), source: "official".to_string() });
                }
            } else {
                wanted.push(key_of(&hit.title));
            }
        }

        if wanted.is_empty() {
            return Ok(());
        }
        let found = self.store.english_titles(&wanted).await?;

        for hit in hits.iter_mut().filter(|hit| hit.title_english.is_none() && crate::query::has_japanese(&hit.title)) {
            if let Some((english, source)) = found.get(&key_of(&hit.title)) {
                // Hitomi.La's English title is the work's own; Google's is a translation
                hit.title_english = Some(Translated { text: english.clone(), source: if source == "google" { "google" } else { "official" }.to_string() });
            }
        }

        Ok(())
    }

    async fn reports(&self, plan: &Plan, asked: &HashSet<usize>, may_ask: bool, exclude: &[usize], excluded: &[usize]) -> Result<Vec<SiteReport>> {
        let mut states: HashMap<String, HashMap<String, SiteState>> = HashMap::new();
        let mut reports = Vec::new();

        for &index in &self.active {
            // a site the request leaves out is told apart (it was not asked); one that is left out for another reason (Hitomi.La, while its list
            // is not whole) has a report of its own
            if excluded.contains(&index) {
                reports.push(SiteReport {
                    website: self.sites[index].def.name.to_string(),
                    status: "excluded",
                    queries: Vec::new(),
                    count: 0,
                    error: None,
                    searched_at: None,
                });
                continue;
            }
            if exclude.contains(&index) {
                continue;
            }

            let site = &self.sites[index];
            let name = site.def.name;
            let queries = self.queries_for(site, plan);
            let mut known: Vec<SiteState> = Vec::new();

            for text in &queries {
                if !states.contains_key(text) {
                    states.insert(text.clone(), self.store.states(text).await?);
                }
                known.extend(states[text].get(name).cloned());
            }

            let failed = known.iter().find(|state| !state.ok);

            reports.push(SiteReport {
                website: name.to_string(),
                status: match failed {
                    Some(_) => "failed",
                    None if asked.contains(&index) => "searched",
                    None if may_ask => "cached",
                    None => "not searched",
                },
                queries,
                count: known.iter().map(|s| s.count).sum(),
                error: failed.and_then(|s| s.error.clone()),
                searched_at: known.iter().map(|s| s.searched_at).max(),
            });
        }

        // the sites that `disabled_sites` names are not asked either, and are told apart (their saved works are in the answer)
        for index in (0..self.sites.len()).filter(|index| self.off[*index]) {
            reports.push(SiteReport {
                website: self.sites[index].def.name.to_string(),
                status: "disabled",
                queries: Vec::new(),
                count: 0,
                error: None,
                searched_at: None,
            });
        }

        Ok(reports)
    }

    /// Asks one site its queries, one after the other, and saves what it answered. Returns the (site, path) of the
    /// works that were new.
    async fn search_site(self: Arc<Self>, index: usize, queries: Vec<String>) -> Vec<(String, String)> {
        let Ok(_permit) = self.permits.acquire().await else { return Vec::new() };
        let name = self.sites[index].def.name;
        let mut found = Vec::new();

        for query in queries {
            let started = Instant::now();

            // the request is async; the romaji (the analyzer) is CPU work, so it runs on a blocking thread
            let outcome = match self.request(index, &query).await {
                Ok(links) => {
                    let worker = self.clone();

                    tokio::task::spawn_blocking(move || worker.with_romaji(links))
                        .await
                        .map_err(|e| format!("the romaji task died: {e}"))
                }
                Err(e) => Err(e),
            };

            match &outcome {
                Ok(links) => text_log!(debug, "search {name}: {} works in {:?} ({query})", links.len(), started.elapsed(); "search {name}: {} works in {:?}", links.len(), started.elapsed()),
                Err(error) => text_log!(warn, "search {name}: {error} ({query})"; "search {name}: {error}"),
            }

            // a list as long as the most that is kept may have been cut: then a work that is missing is not gone
            let complete = outcome.as_ref().is_ok_and(|links| links.len() < self.config.max_results_per_site);

            match self.store.save(&query, name, unix_now(), &outcome, complete).await {
                Ok(new) => found.extend(new.into_iter().map(|path| (name.to_string(), path))),
                Err(e) => log::error!("cannot save the search of {name}: {e}"),
            }
        }

        found
    }

    /// The request to a site. Waits for its turn first.
    async fn request(&self, index: usize, query: &str) -> std::result::Result<Vec<Link>, String> {
        let site = &self.sites[index];

        if site.def.format == Format::Hitomi {
            return self.request_hitomi(index, query).await;
        }

        let url = site.search_url(query).ok_or_else(|| "the site has no search".to_string())?;
        let (page_url, body) = self.get_page(index, &url).await?;

        site.read(&page_url, &body, self.config.max_results_per_site)
    }

    /// Asks the top page of every site of Support::Cloudflare: its name and the size of the page, or why not (for `cloudflare-check`).
    pub async fn check_cloudflare_sites(&self) -> Vec<(&'static str, std::result::Result<usize, String>)> {
        let mut found = Vec::new();

        for (index, site) in self.sites.iter().enumerate() {
            if site.def.support == Support::Cloudflare || site.def.plain_agent {
                found.push((site.def.name, self.get_page(index, site.origin()).await.map(|(_, body)| body.len())));
            }
        }

        found
    }

    /// Is the site behind a Cloudflare challenge that `[cloudflare]` gets past?
    fn reads_through_cloudflare(&self, site: &Site) -> bool {
        site.def.support == Support::Cloudflare && self.cloudflare.is_some()
    }

    /// The client to ask a site with, and the cookie it needs: the passport of `[cloudflare]` for a site behind a challenge, the plain client for the others.
    async fn client_of(&self, site: &Site) -> std::result::Result<(reqwest::Client, Option<String>), String> {
        match &self.cloudflare {
            Some(solver) if site.def.support == Support::Cloudflare => {
                let (client, cookie) = solver.client_for(site.origin()).await?;
                Ok((client, Some(cookie)))
            }
            _ => Ok((self.client.clone(), None)),
        }
    }

    /// A page of a site (the address it ended at, and its text), after the turn of the site. A 429 is waited for once. A
    /// Cloudflare challenge and any status but 200 are errors.
    pub(crate) async fn get_page(&self, index: usize, url: &str) -> std::result::Result<(String, String), String> {
        let site = &self.sites[index];
        let mut asked_again = false;
        let mut renewed = false;
        let (status, page_url, body) = loop {
            self.wait_turn(index).await;

            let (client, passport_cookie) = self.client_of(site).await?;
            let mut request = client.get(url).header("Accept-Language", "ja,en;q=0.8");
            request = if site.def.plain_agent {
                // a browser's User-Agent is what this site's Cloudflare rule challenges
                request.header("User-Agent", PLAIN_USER_AGENT).header("Accept", "text/html,*/*;q=0.8")
            } else {
                // the headers a browser sends for a page: Cloudflare reads them with the TLS and HTTP/2 of the client
                request
                    .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8")
                    .header("Sec-CH-UA", "\"Chromium\";v=\"126\", \"Google Chrome\";v=\"126\", \"Not-A.Brand\";v=\"24\"")
                    .header("Sec-CH-UA-Mobile", "?0")
                    .header("Sec-CH-UA-Platform", "\"Windows\"")
                    .header("Upgrade-Insecure-Requests", "1")
                    .header("Sec-Fetch-Dest", "document")
                    .header("Sec-Fetch-Mode", "navigate")
                    .header("Sec-Fetch-Site", "none")
                    .header("Sec-Fetch-User", "?1")
            };
            if let Some(cookie) = &passport_cookie {
                request = request.header("Cookie", cookie.as_str());
            } else if let Some(cookie) = site.def.cookie {
                request = request.header("Cookie", cookie);
            }

            // the error of reqwest has the address, and the address has the query: it is left out of the message
            let response = request.send().await.map_err(|e| e.without_url().to_string())?;
            let status = response.status().as_u16();

            // too many requests: wait as long as the site says (not too long), and ask once more
            if status == 429 && !asked_again {
                let wait = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .unwrap_or(DEFAULT_RETRY_WAIT_SECS)
                    .min(MAX_RETRY_WAIT_SECS);

                log::debug!("search {}: HTTP 429, asking again in {wait} s", site.def.name);
                asked_again = true;
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }

            let page_url = response.url().to_string();
            let bytes = response.bytes().await.map_err(|e| e.without_url().to_string())?;
            let page = String::from_utf8_lossy(&bytes).into_owned();

            // Cloudflare turned the page away although the cookie was sent: the passport is old, the server of the cookies is asked for a new one (once)
            if passport_cookie.is_some() && !renewed && (matches!(status, 403 | 429 | 503) || is_challenge(status, &page)) {
                if let Some(solver) = &self.cloudflare {
                    log::debug!("search {}: HTTP {status} with the cookie of [cloudflare], asking for a new one", site.def.name);
                    solver.forget(site.origin()).await;
                    renewed = true;
                    continue;
                }
            }

            break (status, page_url, page);
        };

        if is_challenge(status, &body) {
            return Err("blocked by a Cloudflare challenge".to_string());
        }
        // E-Hentai answers 200 with a short page that says the address is banned for a while: not a page without works
        if body.len() < 2000 && body.contains("temporarily banned") {
            // the whole page (under 2000 bytes) is kept: it says how long the ban lasts
            let text = body.split_whitespace().collect::<Vec<_>>().join(" ");
            return Err(format!("the address is banned by the site for a while ({text})"));
        }
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }

        Ok((page_url, body))
    }

    /// Asks for the page of a work, after the turn of the site, and says whether the page is gone (`rule`): `Some(true)` it is gone, `Some(false)`
    /// it is there, `None` nothing can be said (the request failed, or the answer is no sign).
    pub(crate) async fn probe(&self, index: usize, url: &str, rule: GoneRule) -> Option<Looked> {
        self.wait_turn(index).await;

        let (client, passport_cookie) = self.client_of(&self.sites[index]).await.ok()?;
        let mut request = client.get(url).header("Accept-Language", "ja,en;q=0.8");
        if let Some(cookie) = &passport_cookie {
            request = request.header("Cookie", cookie.as_str());
        } else if let Some(cookie) = self.sites[index].def.cookie {
            // the same as the pages of the lists: FANZA sends a page that is not the work's to a client without the age cookie
            request = request.header("Cookie", cookie);
        }
        let response = request.send().await.ok()?;
        let status = response.status().as_u16();
        let final_url = response.url().to_string();
        let final_path = response.url().path().to_string();
        let body = response.text().await.ok()?;
        let name = self.sites[index].def.name;
        let mut gone = page_status(rule, status, &final_path, &body);
        let (title, tags) = if gone == Some(false) { (crate::titles::title_of_page(name, &body), sites::detail_tags(name, &body)) } else { (None, Vec::new()) };

        // a page is there only when it shows its work: an answer of 200 without a title is taken as a page that is gone (what the page of a work that is gone looks like
        // is learned from the log, which has its address), unless it is the challenge of the site; `titleless` lets the verification hold back when it is the rule that is wrong
        let mut odd = None;
        let mut titleless = false;
        if gone == Some(false) && title.is_none() {
            odd = Some(format!("200 but no title: HTTP {status}, {final_url}, {} bytes: {}", body.len(), snippet(&body)));
            if !sites::is_challenge(status, &body) {
                gone = Some(true);
                titleless = true;
            } else {
                gone = None;
            }
        } else if gone.is_none() {
            odd = Some(format!("no sign: HTTP {status}, {final_url}, {} bytes: {}", body.len(), snippet(&body)));
        }

        Some(Looked { gone, title, tags, odd, titleless })
    }

    /// The search of Hitomi.La (`hitomi.rs`): a few dozen small requests to its index files, each one after its turn.
    async fn request_hitomi(&self, index: usize, query: &str) -> std::result::Result<Vec<Link>, String> {
        crate::hitomi::search(&mut HitomiFetch { engine: self, index }, query, self.config.max_results_per_site).await
    }

    /// The title of the work whose page is at `url` (`read_title`), with its Japanese title, its romaji and its English title
    /// (what is saved: nothing is asked for them, as in a search).
    pub async fn title_of(&self, url: &str, live: Live) -> std::result::Result<TitleInfo, Option<String>> {
        let (website, title, source) = self.read_title(url, live).await?;
        let title_romaji = self.romanize_query(&title).map_err(|e| Some(e.to_string()))?;
        let title_japanese = match crate::hitomi::title_pair(&title) {
            Some((_, japanese)) => Some(japanese),
            None => crate::query::has_japanese(&title).then(|| title.clone()),
        };
        let mut hits = [Hit {
            website: website.to_string(),
            is_legal: false,
            path: String::new(),
            url: url.to_string(),
            language: crate::language::detect_all(&title).into_iter().map(str::to_string).collect(),
            title: title.clone(),
            title_romaji: title_romaji.clone(),
            title_english: None,
            is_new: false,
        }];
        self.fill_english(&mut hits).await.map_err(|e| Some(e.to_string()))?;
        let [hit] = hits;

        Ok(TitleInfo { website, title, source, title_japanese, title_romaji, title_english: hit.title_english })
    }

    /// The title of the work whose page is at `url`. The saved works answer first: the address is cleaned (the fragment, the
    /// locale and the parameters that do not name the work are dropped, `/view/1/2` is `/gallery/1`) and looked up by its path,
    /// with and without the slash at the end, so an address with more in it than the page needs still finds the work. A work
    /// that is not saved is read from its page, the way the bot reads it (Hitomi.La: from the file of the gallery). `live`:
    /// `off` answers from the database alone, `diff` (the default) falls back to the page, `force` always asks the page.
    /// Returns the site, the title and where it is from (`database` or `page`). `Err(None)`: no site has such a page;
    /// `Err(Some(why))`: no title.
    async fn read_title(&self, url: &str, live: Live) -> std::result::Result<(&'static str, String, &'static str), Option<String>> {
        let Some((index, site)) = self.sites.iter().enumerate().find(|(_, site)| site.matches(url)) else { return Err(None) };
        let name = site.def.name;
        let hitomi = site.def.format == Format::Hitomi;
        let gallery_id: Option<u32> = if hitomi {
            static ID: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let id = ID.get_or_init(|| regex::Regex::new(r"/(?:[^/]*-)?(\d+)\.html").unwrap());

            id.captures(url).and_then(|c| c[1].parse().ok())
        } else {
            None
        };
        let cleaned = site.clean(url);
        let path = match gallery_id {
            Some(id) => Some(format!("/galleries/{id}.html")),
            None => site.path_of(&cleaned),
        };

        if live != Live::Force {
            if let Some(path) = &path {
                let paths = [path.clone(), sites::toggle_slash(path)];

                if let Some(saved) = self.store.title_at(name, &paths).await.map_err(|e| Some(e.to_string()))? {
                    // Hitomi.La saves `English | 日本語`: the bot reads the Japanese title
                    let title = match hitomi.then(|| crate::hitomi::title_pair(&saved)).flatten() {
                        Some((_, japanese)) => japanese,
                        None => saved,
                    };

                    return Ok((name, title, "database"));
                }
            }
        }

        if live == Live::Off {
            return Err(Some("the work is not saved".to_string()));
        }

        if hitomi {
            use crate::hitomi::Fetch as _;
            let id = gallery_id.ok_or_else(|| Some("no gallery id in the address".to_string()))?;
            let body = HitomiFetch { engine: self, index }.get(&format!("/galleries/{id}.js"), None).await.map_err(Some)?;
            let gallery = crate::hitomi::parse_gallery(id, &String::from_utf8_lossy(&body)).ok_or_else(|| Some("the gallery has no title".to_string()))?;
            let mut title = gallery.japanese_title.clone().unwrap_or_else(|| gallery.title.clone());

            if let Some(artist) = gallery.artists.first() {
                title.push(' ');
                title.push_str(artist);
            }

            return Ok((name, title, "page"));
        }

        let fetch_url = match &path {
            Some(path) => site.address(path),
            None => site.rebase(&cleaned),
        };
        let (_, page) = self.get_page(index, &fetch_url).await.map_err(Some)?;

        crate::titles::title_of_page(name, &page).map(|title| (name, title, "page")).ok_or_else(|| Some("the page has no title".to_string()))
    }

    /// Whether a text is asked of Hitomi.La at all: a query of one word is not. Its titles are made of several words, and a single word
    /// (`男の娘`) is what the site names its tags by (`Femboys`, `Otokonoko (decensored)`), which finds works that have nothing to do with it.
    /// A Japanese text is one word when it has no space and is at most `ONE_WORD_JAPANESE_CHARS` letters long (the name of a work in
    /// Japanese has none: `パエトーン強襲戦` is a title); an English one when it has no space.
    pub(crate) fn is_one_word(text: &str, from: Lang) -> bool {
        let title = crate::query::work_title(text, from == Lang::Japanese);
        let title = title.trim();

        !title.chars().any(char::is_whitespace) && (from == Lang::English || title.chars().count() <= ONE_WORD_JAPANESE_CHARS)
    }

    /// Whether the translation can be asked: Hitomi.La is one of the sites.
    pub fn can_translate(&self) -> bool {
        self.sites.iter().any(|site| site.def.format == Format::Hitomi)
    }

    /// A translation is a title that is the whole text (`exact`), never one that only has the text in it; an English text of less than
    /// `MIN_ENGLISH_KEY_CHARS` letters has none.
    /// The translation of a text, Japanese to English or English to Japanese, from the titles of Hitomi.La (a work has both).
    /// The answer is saved in the tables `translation_lookups` and `translations` (source `hitomi`): `live` is the one of the
    /// search, a saved answer is kept for good and is the one that is given unless it is `on`, and a translation that was
    /// saved for the other direction answers too. A text that Hitomi.La has nothing for is asked again every time (`diff`):
    /// the site may have the work now. `off` never asks the site. Returns the translations (the ones that are the whole
    /// title first) and whether they are the saved ones.
    pub async fn translate_hitomi(self: &Arc<Self>, text: &str, from: Lang, live: Live) -> Result<(Vec<Translation>, bool)> {
        // only the title of the work: the circle, the artist, the event, the series and the tags around it are left out
        let title = crate::query::work_title(text, from == Lang::Japanese);
        let text = title.as_str();
        let key = crate::hitomi::squash(text);

        if key.is_empty() {
            return Ok((Vec::new(), false));
        }

        // a short English word is no title to translate: a gallery whose English side is `wat` (the name of an artist, say) is not its translation
        if from == Lang::English && key.chars().count() < MIN_ENGLISH_KEY_CHARS {
            return Ok((Vec::new(), true));
        }

        // Hitomi.La is used only when its whole list is saved (asked live, a translation takes far too long): nothing is answered
        // before, and `translate_auto` goes on to Google
        if self.hitomi_waits_for_its_list().await? {
            return Ok((Vec::new(), true));
        }

        let mut laps = crate::utils::Laps::new();
        let saved = self.store.translations(&key, "hitomi").await?;
        laps.lap("saved");

        if live != Live::Force && !saved.is_empty() {
            text_log!(info, "timing of the Hitomi.La translation of {text:?}: {laps}"; "timing of a Hitomi.La translation: {laps}");
            // only a title that is the whole text is a translation of it (a title that has the text in it, `Baltimore` for `ore`, is not)
            return Ok((saved.into_iter().map(Translation::from).filter(|translation| translation.exact).collect(), true));
        }

        // the other direction, asked before (a Japanese to English translation answers English to Japanese): `diff` and `off`
        if live != Live::Force {
            // the title has the text in it (`contains`); it is a translation only when it is the whole text, or a quoted part of it
            let mut others = self.store.translations_with("hitomi", from == Lang::English, &key, true, 20).await?;

            if others.is_empty() {
                others = self.store.translations_with("hitomi", from == Lang::English, &key, false, 1000).await?;
            }

            laps.lap("other direction");

            if !others.is_empty() {
                text_log!(info, "timing of the Hitomi.La translation of {text:?}: {laps}"; "timing of a Hitomi.La translation: {laps}");
                let side = |row: &crate::entity::translation::Model| if from == Lang::English { row.english.clone() } else { row.japanese.clone() };
                let found: Vec<Translation> = others
                    .into_iter()
                    .filter(|row| crate::hitomi::is_whole_title(&side(row), &key))
                    .map(|row| Translation { exact: true, ..Translation::from(row) })
                    .take(20)
                    .collect();

                return Ok((found, true));
            }
        }

        // the whole list of Hitomi.La is saved (the check above): what the site would say is in the database already, and asking it takes seconds
        // for every new text. Only `on` (force) asks the site; `diff` and `off` answer from the database and, when it has nothing, `translate_auto` goes on to Google
        if live != Live::Force {
            return Ok((Vec::new(), true));
        }

        let found = self.ask_translations(text, from).await?;
        laps.lap("asked the site");
        let rows: Vec<_> = found.iter().enumerate().map(|(place, found)| found.row(place as i64)).collect();

        self.store.save_translations(&key, "hitomi", text.trim(), from.code(), unix_now(), &rows).await?;
        laps.lap("save");
        text_log!(info, "timing of the Hitomi.La translation of {text:?}: {laps}"; "timing of a Hitomi.La translation: {laps}");

        Ok((found.into_iter().filter(|translation| translation.exact).collect(), false))
    }

    /// The translation of Google Translate (`gtranslate.rs`), saved in the same tables (source `google`, kept for good):
    /// the saved one is the answer unless `live` is `on`, and so is a saved translation of the other direction when its title
    /// is the whole text. Google is always asked when nothing is saved (there is no `off` for it: `off` is `diff`). In
    /// English a translation from Japanese does not start with `The`: it is taken off (Google puts it in front of a title).
    /// A note in parentheses that Google adds to the English of a Japanese text is left out, unless the text has parentheses of its own.
    pub async fn translate_google(self: &Arc<Self>, text: &str, from: Lang, live: Live) -> Result<(Translation, bool)> {
        self.translate_google_as(text, from, live, crate::gtranslate::Priority::Search, true).await
    }

    /// `translate_google` for a request of a person (`/google/translate`, `/auto/translate`): it goes after the translations of a search and before the fill's.
    pub async fn translate_google_request(self: &Arc<Self>, text: &str, from: Lang, live: Live, save: bool) -> Result<(Translation, bool)> {
        self.translate_google_as(text, from, live, crate::gtranslate::Priority::Request, save).await
    }

    /// Any two languages of Google Translate (`from` may be `auto`), for a request of a person to `/google/translate`: nothing is saved or read
    /// (the saved translations are Japanese and English only). Returns the translation and the language of the text (the one that Google found, for `auto`).
    pub async fn translate_google_free(self: &Arc<Self>, text: &str, from: &str, to: &str) -> Result<(String, String)> {
        let answer = crate::gtranslate::translate_as(&self.client, self.bridge(), text.trim(), from, to, crate::gtranslate::Priority::Request).await?;
        let source = if from == "auto" { answer.source.unwrap_or_else(|| "auto".into()) } else { from.to_string() };

        Ok((answer.text, source))
    }

    /// `translate_google` for the fill: nobody waits for it, so a translation that a person waits for is asked before it (`gtranslate::translate_background`).
    pub async fn translate_google_background(self: &Arc<Self>, text: &str, from: Lang, live: Live) -> Result<(Translation, bool)> {
        self.translate_google_as(text, from, live, crate::gtranslate::Priority::Background, true).await
    }

    async fn translate_google_as(self: &Arc<Self>, text: &str, from: Lang, live: Live, priority: crate::gtranslate::Priority, save: bool) -> Result<(Translation, bool)> {
        let (mut translation, saved) = self.google_translation(text, from, live, priority, save).await?;

        if from == Lang::Japanese && !text.contains(['(', '（']) {
            translation.english = without_notes(&translation.english);
        }

        Ok((translation, saved))
    }

    async fn google_translation(self: &Arc<Self>, text: &str, from: Lang, live: Live, priority: crate::gtranslate::Priority, save: bool) -> Result<(Translation, bool)> {
        let key = crate::hitomi::squash(text);

        if key.is_empty() {
            return Err("nothing to translate".into());
        }

        let mut laps = crate::utils::Laps::new();

        if live != Live::Force {
            let row = self.store.translations(&key, "google").await?.into_iter().next();
            laps.lap("saved");
            if let Some(row) = row {
                text_log!(info, "timing of the Google translation of {text:?}: {laps}"; "timing of a Google translation: {laps}");
                return Ok((Translation::from(row), true));
            }

            // the other direction, asked before: its other side is the text
            let row = self.store.translations_with("google", from == Lang::English, &key, true, 1).await?.into_iter().next();
            laps.lap("other direction");
            if let Some(row) = row {
                text_log!(info, "timing of the Google translation of {text:?}: {laps}"; "timing of a Google translation: {laps}");
                return Ok((Translation { exact: true, ..Translation::from(row) }, true));
            }
        }

        let translated = crate::gtranslate::translate_as(&self.client, self.bridge(), text.trim(), from.code(), from.other().code(), priority).await?.text;
        laps.lap("asked Google");
        let translated = if from == Lang::Japanese { without_the(&translated) } else { translated };

        let (english, japanese) = if from == Lang::English { (text.trim().to_string(), translated) } else { (translated, text.trim().to_string()) };
        let translation = Translation { id: 0, url: String::new(), english, japanese, exact: false, source: "google".into() };

        // `save` is false for a request that asked for nothing to be kept (`save=off`)
        if save {
            self.store.save_translations(&key, "google", text.trim(), from.code(), unix_now(), &[translation.row(0)]).await?;
        }
        laps.lap("save");
        text_log!(info, "timing of the Google translation of {text:?}: {laps}"; "timing of a Google translation: {laps}");

        Ok((translation, false))
    }

    /// The translation from Hitomi.La, and from Google Translate when Hitomi.La fails or has nothing (`translator=auto`).
    /// The first translation and whether it is the saved one; an error when neither has one.
    pub async fn translate_auto(self: &Arc<Self>, text: &str, from: Lang, live: Live) -> Result<(Translation, bool)> {
        self.translate_auto_as(text, from, live, crate::gtranslate::Priority::Request).await
    }

    async fn translate_auto_as(self: &Arc<Self>, text: &str, from: Lang, live: Live, priority: crate::gtranslate::Priority) -> Result<(Translation, bool)> {
        match if Self::is_one_word(text, from) { Ok((Vec::new(), true)) } else { self.translate_hitomi(text, from, live).await } {
            Ok((found, saved)) => {
                if let Some(first) = found.into_iter().next() {
                    return Ok((first, saved));
                }
            }
            Err(e) => text_log!(warn, "no translation of {text:?} from Hitomi.La: {e}"; "no translation from Hitomi.La: {e}"),
        }

        self.translate_google_as(text, from, live, priority, true).await
    }

    /// The English title of a Japanese text by the translator of a search (`Translator`): None when the translator has none.
    /// `auto` asks Hitomi.La, and Google Translate when Hitomi.La fails or has nothing; `hitomi` and `google` only that one.
    async fn english_of(self: &Arc<Self>, text: &str, translator: Translator, live: Live) -> Option<Translation> {
        if translator != Translator::Google && !Self::is_one_word(text, Lang::Japanese) {
            match self.translate_hitomi(text, Lang::Japanese, live).await {
                Ok((found, _)) => {
                    if let Some(first) = found.into_iter().next() {
                        return Some(first);
                    }
                }
                Err(e) => text_log!(warn, "no English title of {text:?} from Hitomi.La: {e}"; "no English title from Hitomi.La: {e}"),
            }
        }

        if translator != Translator::Hitomi {
            match self.translate_google(text, Lang::Japanese, live).await {
                Ok((found, _)) => return Some(found),
                Err(e) => text_log!(warn, "no English title of {text:?} from Google Translate: {e}"; "no English title from Google Translate: {e}"),
            }
        }

        None
    }

    /// The Japanese title of an English (or romaji) text by the translator of a search: `english_of` the other way.
    async fn japanese_of(self: &Arc<Self>, text: &str, translator: Translator, live: Live) -> Option<Translation> {
        if translator != Translator::Google && !Self::is_one_word(text, Lang::English) {
            match self.translate_hitomi(text, Lang::English, live).await {
                Ok((found, _)) => {
                    if let Some(first) = found.into_iter().next() {
                        return Some(first);
                    }
                }
                Err(e) => text_log!(warn, "no Japanese title of {text:?} from Hitomi.La: {e}"; "no Japanese title from Hitomi.La: {e}"),
            }
        }

        if translator != Translator::Hitomi {
            match self.translate_google(text, Lang::English, live).await {
                Ok((found, _)) => return Some(found),
                Err(e) => text_log!(warn, "no Japanese title of {text:?} from Google Translate: {e}"; "no Japanese title from Google Translate: {e}"),
            }
        }

        None
    }

    /// The galleries of Hitomi.La for a query.
    async fn hitomi_galleries(self: &Arc<Self>, index: usize, text: &str) -> Result<Vec<crate::hitomi::Gallery>> {
        let words = normalize(text);
        let limit = self.config.max_results_per_site.clamp(1, 20);

        Ok(crate::hitomi::galleries(&mut HitomiFetch { engine: self, index }, &words, limit).await?)
    }

    /// Asks the site. The galleries are the same work in different languages when their artists, groups, parodies and kind are
    /// the same and the pages are about as many (`Gallery::same_work`); the romaji in the titles is not needed. The Japanese
    /// gallery has the Japanese title, and the galleries in English have the English one (the site keeps the Japanese words in
    /// the index of the galleries of the other languages too, so the text in Japanese finds them all):
    /// - Japanese to English: the gallery whose Japanese title has the text, and the English galleries that are the same work;
    /// - English to Japanese: the English galleries whose title has the text, and the Japanese gallery that is the same work (when
    ///   the first search does not have it, the romaji after the bar of the title is looked up).
    /// The ones that are the same title come first, then the newest.
    async fn ask_translations(self: &Arc<Self>, text: &str, from: Lang) -> Result<Vec<Translation>> {
        use crate::hitomi::{squash, Gallery};

        let Some(index) = self.sites.iter().position(|site| site.def.format == Format::Hitomi) else {
            return Err("Hitomi.La is not one of the sites".into());
        };

        let wanted = squash(text);

        if wanted.is_empty() {
            return Ok(Vec::new());
        }

        let english_of = |gallery: &Gallery| gallery.english_title();
        let is_english = |gallery: &Gallery| gallery.language.as_deref() == Some("english");
        let japanese_of = |gallery: &Gallery| gallery.japanese_title.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);

        let mut pool = self.hitomi_galleries(index, text).await?;
        let mut found: Vec<Translation> = Vec::new();

        if from == Lang::English {
            // the Japanese gallery is not always in the answer: the romaji of the English titles finds it
            let anchors: Vec<Gallery> = pool.iter().filter(|g| is_english(g) && squash(&english_of(g)).contains(&wanted)).cloned().collect();
            let mut asked = HashSet::new();

            for anchor in anchors.iter().take(3) {
                let Some((_, tail)) = anchor.title.rsplit_once(" | ") else { continue };

                if Lang::of(tail) == Some(Lang::English)
                    && asked.insert(squash(tail))
                    && !pool.iter().any(|g| japanese_of(g).is_some() && g.same_work(anchor))
                {
                    for gallery in self.hitomi_galleries(index, tail).await? {
                        if !pool.iter().any(|g| g.id == gallery.id) {
                            pool.push(gallery);
                        }
                    }
                }
            }
        }

        for anchor in &pool {
            let Some(japanese) = japanese_of(anchor) else { continue };

            for other in &pool {
                if !is_english(other) || !anchor.same_work(other) {
                    continue;
                }

                let english = english_of(other);
                let side_text = if from == Lang::Japanese { &japanese } else { &english };
                let side = squash(side_text);

                if side.contains(&wanted) {
                    found.push(Translation {
                        id: other.id,
                        url: self.sites[index].address(&other.path()),
                        exact: crate::hitomi::is_whole_title(side_text, &wanted),
                        english,
                        japanese: japanese.clone(),
                        source: "hitomi".into(),
                    });
                }
            }
        }

        // the same answer once; the same title first, the order of the galleries (the newest first) otherwise
        let mut seen = HashSet::new();
        found.retain(|t| seen.insert((squash(&t.english), squash(&t.japanese))));
        found.sort_by_key(|translation| !translation.exact);

        Ok(found)
    }

    /// The time that is kept between two requests to a site: the one `[search] site_delay_ms` names; else the delay of the site
    /// when it has its own (Hitomi.La: a few dozen small files on a static host); else the longer of `min_delay_ms` and the delay
    /// the program knows for the site.
    fn delay_of(site: &Site, config: &SearchConfig) -> Duration {
        let named = config.site_delay_ms.iter().find(|(name, _)| name.eq_ignore_ascii_case(site.def.name));

        Duration::from_millis(match named {
            Some((_, ms)) => *ms,
            None if site.def.format == Format::Hitomi => site.def.delay_ms,
            None => config.min_delay_ms.max(site.def.delay_ms),
        })
    }

    /// The shortest time between two requests to the site (its delay, or `min_delay_ms`).
    pub(crate) fn delay(&self, index: usize) -> Duration {
        self.delays[index]
    }

    /// Keeps `min_delay_ms` (or the longer delay of the site) between two requests to the same site.
    async fn wait_turn(&self, index: usize) {
        let delay = self.delays[index];
        let mut last = self.gates[index].lock().await;

        if let Some(at) = *last {
            if let Some(wait) = delay.checked_sub(at.elapsed()) {
                tokio::time::sleep(wait).await;
            }
        }
        *last = Some(Instant::now());
    }
}

/// Reads the files of the index host of Hitomi.La (the whole answer, or a range of it), each one after the turn of the site.
pub(crate) struct HitomiFetch<'a> {
    engine: &'a Engine,
    index: usize,
}

/// The size of a file in `Content-Range: bytes 0-3/123456`.
pub(crate) fn size_in_content_range(value: &str) -> Option<u64> {
    value.rsplit_once('/')?.1.trim().parse().ok()
}

impl crate::hitomi::Fetch for HitomiFetch<'_> {
    async fn size(&mut self, path: &str) -> std::result::Result<u64, String> {
        self.engine.wait_turn(self.index).await;

        let response = self
            .engine
            .client
            .get(format!("{}{path}", crate::hitomi::ORIGIN))
            .header("Referer", "https://hitomi.la/")
            .header("Range", "bytes=0-3")
            .header("Accept-Encoding", "identity")
            .send()
            .await
            .map_err(|e| format!("{path}: {}", e.without_url()))?;
        let status = response.status().as_u16();

        if status != 206 {
            return Err(format!("{path}: HTTP {status}, no Content-Range"));
        }

        response.headers().get("content-range").and_then(|value| value.to_str().ok()).and_then(size_in_content_range).ok_or_else(|| format!("{path}: no size in Content-Range"))
    }

    async fn get(&mut self, path: &str, range: Option<(u64, u64)>) -> std::result::Result<Vec<u8>, String> {
        self.engine.wait_turn(self.index).await;

        // the version is asked with a changing number, so that no cache answers with an old one
        let url = if path.ends_with("/version") {
            format!("{}{path}?_={}", crate::hitomi::ORIGIN, unix_now() * 1000)
        } else {
            format!("{}{path}", crate::hitomi::ORIGIN)
        };

        let mut request = self.engine.client.get(&url).header("Referer", "https://hitomi.la/");
        if let Some((from, to)) = range {
            // a range of a file is read as it is: the bytes are counted in the file, and a compressed answer would not be them
            request = request.header("Range", format!("bytes={from}-{to}")).header("Accept-Encoding", "identity");
        }

        let response = request.send().await.map_err(|e| format!("{path}: {}", e.without_url()))?;
        let status = response.status().as_u16();

        if status != 200 && status != 206 {
            return Err(format!("{path}: HTTP {status}"));
        }
        if range.is_some() && status == 200 {
            // the whole file of an index is far too big to read
            return Err(format!("{path}: the site does not answer a Range request"));
        }

        response.bytes().await.map(|bytes| bytes.to_vec()).map_err(|e| format!("{path}: {e}"))
    }
}

/// One hit for each address: the same page saved twice (`/g/1/` and `/g/1`, two sites that answer with the same address) is
/// one result. The first one (the order of the answer) stays, and is new when any of them is.
/// The first `window` of `rows` with the best ones first (`tier`, 0 the best; each tier in its order); the rows after the window stay where they are,
/// so the order of a page deep in the answer does not change with the size of the page. `window` 0 leaves the rows as they are.
fn rank_first<T>(mut rows: Vec<T>, window: usize, tier: impl Fn(&T) -> u8) -> Vec<T> {
    let window = window.min(rows.len());

    if window == 0 {
        return rows;
    }

    let tail = rows.split_off(window);

    rows.sort_by_cached_key(|row| tier(row));
    rows.extend(tail);
    rows
}

fn dedupe_items<'a>(candidates: &'a [Candidate], origins: &'a [String], items: Vec<Item>) -> Vec<Item> {
    // the key is the address in two pieces (the origin of the site, and the path without its `#` and its last `/`), folded to lower case:
    // the same as the address as one text, and no copy for a path that is already in lower case
    let key = |item: &Item| -> (&'a str, std::borrow::Cow<'a, str>) {
        let path = candidates[item.index as usize].path.as_str();
        let path = path.split('#').next().unwrap_or(path).trim_end_matches('/');
        let path = if path.is_ascii() && !path.bytes().any(|b| b.is_ascii_uppercase()) { std::borrow::Cow::Borrowed(path) } else { std::borrow::Cow::Owned(path.to_lowercase()) };

        (origins[item.site as usize].as_str(), path)
    };
    let mut places: HashMap<(&str, std::borrow::Cow<str>), usize> = HashMap::with_capacity(items.len());
    let mut kept: Vec<Item> = Vec::with_capacity(items.len());

    for item in items {
        match places.entry(key(&item)) {
            std::collections::hash_map::Entry::Occupied(place) => kept[*place.get()].is_new |= item.is_new,
            std::collections::hash_map::Entry::Vacant(place) => {
                place.insert(kept.len());
                kept.push(item);
            }
        }
    }

    kept
}

/// The same as `dedupe_items` for the hits themselves: what the answer was before it was made of places (for the tests).
#[cfg(test)]
fn dedupe_by_url(hits: Vec<Hit>) -> Vec<Hit> {
    let mut places: HashMap<String, usize> = HashMap::new();
    let mut kept: Vec<Hit> = Vec::new();

    for hit in hits {
        let key = hit.url.split('#').next().unwrap_or(&hit.url).trim_end_matches('/').to_lowercase();

        match places.get(&key) {
            Some(&place) => kept[place].is_new |= hit.is_new,
            None => {
                places.insert(key, kept.len());
                kept.push(hit);
            }
        }
    }

    kept
}

/// How a site tells that the page of a work is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoneRule {
    /// The page answers 404 or 410 (RokuHentai: or the 503 with "temporarily unavailable ... Here are some results that might be useful to you").
    NotFound,
    /// The page redirects to `/404/` (AsmHentai, HentaiEra).
    RedirectsTo404,
    /// The page answers 200 with a sentence that says the work is not there (Wnacg).
    Sentence(&'static str),
}

/// What the look at one page found (`Engine::probe`).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Looked {
    /// `Some(true)` the page is gone, `Some(false)` it is there, `None` the answer says neither (the page is looked at again later).
    pub gone: Option<bool>,
    /// The title read from a page that is there.
    pub title: Option<String>,
    /// The tags the page of the work shows (`sites::detail_tags`).
    pub tags: Vec<sites::Tag>,
    /// Set when the page was not understood: the answer in short, for the log.
    pub odd: Option<String>,
    /// The page answered 200 with no title and is counted as gone for that (the rule may be wrong, not the page).
    pub titleless: bool,
}

/// The visible text at the start of a page, in a line (for the log).
fn snippet(body: &str) -> String {
    static TAGS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tags = TAGS.get_or_init(|| regex::Regex::new(r"(?s)<(script|style)[^>]*>.*?</(script|style)>|<[^>]*>").unwrap());
    let text = tags.replace_all(body, " ");

    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect()
}

/// The sites whose pages tell that a work is gone, and how. (Hitomi.La's page is the same shell for any id: its index file says which
/// galleries there are. E-Hentai answers 200 with a short text, and it bans an address that asks more than a page every few seconds.)
pub fn gone_rule(site: &str) -> Option<GoneRule> {
    match site {
        "RokuHentai" | "HentaiEnvy" | "Nya:Hentai" | "momon:GA" | "Sukebei" | "177Picyy" | "R18Best" | "JComic" | "同人の森" | "IMHentai" | "HentaiOMG" | "NukiBooks" | "HentaiCore" => Some(GoneRule::NotFound),
        "AsmHentai" | "HentaiEra" => Some(GoneRule::RedirectsTo404),
        "Wnacg" => Some(GoneRule::Sentence("您要訪問的漫畫不存在")),
        _ => None,
    }
}

/// What the answer for the page of a work says under `rule`: `Some(true)` it is gone, `Some(false)` it is there (a 200 without the sign), `None`
/// no sign (another 503, 429, a failure of the site, ...).
fn page_status(rule: GoneRule, status: u16, final_path: &str, body: &str) -> Option<bool> {
    match rule {
        GoneRule::NotFound => {
            let lower = body.to_lowercase();

            match status {
                200 => Some(false),
                404 | 410 => Some(true),
                503 if lower.contains("temporarily unavailable") && lower.contains("results that might be useful") => Some(true),
                _ => None,
            }
        }
        GoneRule::RedirectsTo404 if final_path.trim_end_matches('/') == "/404" => Some(true),
        GoneRule::RedirectsTo404 => (status == 200).then_some(false),
        // the page of a work that is not there answers 404 with the sentence (checked 2026-11-29), and 200 with it before
        GoneRule::Sentence(sentence) if status == 200 || status == 404 || status == 410 => Some(body.contains(sentence) || status != 200),
        GoneRule::Sentence(_) => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sites::{Clean, Format, SiteDef};
    use axum::extract::{Query, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    pub(crate) struct Hits {
        pub(crate) ok: AtomicUsize,
        failing: AtomicUsize,
        blocked: AtomicUsize,
        limited: AtomicUsize,
    }

    /// Three "sites" on one local server: one lists works, one answers with an error, one with a challenge.
    async fn server() -> (u16, Arc<Hits>) {
        let hits = Arc::new(Hits::default());
        let router = Router::new()
            .route(
                "/ok",
                get(|State(hits): State<Arc<Hits>>, Query(q): Query<HashMap<String, String>>| async move {
                    hits.ok.fetch_add(1, Ordering::SeqCst);
                    let word = q.get("q").cloned().unwrap_or_default();

                    format!(
                        r#"<a href="/work/1">{word} one</a><a href="/work/2"><img src="https://img.example/a.jpg" alt="{word} two"></a><a href="/about">about</a>"#
                    )
                }),
            )
            .route("/ja", get(|| async { r#"<a href="/work/9">COMIC快楽天 2026年7月号</a>"# }))
            .route(
                "/failing",
                get(|State(hits): State<Arc<Hits>>| async move {
                    hits.failing.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
                }),
            )
            .route(
                "/limited",
                get(|State(hits): State<Arc<Hits>>| async move {
                    // too many requests the first time, then the page
                    if hits.limited.fetch_add(1, Ordering::SeqCst) == 0 {
                        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "0")], "slow down").into_response();
                    }

                    r#"<a href="/work/5">slow work</a>"#.into_response()
                }),
            )
            .route(
                "/blocked",
                get(|State(hits): State<Arc<Hits>>| async move {
                    hits.blocked.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::FORBIDDEN, "<title>Just a moment...</title>").into_response()
                }),
            )
            .with_state(hits.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        (port, hits)
    }

    fn leak_as(name: &'static str, pattern: String, search: String, legal: bool, japanese: bool) -> &'static SiteDef {
        Box::leak(Box::new(def(name, pattern, search, legal, japanese)))
    }

    fn def(name: &'static str, pattern: String, search: String, legal: bool, japanese: bool) -> SiteDef {
        SiteDef {
            name,
            legal,
            origin: "http://127.0.0.1",
            keep_query: &[],
            pattern: Box::leak(pattern.into_boxed_str()),
            filter: None,
            search: Some(Box::leak(search.into_boxed_str())),
            cookie: None,
            clean: Clean::Plain,
            format: Format::Html,
            delay_ms: 0,
            japanese,
            keep_times: false,
            support: Support::Ready,
            note: "",
            plain_agent: false,
            absent_is_gone: false,
        }
    }

    fn leak(name: &'static str, pattern: String, search: String, legal: bool) -> &'static SiteDef {
        leak_as(name, pattern, search, legal, true)
    }

    fn config() -> SearchConfig {
        SearchConfig { min_delay_ms: 0, ..SearchConfig::default() }
    }

    pub(crate) async fn setup(config: &SearchConfig) -> (Arc<Engine>, Arc<Hits>, Arc<SearchStore>) {
        let (port, hits) = server().await;
        let work = format!(r"^http://127\.0\.0\.1:{port}/work/\d+");
        let sites = vec![
            Site::new(leak("Good", work.clone(), format!("http://127.0.0.1:{port}/ok?q={{q}}"), true)),
            Site::new(leak("Failing", work.clone(), format!("http://127.0.0.1:{port}/failing?q={{q}}"), false)),
            Site::new(leak("Blocked", work, format!("http://127.0.0.1:{port}/blocked?q={{q}}"), false)),
        ];
        let store = Arc::new(SearchStore::in_memory().await.unwrap());

        (Engine::with_sites(sites, config, store.clone(), crate::testing::romanizer_arc()), hits, store)
    }

    fn requests(hits: &Hits) -> (usize, usize, usize) {
        (hits.ok.load(Ordering::SeqCst), hits.failing.load(Ordering::SeqCst), hits.blocked.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn an_excluded_site_is_not_asked_and_not_reported_but_its_saved_works_are_in_the_answer() {
        let (engine, hits, _) = setup(&config()).await;
        let leave_out = engine.site_indexes(&["good".to_string()]).unwrap();
        assert_eq!(leave_out.len(), 1, "the names are matched without regard to case");
        assert_eq!(engine.site_indexes(&["Nowhere".to_string()]), Err("Nowhere".to_string()));

        // the other two sites are asked, the good one is not
        let outcome = engine.search(&Request { exclude: &leave_out, ..Request::new("q") }).await.unwrap();
        assert_eq!(requests(&hits), (0, 1, 1));
        assert_eq!(outcome.sites.iter().map(|s| (s.website.as_str(), s.status)).collect::<Vec<_>>(), [("Good", "excluded"), ("Failing", "failed"), ("Blocked", "failed")]);
        assert!(outcome.results.is_empty());

        // asked later without the exclusion, the site is asked (nothing was saved for it), and it answers
        let all = engine.search(&Request::new("q")).await.unwrap();
        assert_eq!(all.results.len(), 2);
        assert_eq!(requests(&hits).0, 1);

        // what is saved of it is in the answer even when it is excluded (it is only not asked)
        let again = engine.search(&Request { live: Live::Off, exclude: &leave_out, ..Request::new("q") }).await.unwrap();
        assert_eq!(again.results.len(), 2);
    }

    #[tokio::test]
    async fn the_multiplication_sign_stays_only_for_the_sites_that_need_it() {
        let (port, _) = server().await;
        let work = format!(r"^http://127\.0\.0\.1:{port}/work/\d+");
        let search = format!("http://127.0.0.1:{port}/ok?q={{q}}");
        let times = SiteDef { keep_times: true, ..def("Times", work.clone(), search.clone(), true, true) };
        let sites = vec![Site::new(leak("Plain", work, search, true)), Site::new(Box::leak(Box::new(times)))];
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let engine = Engine::with_sites(sites, &config(), store.clone(), crate::testing::romanizer_arc());

        let outcome = engine.search(&Request { query: "COMIC  E×E 11", live: Live::Diff, limit: 10, translator: Translator::None, exclude: &[] }).await.unwrap();

        assert_eq!(outcome.query, "COMIC ExE 11", "the answer is written with x");
        assert_eq!(store.states("COMIC ExE 11").await.unwrap().keys().collect::<Vec<_>>(), ["Plain"]);
        assert_eq!(store.states("COMIC E×E 11").await.unwrap().keys().collect::<Vec<_>>(), ["Times"]);
        let asked: Vec<_> = outcome.sites.iter().map(|site| (site.website.as_str(), site.queries.clone())).collect();
        assert_eq!(asked, [("Plain", vec!["COMIC ExE 11".to_string()]), ("Times", vec!["COMIC E×E 11".to_string()])]);
        // both sites answer (the same two addresses: they are 2 results, not 4), and the sign does not matter to the match
        assert_eq!(outcome.results.len(), 2);

        // the bot writes the sign as x already: between capitals it is put back for the site
        let outcome = engine.search(&Request { query: "COMIC ExE 12", live: Live::Diff, limit: 10, translator: Translator::None, exclude: &[] }).await.unwrap();
        let asked: Vec<_> = outcome.sites.iter().map(|site| site.queries.clone()).collect();
        assert_eq!(asked, [vec!["COMIC ExE 12".to_string()], vec!["COMIC E×E 12".to_string()]]);
    }

    #[tokio::test]
    async fn every_site_is_asked_and_a_failing_one_does_not_stop_the_others() {
        let (engine, hits, store) = setup(&config()).await;

        let outcome = engine.search(&Request::new("  COMIC   ExE  ")).await.unwrap();

        assert_eq!(outcome.query, "COMIC ExE", "the query is tidied up");
        assert_eq!(outcome.input, "COMIC ExE", "and it has no Japanese in it, so it is its own romaji");
        assert_eq!(outcome.terms, ["comic", "exe"]);
        assert_eq!(requests(&hits), (1, 1, 1));

        let found: Vec<_> = outcome.results.iter().map(|h| (h.website.as_str(), h.is_legal, h.path.as_str(), h.title.as_str())).collect();
        assert_eq!(found, [("Good", true, "/work/2", "COMIC ExE two"), ("Good", true, "/work/1", "COMIC ExE one")], "the smallest row number first");
        assert_eq!(outcome.results[0].url, "http://127.0.0.1/work/2", "the address is the origin and the path");
        assert_eq!((outcome.results.len(), outcome.has_more), (2, false));

        let report = |name: &str| outcome.sites.iter().find(|s| s.website == name).unwrap().clone();
        assert_eq!((report("Good").status, report("Good").count), ("searched", 2));
        assert_eq!((report("Failing").status, report("Failing").error.as_deref()), ("failed", Some("HTTP 500")));
        assert_eq!(report("Blocked").error.as_deref(), Some("blocked by a Cloudflare challenge"));

        // the works are in the database, with a path and a title and nothing else
        assert_eq!(store.counts().await.unwrap(), (1, 2));
    }

    #[tokio::test]
    async fn live_asks_a_site_once_in_the_validity_of_its_answer_and_reads_the_database_too() {
        let (engine, hits, _) = setup(&config()).await;

        let first = engine.search(&Request::new("q")).await.unwrap();
        let again = engine.search(&Request::new("q")).await.unwrap();

        assert_eq!(requests(&hits), (1, 1, 1), "a month (ttl_hours) has not passed: nobody is asked again, a failure included");
        assert_eq!(again.results.len(), 2);
        assert_eq!(again.sites.iter().find(|s| s.website == "Good").unwrap().status, "cached");
        assert_eq!(first.sites.iter().find(|s| s.website == "Good").unwrap().status, "searched");
        // the works the first request found were not in the database; the second request asked nobody
        assert!(first.results.iter().all(|h| h.is_new));
        assert!(again.results.iter().all(|h| !h.is_new), "and saved nothing");

        // live=force asks the sites whose answer is up to date too
        let all = engine.search(&Request { live: Live::Force, ..Request::new("q") }).await.unwrap();
        assert_eq!(requests(&hits), (2, 2, 2), "every site is asked again, a failure included");
        assert!(all.sites.iter().filter(|s| s.status != "failed").all(|s| s.status == "searched"));
        assert_eq!(all.results.len(), 2);

        // when the answer is older than the validity, the sites are asked again
        let (old, hits_old, _) = setup(&SearchConfig { ttl_hours: 0, retry_failed_minutes: 0, ..config() }).await;
        old.search(&Request::new("q")).await.unwrap();
        old.search(&Request::new("q")).await.unwrap();
        assert_eq!(requests(&hits_old), (2, 2, 2));

        // live=off: nobody is asked, and the database still answers
        let stored = engine.search(&Request { live: Live::Off, ..Request::new("q") }).await.unwrap();
        assert_eq!(requests(&hits), (2, 2, 2));
        assert_eq!(stored.results.len(), 2);
        assert!(stored.sites.iter().all(|s| s.status == "not searched" || s.status == "failed"), "a failure of an earlier try is still told");
        assert!(stored.results.iter().all(|h| !h.is_new));

        // another query is another answer
        engine.search(&Request::new("other")).await.unwrap();
        assert_eq!(requests(&hits), (3, 3, 3));
    }

    #[tokio::test]
    async fn a_work_whose_romaji_changed_is_written_again_and_its_search_is_forgotten() {
        let (engine, _, store) = setup(&config()).await;
        let work = |path: &str, title: &str, romaji: &str| NewWork { path: path.into(), title: title.into(), romaji: romaji.into(), language: None, extra: Default::default() };

        // saved by an older version: the romaji of 彼女を was "kanojo wo"; the second work is the same as now
        store.save("q1", "Good", 7, &Ok(vec![work("/work/1", "彼女を", "kanojo wo")]), false).await.unwrap();
        store.save("q2", "Good", 8, &Ok(vec![work("/work/2", "comic", "comic")]), false).await.unwrap();

        let done = engine.reromanize_works().await.unwrap();

        assert_eq!(done, Reromanized { works: 2, changed: 1, forgotten: 1 });
        let saved = store.candidates_owned(&[]).await.unwrap();
        let one = saved.iter().find(|w| w.path == "/work/1").unwrap();
        assert_eq!((one.title_romaji.as_str(), crate::query::outside_key(&one.title_romaji).as_str(), one.updated_at), ("kanojo o", "kanojoo", 7));
        assert!(store.states("q1").await.unwrap().is_empty(), "the search that listed it is done again");
        assert!(!store.states("q2").await.unwrap().is_empty(), "the other one stays");

        // the second time there is nothing to do
        assert_eq!(engine.reromanize_works().await.unwrap(), Reromanized { works: 2, changed: 0, forgotten: 0 });
    }

    #[tokio::test]
    async fn the_works_that_were_saved_before_are_answered_with_the_new_ones() {
        let (engine, _, store) = setup(&config()).await;

        // an earlier search saved a work of the same words that this request will not find again
        store.save("old", "Good", 1, &Ok(vec![NewWork { path: "/work/77".into(), title: "q earlier".into(), romaji: "q earlier".into(), language: None, extra: Default::default() }]), false).await.unwrap();

        let outcome = engine.search(&Request::new("q")).await.unwrap();
        let by_path = |path: &str| outcome.results.iter().find(|h| h.path == path).map(|h| h.is_new);

        assert_eq!(outcome.results.len(), 3);
        assert_eq!(by_path("/work/1"), Some(true), "found now");
        assert_eq!(by_path("/work/2"), Some(true));
        assert_eq!(by_path("/work/77"), Some(false), "from the database");
    }

    #[tokio::test]
    async fn fetch_skips_a_query_that_is_young_and_asks_again_when_it_is_old() {
        // this is what the prefetch does; a request asks every site
        let (engine, hits, _) = setup(&config()).await;
        engine.fetch("q").await.unwrap();
        engine.fetch("q").await.unwrap();
        assert_eq!(requests(&hits), (1, 1, 1), "a failure is not asked again at once either");
        assert!(engine.is_fresh("q").await.unwrap());
        assert!(!engine.is_fresh("never searched").await.unwrap());

        // everything is old at once with a ttl of 0, and so are the failures with a retry time of 0
        let (engine, hits, _) = setup(&SearchConfig { ttl_hours: 0, retry_failed_minutes: 0, ..config() }).await;
        engine.fetch("q").await.unwrap();
        engine.fetch("q").await.unwrap();
        assert_eq!(requests(&hits), (2, 2, 2));
        assert!(!engine.is_fresh("q").await.unwrap());
    }

    #[tokio::test]
    async fn the_answer_is_every_saved_title_that_has_all_the_words_whatever_query_found_it() {
        let (engine, hits, _) = setup(&config()).await;

        // two earlier queries saved "alpha beta one/two" and "gamma one/two"
        engine.search(&Request::new("alpha beta")).await.unwrap();
        engine.search(&Request::new("gamma")).await.unwrap();

        // the words in the other order, from the database alone
        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("beta alpha") }).await.unwrap();
        let titles: Vec<_> = outcome.results.iter().map(|h| h.title.as_str()).collect();
        assert_eq!(titles.len(), 0, "the paths are the same for every query, so a page keeps the last title the site gave");
        assert_eq!(outcome.sites[0].status, "not searched");
        assert_eq!(requests(&hits), (2, 2, 2));
    }

    #[tokio::test]
    async fn a_page_of_the_answer_is_a_part_of_the_whole_answer() {
        let (engine, _, _) = setup(&config()).await;
        let works: Vec<NewWork> = (1..=7).map(|n| NewWork { path: format!("/work/{n}"), title: format!("Alpha {n}"), romaji: format!("alpha {n}"), language: None, extra: Default::default() }).collect();
        engine.store.save("q", "Good", 1, &Ok(works), false).await.unwrap();

        let whole = engine.search(&Request { live: Live::Off, limit: 100, ..Request::new("alpha") }).await.unwrap();
        assert!(!whole.has_more);
        assert_eq!(whole.results.len(), 7);

        // the first works of a short answer are the first works of the whole one, and it says that there is more
        let few = engine.search(&Request { live: Live::Off, limit: 3, ..Request::new("alpha") }).await.unwrap();
        assert_eq!(few.results, whole.results[..3]);
        assert!(few.has_more);
        // a page that ends exactly at the end of the answer has no next page
        let exact = engine.search(&Request { live: Live::Off, limit: 7, ..Request::new("alpha") }).await.unwrap();
        assert!(!exact.has_more);

        // the page 2 of 3 works (the api asks for offset + limit and drops the offset)
        let upto = engine.search(&Request { live: Live::Off, limit: 6, ..Request::new("alpha") }).await.unwrap();
        assert_eq!(upto.results[3..], whole.results[3..6]);
    }

    #[test]
    fn the_places_of_the_works_are_deduplicated_like_the_works_themselves() {
        let work = |website: &str, path: &str| (website.to_string(), Candidate { site: 0, path: path.into(), title: "t".into(), title_romaji: "t".into(), title_key: "t".into(), language: None });
        let pairs = vec![
            work("A", "/g/1/"),
            work("A", "/g/1"),
            work("A", "/G/1#frag"),
            work("B", "/g/1"),
            work("A", "/g/2"),
            work("B", "/g/2/"),
            work("B", "/"),
            work("B", ""),
            work("A", "/ü/1"),
            work("A", "/Ü/1/"),
        ];
        let candidates: Vec<Candidate> = pairs.iter().map(|(_, work)| work.clone()).collect();
        let origins = vec!["https://a.example".to_string(), "https://a.example".to_string()];
        let new = [false, true, false, false, false, false, false, true, false, false];
        let sites = [0u16, 0, 0, 1, 0, 1, 1, 1, 0, 0];
        let items: Vec<Item> = (0..candidates.len()).map(|n| Item { set: 0, index: n as u32, site: sites[n], is_new: new[n] }).collect();

        let hits: Vec<Hit> = items
            .iter()
            .map(|item| {
                let work = &candidates[item.index as usize];

                Hit {
                    website: pairs[item.index as usize].0.clone(),
                    is_legal: false,
                    url: format!("{}{}", origins[item.site as usize], work.path),
                    path: work.path.clone(),
                    title: work.title.clone(),
                    title_romaji: work.title_romaji.clone(),
                    title_english: None,
                    language: Vec::new(),
                    is_new: item.is_new,
                }
            })
            .collect();

        let by_hits: Vec<(String, bool)> = dedupe_by_url(hits).into_iter().map(|hit| (hit.url, hit.is_new)).collect();
        let by_items: Vec<(String, bool)> = dedupe_items(&candidates, &origins, items).into_iter().map(|item| (format!("{}{}", origins[item.site as usize], candidates[item.index as usize].path), item.is_new)).collect();

        assert_eq!(by_items, by_hits);
        assert!(by_hits.len() < candidates.len());
    }

    #[tokio::test]
    async fn an_address_that_no_site_owns_has_no_title() {
        let (engine, hits, _) = setup(&config()).await;

        assert_eq!(engine.title_of("https://example.com/some/page", Live::Diff).await, Err(None));
        assert_eq!(requests(&hits), (0, 0, 0), "no site is asked");
    }

    #[tokio::test]
    async fn a_saved_work_answers_whatever_the_address_carries_besides_the_page() {
        let (engine, hits, _) = setup(&config()).await;
        engine.store.save("q", "Good", 1, &Ok(vec![NewWork { path: "/work/12".into(), title: "Saved title".into(), romaji: "saved title".into(), language: None, extra: Default::default() }]), false).await.unwrap();
        let origin = engine.sites[0].search_url("q").unwrap().split("/ok").next().unwrap().to_string();
        let page = format!("{origin}/work/12");

        // a fragment, a query string and a slash at the end do not matter
        for url in [page.clone(), format!("{page}/"), format!("{page}?utm_source=x&ref=y#top")] {
            let info = engine.title_of(&url, Live::Diff).await.unwrap();
            assert_eq!((info.website, info.title.as_str(), info.source, info.title_romaji.as_str()), ("Good", "Saved title", "database", "Saved title"), "{url}");
            assert_eq!((info.title_japanese, info.title_english.as_ref().map(|t| t.text.as_str())), (None, Some("Saved title")), "a title in Latin letters is its own English title");
        }
        assert_eq!(requests(&hits), (0, 0, 0), "the database answered, no page was asked");

        // a work that is not saved is not answered by `off`
        assert!(matches!(engine.title_of(&format!("{origin}/work/13"), Live::Off).await, Err(Some(_))));
    }

    /// The whole way of `パエトーン強襲戦`: the Advanced model answers `The Phaethon Assault` (see `gtranslate`), and the engine saves and gives
    /// `Phaethon Assault`, the `The` taken off. A bridge and a "Google" on one local server stand for the real ones.
    #[tokio::test]
    async fn paeton_kyoushuusen_is_phaethon_assault_without_the_the_of_the_model() {
        use axum::http::HeaderMap;
        use axum::routing::{get, post};
        use axum::{Json, Router};

        let answer = ")]}'\n\n100\n[[\"wrb.fr\",\"MkEWBc\",\"[[null,null,null,null,null,null,[\\\"パエトーン強襲戦\\\",\\\"ja\\\",\\\"en\\\",true,null,1]],[[[null,null,null,null,null,[[\\\"The Phaethon Assault\\\",null,null,null,null,null,\\\"パエトーン強襲戦\\\",1]],null,null,null,[]]],\\\"en\\\",1,\\\"ja\\\"],\\\"ja\\\",null,null,null,null,[[[3],[[6,3]]]]]\",null,null,null,\"generic\"]]\n";
        let router = Router::new()
            .route(
                "/token",
                get(|headers: HeaderMap| async move {
                    let host = headers["host"].to_str().unwrap().to_string();
                    Json(serde_json::json!({ "model": 1, "request": { "url": format!("http://{host}/google"), "headers": { "x-goog-batchexecute-bgr": "T" }, "body": "f.req=B&" } }))
                }),
            )
            .route("/google", post(move || async move { answer }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (engine, _, _) = setup(&SearchConfig { google_bridge_url: url, ..config() }).await;

        let (translation, saved) = engine.translate_google("パエトーン強襲戦", Lang::Japanese, Live::Diff).await.unwrap();
        assert_eq!((translation.english.as_str(), translation.japanese.as_str(), saved), ("Phaethon Assault", "パエトーン強襲戦", false));

        let (again, saved) = engine.translate_google("パエトーン強襲戦", Lang::Japanese, Live::Off).await.unwrap();
        assert_eq!((again.english.as_str(), saved), ("Phaethon Assault", true), "the saved one has no `The` either");
    }

    #[test]
    fn the_the_of_a_translated_title_is_taken_off() {
        assert_eq!(without_the("The Phaethon Assault"), "Phaethon Assault");
        assert_eq!(without_the("the sister"), "sister");
        assert_eq!(without_the("Theory of Love"), "Theory of Love");
        assert_eq!(without_the("The"), "The");
        assert_eq!(without_the("  Then and Now "), "Then and Now");
    }

    #[test]
    fn the_language_of_a_text_is_japanese_or_english_only() {
        assert_eq!(Lang::of("姉弟でシたらいけません"), Some(Lang::Japanese));
        assert_eq!(Lang::of("COMIC 快楽天 2026"), Some(Lang::Japanese));
        assert_eq!(Lang::of("Siblings Shouldn't Do It 2"), Some(Lang::English));
        assert_eq!(Lang::of("Café"), Some(Lang::English));
        assert_eq!(Lang::of("형제"), None);
        assert_eq!(Lang::of("Привет"), None);
        assert_eq!(Lang::of("123 !?"), None);
    }

    #[tokio::test]
    async fn the_translations_are_saved_for_good() {
        let (engine, _, store) = setup(&config()).await;
        let row = crate::entity::translation::Model {
            key: String::new(),
            gallery_id: 7,
            position: 0,
            url: "https://hitomi.la/galleries/7.html".into(),
            english: "Seven Days".into(),
            japanese: "七".into(),
            english_key: "sevendays".into(),
            japanese_key: "七".into(),
            exact: true,
            source: "hitomi".into(),
        };

        // never asked, and the site is not to be asked: nothing
        assert_eq!(engine.translate_hitomi("七", Lang::Japanese, Live::Off).await.unwrap(), (vec![], true));
        // punctuation alone is nothing to look for
        assert_eq!(engine.translate_hitomi(" !? ", Lang::Japanese, Live::Force).await.unwrap(), (vec![], false));

        // a saved answer is the one that is given, whatever `live` says unless it is `on`
        store.save_translations("七", "hitomi", "七", "ja", unix_now(), &[row.clone()]).await.unwrap();
        let (found, saved) = engine.translate_hitomi("七", Lang::Japanese, Live::Diff).await.unwrap();
        assert!(saved);
        assert_eq!((found[0].id, found[0].text(Lang::English), found[0].text(Lang::Japanese), found[0].exact), (7, "Seven Days", "七", true));
        assert_eq!(engine.translate_hitomi("七", Lang::Japanese, Live::Off).await.unwrap().0.len(), 1);

        // a saved answer never gets old: only `on` asks the site again (the engine of the tests has no Hitomi.La: that is an error)
        store.save_translations("七", "hitomi", "七", "ja", 1, &[row.clone()]).await.unwrap();
        assert_eq!(engine.translate_hitomi("七", Lang::Japanese, Live::Diff).await.unwrap().0.len(), 1);
        assert!(engine.translate_hitomi("七", Lang::Japanese, Live::Force).await.is_err());
        assert_eq!(engine.translate_hitomi("七", Lang::Japanese, Live::Off).await.unwrap().0.len(), 1);

        // a translation that was asked from the other side answers too: Japanese to English saved, English to Japanese asked
        store.save_translations("九", "hitomi", "九", "ja", unix_now(), &[crate::entity::translation::Model { gallery_id: 9, english: "Nine Lives".into(), japanese: "九つの命".into(), english_key: "ninelives".into(), japanese_key: "九つの命".into(), ..row.clone() }]).await.unwrap();
        // a title that only has the text in it is not its translation
        assert_eq!(engine.translate_hitomi("Nine", Lang::English, Live::Diff).await.unwrap(), (vec![], true));
        let (found, saved) = engine.translate_hitomi("Nine Lives", Lang::English, Live::Diff).await.unwrap();
        assert!(saved);
        assert_eq!((found[0].japanese.as_str(), found[0].exact), ("九つの命", true));

        // a part of the title in quotes is the work (`パエトーン強襲戦` of `ゼンゼロ逆レ合同「パエトーン強襲戦」`); a part that is not quoted is not
        store.save_translations("十", "hitomi", "十", "ja", unix_now(), &[crate::entity::translation::Model { gallery_id: 11, english: "Circle Joint \"Phaethon Assault\"".into(), japanese: "合同「パエトーン強襲戦」".into(), english_key: "circlejointphaethonassault".into(), japanese_key: "合同パエトーン強襲戦".into(), ..row.clone() }]).await.unwrap();
        let (found, _) = engine.translate_hitomi("パエトーン強襲戦", Lang::Japanese, Live::Diff).await.unwrap();
        assert_eq!((found.len(), found[0].english.as_str(), found[0].exact), (1, "Circle Joint \"Phaethon Assault\"", true));
        assert_eq!(engine.translate_hitomi("パエトーン", Lang::Japanese, Live::Diff).await.unwrap().0.len(), 0);
        assert_eq!(engine.translate_hitomi("Phaethon Assault", Lang::English, Live::Diff).await.unwrap().0.len(), 1);

        // a query of one word is not asked of Hitomi.La; a long name of no space is a title
        assert!(Engine::is_one_word("男の娘", Lang::Japanese) && Engine::is_one_word("femboy", Lang::English));
        assert!(!Engine::is_one_word("パエトーン強襲戦", Lang::Japanese) && !Engine::is_one_word("Nine Lives", Lang::English));

        // a short English text has no translation, even when a title is the whole text; a Japanese one is as short as it likes
        store.save_translations("wat", "hitomi", "wat", "en", unix_now(), &[crate::entity::translation::Model { gallery_id: 5, english: "wat".into(), japanese: "都市伝説".into(), english_key: "wat".into(), japanese_key: "都市伝説".into(), ..row.clone() }]).await.unwrap();
        assert_eq!(engine.translate_hitomi("wat", Lang::English, Live::Diff).await.unwrap(), (vec![], true));
        assert_eq!(engine.translate_hitomi("wat", Lang::English, Live::Force).await.unwrap(), (vec![], true), "`on` does not ask the site for it either");
        assert_eq!(engine.translate_hitomi("七", Lang::Japanese, Live::Diff).await.unwrap().0.len(), 1);
        assert_eq!(engine.translate_hitomi("九つの命", Lang::Japanese, Live::Force).await.is_err(), true, "`on` asks the site");
        assert_eq!(engine.translate_hitomi("Nine Lives", Lang::English, Live::Off).await.unwrap().0[0].exact, true);

        // Google Translate is cached the same way: the saved translation is the answer (no request), `off` needs a saved one
        store.save_translations("十", "google", "十", "ja", unix_now(), &[crate::entity::translation::Model { gallery_id: 0, url: String::new(), english: "Ten".into(), japanese: "十".into(), english_key: "ten".into(), japanese_key: "十".into(), source: "google".into(), ..row.clone() }]).await.unwrap();
        let (translation, saved) = engine.translate_google("十", Lang::Japanese, Live::Diff).await.unwrap();
        assert_eq!((translation.english.as_str(), translation.source.as_str(), saved), ("Ten", "google", true));
        assert_eq!(engine.translate_google("十", Lang::Japanese, Live::Off).await.unwrap().0.english, "Ten", "`off` is `diff` for Google");
        // the other direction: Japanese to English was saved, so English to Japanese is the saved one (the whole text only)
        let (back, saved) = engine.translate_google("Ten", Lang::English, Live::Diff).await.unwrap();
        assert_eq!((back.japanese.as_str(), saved), ("十", true));

        // a text that found nothing is not asked of the site (`diff` and `off` answer from the database); only `on` asks
        store.save_translations("八", "hitomi", "八", "ja", unix_now(), &[]).await.unwrap();
        assert_eq!(engine.translate_hitomi("八", Lang::Japanese, Live::Diff).await.unwrap(), (vec![], true));
        assert_eq!(engine.translate_hitomi("八", Lang::Japanese, Live::Off).await.unwrap(), (vec![], true));
        assert!(engine.translate_hitomi("八", Lang::Japanese, Live::Force).await.is_err(), "`on` asks the site");
    }

    #[tokio::test]
    async fn a_query_without_japanese_is_searched_in_japanese_too() {
        let (engine, _, store) = setup(&config()).await;
        let row = crate::entity::translation::Model {
            key: String::new(),
            gallery_id: 9,
            position: 0,
            url: "https://hitomi.la/galleries/9.html".into(),
            english: "Nine Lives".into(),
            japanese: "九つの命".into(),
            english_key: "ninelives".into(),
            japanese_key: "九つの命".into(),
            exact: true,
            source: "hitomi".into(),
        };
        store.save_translations("九つの命", "hitomi", "九つの命", "ja", unix_now(), &[row]).await.unwrap();

        let outcome = engine.search(&Request { live: Live::Off, translator: Translator::Auto, ..Request::new("Nine Lives") }).await.unwrap();
        assert_eq!(outcome.translation_ja.as_ref().map(|t| (t.text.as_str(), t.source.as_str())), Some(("九つの命", "hitomi")));
        assert!(outcome.translation.is_none());

        // a query in Japanese has the English title and no Japanese one; a query with no letter has neither
        let outcome = engine.search(&Request { live: Live::Off, translator: Translator::Auto, ..Request::new("九つの命") }).await.unwrap();
        assert!(outcome.translation_ja.is_none());
        let outcome = engine.search(&Request { live: Live::Off, translator: Translator::Auto, ..Request::new("2026 7") }).await.unwrap();
        assert!(outcome.translation_ja.is_none() && outcome.translation.is_none());
        // no translator: no Japanese title
        let outcome = engine.search(&Request { live: Live::Off, translator: Translator::None, ..Request::new("Nine Lives") }).await.unwrap();
        assert!(outcome.translation_ja.is_none());
    }

    /// The saved works the way the words are defined, row by row: the smallest row number first, whatever the site. A word of 3 characters or more is in
    /// the key of what is outside the parentheses of the title; a shorter one is a word of the whole romaji.
    async fn expected_titles(engine: &Arc<Engine>, query: &str) -> Vec<String> {
        let words: Vec<String> = Terms::new(&engine.plan(query).unwrap().query).keys().into_iter().map(str::to_string).collect();
        // (the candidates are the newest first)
        let works = engine.store.candidates_owned(&[]).await.unwrap();

        works
            .iter()
            .rev()
            .filter(|w| {
                words.iter().all(|word| {
                    if word.chars().count() >= 3 {
                        crate::query::outside_key(&w.title_romaji).contains(word.as_str())
                    } else {
                        w.title_romaji.split(|c: char| !c.is_ascii_alphanumeric()).any(|piece| piece == word)
                    }
                })
            })
            .map(|w| w.title.clone())
            .collect()
    }

    #[tokio::test]
    async fn the_answers_that_start_words_come_before_the_ones_that_have_the_words_in_the_middle() {
        let (engine, _, store) = setup(&config()).await;
        let work = |n: usize, title: &str| NewWork { path: format!("/work/{n}"), title: title.into(), romaji: title.to_lowercase(), language: None, extra: Default::default() };
        // the first one has `rashou` and `mon` in the middle of its words, and is the first row
        let titles = ["Kimera Shoujo ga Hoshii Mono", "Rashoumon", "rashou mon", "Hoge Rashoumon no Hanashi"];
        let works: Vec<NewWork> = titles.iter().enumerate().map(|(n, title)| work(n, title)).collect();
        store.save("q", "Good", 1, &Ok(works), false).await.unwrap();

        let found = |outcome: Outcome| outcome.results.iter().map(|hit| hit.title.clone()).collect::<Vec<_>>();
        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("rashou mon") }).await.unwrap();
        let ranked = found(outcome);
        assert_eq!(ranked.last().map(String::as_str), Some("Kimera Shoujo ga Hoshii Mono"));
        assert_eq!(ranked.len(), 4);
    }

    #[tokio::test]
    async fn the_spellings_that_are_one_word_are_found_and_the_spelling_of_the_query_comes_first() {
        let (engine, _, store) = setup(&config()).await;
        let work = |n: usize, title: &str| NewWork { path: format!("/work/{n}"), title: title.into(), romaji: title.to_lowercase(), language: None, extra: Default::default() };
        let titles = ["Jinsei o Dainashi", "Jinsei wo Dainashi", "Jinsei Oneesan Dainashi", "Shimbun no Hanashi", "Shinbun no Hanashi"];
        let works: Vec<NewWork> = titles.iter().enumerate().map(|(n, title)| work(n, title)).collect();
        store.save("q", "Good", 1, &Ok(works), false).await.unwrap();

        let found = |outcome: Outcome| outcome.results.iter().map(|hit| hit.title.clone()).collect::<Vec<_>>();
        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("jinsei wo dainashi") }).await.unwrap();
        let wo = found(outcome);
        assert_eq!(wo.len(), 2, "o and wo, not the oneesan: {wo:?}");
        assert_eq!(wo[0], "Jinsei wo Dainashi");

        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("jinsei o dainashi") }).await.unwrap();
        let o = found(outcome);
        assert_eq!((o.len(), o[0].as_str()), (2, "Jinsei o Dainashi"));

        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("shinbun") }).await.unwrap();
        let shinbun = found(outcome);
        assert_eq!((shinbun.len(), shinbun[0].as_str()), (2, "Shinbun no Hanashi"));
    }

    #[tokio::test]
    async fn the_indexes_answer_as_the_words_are_defined() {
        let (engine, _, store) = setup(&config()).await;
        let work = |n: usize, title: &str| NewWork { path: format!("/work/{n}"), title: title.into(), romaji: title.to_lowercase(), language: None, extra: Default::default() };
        let titles = ["Maid ai", "work (COMIC kairakuten 2018 8)", "COMIC kairakuten 2026 11", "ai no uta", "main maid", "kairakuten (ai)", "tokyo kairakuten", "Maid kairakuten ai", "ai"];

        // the same titles on two sites
        for (site, shift) in [("Good", 0), ("Failing", 100)] {
            let works: Vec<NewWork> = titles.iter().enumerate().map(|(n, title)| work(shift + n, title)).collect();
            store.save("q", site, 1, &Ok(works), false).await.unwrap();
        }

        for query in ["ai", "maid", "kairakuten", "maid ai", "kairakuten ai", "kairakuten maid ai", "comic kairakuten", "nothing"] {
            assert!(Terms::new(query).matcher().is_some(), "{query}: the indexes can answer it");

            let outcome = engine.search(&Request { live: Live::Off, ..Request::new(query) }).await.unwrap();
            let found: Vec<String> = outcome.results.iter().map(|hit| hit.title.clone()).collect();
            let expected = expected_titles(&engine, query).await;

            // the same works as the rows say, in the order of the scores
            let (mut sorted, mut wanted) = (found.clone(), expected.clone());
            sorted.sort();
            wanted.sort();
            assert_eq!(sorted, wanted, "{query}");
            assert!(!outcome.has_more, "{query}");
            // `count` counts the works, and Good (the legal site) has half of them
            let (total, sites) = engine.count(query).await.unwrap();
            assert_eq!(total, expected.len(), "{query}");
            assert_eq!(sites.iter().filter(|(_, legal, _)| *legal).map(|(_, _, n)| n).sum::<usize>(), expected.len() / 2, "{query}");

            // a site that is excluded is only not asked: it is counted
            let leave_out = engine.site_indexes(&["good".to_string()]).unwrap();
            let without = engine.search(&Request { live: Live::Off, exclude: &leave_out, ..Request::new(query) }).await.unwrap();
            assert_eq!(without.results.len(), expected.len(), "{query}");

            // a page that is cut: it says whether there is a next page, and the page is the head of the answer
            let head = engine.search(&Request { live: Live::Off, limit: 3, ..Request::new(query) }).await.unwrap();
            assert_eq!(head.has_more, expected.len() > 3, "{query}");
            assert_eq!(head.results.iter().map(|hit| hit.title.clone()).collect::<Vec<_>>(), found[..found.len().min(3)], "{query}");
        }

        // the same request has the same order every time
        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("kairakuten") }).await.unwrap();
        let again = engine.search(&Request { live: Live::Off, ..Request::new("kairakuten") }).await.unwrap();
        assert_eq!(outcome.results.iter().map(|hit| hit.path.clone()).collect::<Vec<_>>(), again.results.iter().map(|hit| hit.path.clone()).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn the_works_of_the_other_title_are_counted_once_by_the_indexes() {
        let (engine, _, store) = setup(&config()).await;
        let row = crate::entity::translation::Model {
            key: String::new(),
            gallery_id: 9,
            position: 0,
            url: "https://hitomi.la/galleries/9.html".into(),
            english: "Nine Lives".into(),
            japanese: "九つの命".into(),
            english_key: "ninelives".into(),
            japanese_key: "九つの命".into(),
            exact: true,
            source: "hitomi".into(),
        };
        store.save_translations("九つの命", "hitomi", "九つの命", "ja", unix_now(), &[row]).await.unwrap();

        // the romaji of the Japanese title is what is searched; one work has the English words, one the Japanese ones, one both
        let japanese = engine.plan("九つの命").unwrap().query;
        assert!(Terms::new(&japanese).matcher().is_some() && Terms::new("Nine Lives").matcher().is_some());
        let work = |n: usize, romaji: String| NewWork { path: format!("/work/{n}"), title: romaji.clone(), romaji, language: None, extra: Default::default() };
        let works = vec![work(1, "nine lives one".into()), work(2, format!("{japanese} two")), work(3, format!("nine lives {japanese} three")), work(4, "other".into())];
        store.save("q", "Good", 1, &Ok(works), false).await.unwrap();

        let titles = |outcome: &Outcome| outcome.results.iter().map(|hit| hit.path.clone()).collect::<Vec<_>>();
        let whole = engine.search(&Request { live: Live::Off, translator: Translator::Auto, ..Request::new("Nine Lives") }).await.unwrap();
        // one search of both titles: the work that has both first, then the work that has the query, then the one that has only the other title
        assert_eq!(titles(&whole), ["/work/3", "/work/1", "/work/2"]);
        assert_eq!(whole.results.len(), 3, "the work of both titles is in the answer once");

        // a page that is cut inside the first title, and one that is cut at its end: the page says that the answer goes on
        for (limit, expected) in [(1, vec!["/work/3"]), (2, vec!["/work/3", "/work/1"])] {
            let page = engine.search(&Request { live: Live::Off, translator: Translator::Auto, limit, ..Request::new("Nine Lives") }).await.unwrap();
            assert_eq!((titles(&page), page.has_more), (expected.into_iter().map(String::from).collect::<Vec<_>>(), true), "limit {limit}");
        }
    }

    #[tokio::test]
    async fn the_words_of_a_query_are_the_ones_typed_not_the_ones_of_the_dictionary() {
        let (engine, _, _) = setup(&config()).await;

        // the dictionary cuts `ふぃに` in two words; it is one word of the user, matched as the text `fini`
        let plan = engine.plan("ふぃに").unwrap();
        assert_eq!(Terms::new(&plan.words).keys(), ["fini"], "query {:?}", plan.query);
        // a space the user typed is kept; text in the Latin alphabet is not touched
        let plan = engine.plan("ふぃに COMIC").unwrap();
        assert_eq!(Terms::new(&plan.words).keys(), ["fini", "comic"]);
    }

    #[test]
    fn a_note_in_parentheses_is_taken_off_the_translation() {
        assert_eq!(without_notes("Otokonoko (feminine-looking boy)"), "Otokonoko");
        assert_eq!(without_notes("A (b (c)) d"), "A d");
        assert_eq!(without_notes("(a)"), "(a)");
        assert_eq!(without_notes("Nine Lives"), "Nine Lives");
    }

    #[tokio::test]
    async fn the_same_address_is_one_result() {
        let (engine, _, store) = setup(&config()).await;
        let work = |path: &str, title: &str| NewWork { path: path.into(), title: title.into(), romaji: title.into(), language: None, extra: Default::default() };

        // one page saved with and without the slash at the end, and a different page
        store.save("a", "Good", 1, &Ok(vec![work("/work/10/", "alpha one"), work("/work/11", "alpha two")]), false).await.unwrap();
        store.save("b", "Good", 2, &Ok(vec![work("/work/10", "alpha one")]), false).await.unwrap();

        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("alpha") }).await.unwrap();

        assert!(!outcome.has_more);
        assert_eq!(outcome.results.len(), 2);
        assert_eq!(outcome.results.iter().filter(|hit| hit.title == "alpha one").count(), 1);
    }

    #[tokio::test]
    async fn titles_of_different_pages_are_all_searched() {
        let (engine, _, store) = setup(&config()).await;

        // pages that are not the same page, as different queries find them
        store.save("a", "Good", 1, &Ok(vec![NewWork { path: "/work/10".into(), title: "alpha beta one".into(), romaji: "alpha beta one".into(), language: None, extra: Default::default() }]), false).await.unwrap();
        store.save("b", "Good", 2, &Ok(vec![NewWork { path: "/work/11".into(), title: "gamma one".into(), romaji: "gamma one".into(), language: None, extra: Default::default() }]), false).await.unwrap();

        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("beta alpha") }).await.unwrap();
        assert_eq!(outcome.results.iter().map(|h| h.title.as_str()).collect::<Vec<_>>(), ["alpha beta one"], "any order");

        // AND: a word that is in none of the titles finds nothing
        let none = engine.search(&Request { live: Live::Off, ..Request::new("alpha gamma") }).await.unwrap();
        assert_eq!((none.has_more, none.results.len()), (false, 0));

        // a word alone finds the titles of any query, the best score first
        let one = engine.search(&Request { live: Live::Off, ..Request::new("ONE") }).await.unwrap();
        assert_eq!(one.results.iter().map(|h| h.title.as_str()).collect::<Vec<_>>(), ["gamma one", "alpha beta one"], "the shorter title first");
    }

    #[tokio::test]
    async fn the_query_is_always_turned_into_romaji_before_it_is_asked_and_matched() {
        let (engine, hits, _) = setup(&config()).await;

        let outcome = engine.search(&Request::new(" 快楽天 ")).await.unwrap();

        assert_eq!((outcome.input.as_str(), outcome.query.as_str()), ("快楽天", "kairakuten"));
        assert_eq!(outcome.terms, ["kairakuten"]);
        // the site finds Japanese titles: it was asked what was written, then the romaji (the last answer is kept)
        assert_eq!(outcome.sites[0].queries, ["快楽天", "kairakuten"]);
        assert_eq!(outcome.results[0].title, "kairakuten two");
        assert_eq!(requests(&hits).0, 2);

        // the same query written in romaji is the same search
        let again = engine.search(&Request::new("kairakuten")).await.unwrap();
        assert_eq!(again.query, "kairakuten");
        assert_eq!(again.sites[0].queries, ["kairakuten"], "no Japanese in it: the romaji alone");
        assert_eq!(again.results.len(), outcome.results.len());
        assert!(engine.is_fresh("快楽天").await.unwrap());
        assert_eq!(requests(&hits).0, 2, "the romaji form was asked with the Japanese one: it is not asked again");
    }

    #[tokio::test]
    async fn a_site_that_says_429_is_asked_once_more_after_its_retry_after() {
        let (port, hits) = server().await;
        let site = Site::new(leak("Limited", format!(r"^http://127\.0\.0\.1:{port}/work/\d+"), format!("http://127.0.0.1:{port}/limited?q={{q}}"), false));
        let engine = Engine::with_sites(vec![site], &config(), Arc::new(SearchStore::in_memory().await.unwrap()), crate::testing::romanizer_arc());

        let outcome = engine.search(&Request::new("slow")).await.unwrap();

        assert_eq!(hits.limited.load(Ordering::SeqCst), 2, "asked again once");
        assert_eq!(outcome.sites[0].status, "searched");
        assert_eq!(outcome.results.len(), 1);
    }

    #[tokio::test]
    async fn a_slow_site_is_asked_one_form_by_the_prefetch_too() {
        let (port, hits) = server().await;
        let work = format!(r"^http://127\.0\.0\.1:{port}/work/\d+");
        let slow = Box::leak(Box::new(SiteDef { delay_ms: 20_000, ..*leak("Slow", work.clone(), format!("http://127.0.0.1:{port}/ok?q={{q}}"), false) }));
        let fast = leak("Fast", work, format!("http://127.0.0.1:{port}/failing?q={{q}}"), false);
        let engine = Engine::with_sites(
            vec![Site::new(slow), Site::new(fast)],
            &config(),
            Arc::new(SearchStore::in_memory().await.unwrap()),
            crate::testing::romanizer_arc(),
        );

        // the prefetch asks the slow site too, once, as the query was written, and the fast site in both forms
        let fetched = engine.fetch("快楽天").await.unwrap();
        assert_eq!(fetched.asked.len(), 2);
        assert_eq!((hits.ok.load(Ordering::SeqCst), hits.failing.load(Ordering::SeqCst)), (1, 2));
        assert!(engine.is_fresh("快楽天").await.unwrap());

        // so a request has nothing left to ask
        let outcome = engine.search(&Request::new("快楽天")).await.unwrap();
        let queries = |name: &str| outcome.sites.iter().find(|s| s.website == name).unwrap().queries.clone();
        assert_eq!(queries("Slow"), ["快楽天"]);
        assert_eq!(queries("Fast"), ["快楽天", "kairakuten"]);
        assert_eq!(hits.ok.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn only_a_site_that_finds_japanese_titles_is_asked_in_japanese() {
        let (port, hits) = server().await;
        let work = format!(r"^http://127.0.0.1:{port}/work/d+");
        let sites = vec![
            Site::new(leak_as("Japanese", work.clone(), format!("http://127.0.0.1:{port}/ok?q={{q}}"), false, true)),
            Site::new(leak_as("RomajiOnly", work, format!("http://127.0.0.1:{port}/failing?q={{q}}"), false, false)),
        ];
        let engine = Engine::with_sites(sites, &config(), Arc::new(SearchStore::in_memory().await.unwrap()), crate::testing::romanizer_arc());

        let outcome = engine.search(&Request::new("快楽天 2026")).await.unwrap();
        let queries = |name: &str| outcome.sites.iter().find(|s| s.website == name).unwrap().queries.clone();

        assert_eq!(queries("Japanese"), ["快楽天 2026", "kairakuten 2026"]);
        assert_eq!(queries("RomajiOnly"), ["kairakuten 2026"]);
        assert_eq!((requests(&hits).0, requests(&hits).1), (2, 1));

        // a query without Japanese is the romaji for everybody
        let outcome = engine.search(&Request::new("COMIC ExE")).await.unwrap();
        assert!(outcome.sites.iter().all(|s| s.queries == ["COMIC ExE"]));

        // fresh means every form of the query is fetched: the Japanese form is not
        engine.fetch("kairakuten 2026").await.unwrap();
        assert!(!engine.is_fresh("快楽天 2026 7").await.unwrap());
        engine.fetch("快楽天 2026 7").await.unwrap();
        assert!(engine.is_fresh("快楽天 2026 7").await.unwrap());
    }

    #[tokio::test]
    async fn a_title_is_saved_as_written_and_with_its_romaji_and_found_by_the_romaji() {
        let (port, _) = server().await;
        let site = Site::new(leak(
            "Ja",
            format!(r"^http://127\.0\.0\.1:{port}/work/\d+"),
            format!("http://127.0.0.1:{port}/ja?q={{q}}"),
            false,
        ));
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let engine = Engine::with_sites(vec![site], &config(), store.clone(), crate::testing::romanizer_arc());

        // whatever the query, this site lists the same work
        engine.search(&Request::new("anything")).await.unwrap();

        let saved = store.candidates_owned(&[]).await.unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].title, "COMIC快楽天 2026年7月号", "the title as the site writes it");
        assert!(saved[0].title_romaji.contains("kairakuten"), "{}", saved[0].title_romaji);

        // a query in Japanese and a query in romaji are the same words, and both find the work
        for query in ["快楽天 2026 7", "kairakuten 2026 07", "COMIC 快楽天"] {
            let outcome = engine.search(&Request { live: Live::Off, ..Request::new(query) }).await.unwrap();

            assert_eq!(outcome.results.len(), 1, "{query} -> {:?}", outcome.query);
            assert_eq!(outcome.results[0].title, "COMIC快楽天 2026年7月号");
            assert_eq!(outcome.results[0].title_romaji, saved[0].title_romaji);
        }
    }

    #[tokio::test]
    async fn a_title_that_has_the_query_in_parentheses_is_not_an_answer() {
        let (engine, _, store) = setup(&config()).await;

        let work = |path: &str, title: &str| NewWork { path: path.into(), title: title.into(), romaji: title.to_lowercase(), language: None, extra: Default::default() };
        store
            .save(
                "q",
                "Good",
                1,
                &Ok(vec![
                    work("/work/20", "COMIC kairakuten 2018 8"),
                    work("/work/21", "COMIC kairakuten 2018 8 (digital)"),
                    work("/work/22", "kanojo (COMIC kairakuten 2018 8)"),
                    work("/work/23", "[x] kanojo 8-po (COMIC kairakuten 2018) [Chinese]"),
                    work("/work/24", "COMIC kairakuten (2018 8)"),
                ]),
                false,
            )
            .await
            .unwrap();

        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("comic kairakuten 2018 8") }).await.unwrap();
        let mut paths: Vec<&str> = outcome.results.iter().map(|h| h.path.as_str()).collect();
        paths.sort();

        assert_eq!(paths, ["/work/20", "/work/21", "/work/24"], "the works of the issue are left out, the number in parentheses is not");
        assert_eq!(outcome.results.len(), 3);
    }

    #[tokio::test]
    async fn the_limit_cuts_the_answer_and_it_says_there_is_more() {
        let (engine, _, _) = setup(&config()).await;

        let outcome = engine.search(&Request { limit: 1, ..Request::new("q") }).await.unwrap();

        assert_eq!((outcome.results.len(), outcome.has_more), (1, true));
    }

    #[tokio::test]
    async fn sites_can_be_left_out_and_unsupported_ones_need_asking_for() {
        let (engine, hits, _) = setup(&SearchConfig { disabled_sites: vec!["failing".into(), "BLOCKED".into()], ..config() }).await;

        let outcome = engine.search(&Request::new("q")).await.unwrap();

        assert_eq!(requests(&hits), (1, 0, 0), "the names match whatever the case");
        // the site that is asked, and the two that are off (told apart)
        assert_eq!(outcome.sites.iter().map(|s| (s.website.as_str(), s.status)).collect::<Vec<_>>(), [("Good", "searched"), ("Failing", "disabled"), ("Blocked", "disabled")]);

        // the real list: only the sites that can be searched are active, and a site with no search never is
        let real = Engine::new(&config(), Arc::new(SearchStore::in_memory().await.unwrap()), crate::testing::romanizer_arc());
        let info = real.sites_info(&Default::default(), &Default::default());
        assert_eq!(info.len(), 28);
        assert!(info.iter().filter(|s| s.active).all(|s| s.support == "ready" && s.has_search));
        assert!(info.iter().any(|s| s.name == "Anime-Sharing" && s.support == "account" && s.crawl == "unsupported"));
        assert!(info.iter().any(|s| s.name == "IMHentai" && !s.active && s.support == "cloudflare"));
        assert!(info.iter().find(|s| s.name == "Hitomi.La").unwrap().active, "it is searched through its index files");

        // [cloudflare] is on: the sites behind a challenge are read, so they are "ready" and searched
        let through = Engine::new(
            &SearchConfig { cloudflare: crate::config::CloudflareConfig { enabled: true, api: "http://127.0.0.1:1/".into(), cache_minutes: 30 }, ..config() },
            Arc::new(SearchStore::in_memory().await.unwrap()),
            crate::testing::romanizer_arc(),
        );
        let info = through.sites_info(&Default::default(), &Default::default());
        let imhentai = info.iter().find(|s| s.name == "IMHentai").unwrap();
        assert!(imhentai.active && imhentai.support == "ready");
        assert!(!info.iter().find(|s| s.name == "NijiGazo").unwrap().active, "no search URL");
        assert!(info.iter().find(|s| s.name == "Anime-Sharing").is_some_and(|s| !s.active && s.support == "account"), "an account is not a cookie");
    }

    #[test]
    fn a_page_that_is_gone_is_told_by_the_rule_of_its_site_and_a_site_that_is_down_is_no_sign() {
        let notice = "Roku Hentai is temporarily unavailable. Please try again shortly. Here are some results that might be useful to you.";

        assert_eq!(page_status(GoneRule::NotFound, 503, "/x", notice), Some(true));
        assert_eq!(page_status(GoneRule::NotFound, 404, "/x", ""), Some(true));
        assert_eq!(page_status(GoneRule::Sentence("gone"), 404, "/x", "gone"), Some(true));
        assert_eq!(page_status(GoneRule::Sentence("gone"), 200, "/x", "here"), Some(false));
        assert_eq!(page_status(GoneRule::NotFound, 410, "/x", ""), Some(true));
        assert_eq!(page_status(GoneRule::NotFound, 200, "/x", ""), Some(false));
        assert_eq!(page_status(GoneRule::NotFound, 503, "/x", "Service Unavailable"), None, "a 503 without the notice is a site that is down");
        assert_eq!(page_status(GoneRule::NotFound, 429, "/x", ""), None);

        assert_eq!(page_status(GoneRule::RedirectsTo404, 200, "/404/", ""), Some(true));
        assert_eq!(page_status(GoneRule::RedirectsTo404, 404, "/404", ""), Some(true));
        assert_eq!(page_status(GoneRule::RedirectsTo404, 200, "/g/1/", ""), Some(false));
        assert_eq!(page_status(GoneRule::RedirectsTo404, 503, "/g/1/", ""), None);

        let rule = GoneRule::Sentence("not here");
        assert_eq!(page_status(rule, 200, "/p", "<p>the work is not here!</p>"), Some(true));
        assert_eq!(page_status(rule, 200, "/p", "<p>a work</p>"), Some(false));
        assert_eq!(page_status(rule, 500, "/p", "not here"), None);
    }

    #[tokio::test]
    async fn a_crawled_site_is_not_asked_live_when_the_setting_is_on_unless_live_is_force() {
        let (engine, hits, _) = setup(&SearchConfig { skip_crawled: true, ..config() }).await;
        engine.store().mark_crawled("Good", unix_now()).await.unwrap();

        engine.search(&Request::new("q")).await.unwrap();
        assert_eq!(requests(&hits).0, 0, "the list of the site is in the database: it is not asked");
        assert_eq!(requests(&hits).1, 1, "a site whose list is not read is asked as before");

        engine.search(&Request { live: Live::Force, ..Request::new("q") }).await.unwrap();
        assert_eq!(requests(&hits).0, 1, "live=force asks it");

        // the setting is off: the crawled site is asked like any other
        let (plain, hits_plain, _) = setup(&config()).await;
        plain.store().mark_crawled("Good", unix_now()).await.unwrap();
        plain.search(&Request::new("q")).await.unwrap();
        assert_eq!(requests(&hits_plain).0, 1);
    }

    #[tokio::test]
    async fn the_prefetch_leaves_out_the_disabled_sites_too() {
        // the prefetch is fetch and is_fresh: they work on the sites that are active, like a request
        let (engine, hits, _) = setup(&SearchConfig { disabled_sites: vec!["failing".into(), "BLOCKED".into()], ..config() }).await;

        let fetched = engine.fetch("q").await.unwrap();

        assert_eq!(fetched.asked.len(), 1);
        assert_eq!(requests(&hits), (1, 0, 0));
        assert!(engine.is_fresh("q").await.unwrap(), "a site that is left out is not waited for");
    }

    #[tokio::test]
    async fn the_saved_works_of_a_site_that_is_off_or_excluded_are_in_the_answer() {
        let (engine, _, store) = setup(&SearchConfig { disabled_sites: vec!["good".into()], ..config() }).await;
        let work = |n: usize| NewWork { path: format!("/work/{n}"), title: format!("saved title {n}"), romaji: format!("saved title {n}"), language: None, extra: Default::default() };
        store.save("q", "Good", 1, &Ok(vec![work(1)]), false).await.unwrap();
        store.save("q", "Failing", 1, &Ok(vec![work(2)]), false).await.unwrap();

        // the site is off in the config (it is not asked), and what is saved of it is in the answer (the smallest row number first, whatever the site)
        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("saved") }).await.unwrap();
        assert_eq!(outcome.results.len(), 2);
        assert_eq!(outcome.results.iter().map(|hit| hit.website.as_str()).collect::<Vec<_>>(), ["Good", "Failing"]);
        assert!(outcome.sites.iter().any(|site| (site.website.as_str(), site.status) == ("Good", "disabled")), "{:?}", outcome.sites);

        // the request excludes it: it is not asked, and what is saved of it is still in the answer
        let leave_out = engine.site_indexes(&["good".to_string()]).unwrap();
        let outcome = engine.search(&Request { live: Live::Off, exclude: &leave_out, ..Request::new("saved") }).await.unwrap();
        assert_eq!(outcome.results.len(), 2);
    }

    #[tokio::test]
    async fn an_empty_query_is_an_error() {
        let (engine, hits, _) = setup(&config()).await;

        assert!(engine.search(&Request::new("   ")).await.is_err());
        assert!(engine.fetch("   ").await.is_err());
        assert_eq!(requests(&hits), (0, 0, 0));
    }

    #[tokio::test]
    async fn sites_are_not_asked_closer_than_the_minimum_delay() {
        let (engine, _, _) = setup(&SearchConfig { min_delay_ms: 300, ..config() }).await;
        let started = Instant::now();

        engine.search(&Request::new("one")).await.unwrap();
        engine.search(&Request::new("two")).await.unwrap();

        assert!(started.elapsed() >= Duration::from_millis(300), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn the_delay_of_a_site_in_the_settings_replaces_the_minimum_and_is_kept_by_every_kind_of_request() {
        // 'good' (case does not matter) waits 400 ms, the others the 0 of min_delay_ms
        let config = SearchConfig { site_delay_ms: [("good".to_string(), 400)].into(), ..config() };
        let (engine, _, _) = setup(&config).await;
        let good = engine.site_named("Good").unwrap();
        let failing = engine.site_named("Failing").unwrap();
        let (_, url) = {
            let site = engine.site(good);
            (site.def.name, site.search_url("x").unwrap())
        };
        let started = Instant::now();

        // a search and a page of the crawl are two kinds of request to one site: they share its turn
        engine.search(&Request::new("one")).await.unwrap();
        engine.get_page(good, &url).await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(400), "the second request waited for the first: {:?}", started.elapsed());

        let started = Instant::now();
        let _ = engine.get_page(failing, &engine.site(failing).search_url("x").unwrap()).await;
        let _ = engine.get_page(failing, &engine.site(failing).search_url("y").unwrap()).await;
        assert!(started.elapsed() < Duration::from_millis(400), "another site is not slowed: {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn the_language_of_a_result_is_a_list_and_empty_when_the_title_names_none() {
        let (engine, _, store) = setup(&config()).await;
        let work = |path: &str, title: &str| NewWork { path: path.into(), title: title.into(), romaji: title.into(), language: crate::language::detect(title), extra: Default::default() };

        store.save_crawled("Good", 1, &[work("/work/1", "kanojo [CN,EN,JP,KR]"), work("/work/2", "kanojo plain")], None).await.unwrap();
        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("kanojo") }).await.unwrap();
        let languages: Vec<_> = outcome.results.iter().map(|hit| (hit.path.as_str(), hit.language.clone())).collect();

        assert!(languages.contains(&("/work/1", vec!["zh".to_string(), "en".to_string(), "ja".to_string(), "ko".to_string()])), "{languages:?}");
        assert!(languages.contains(&("/work/2", Vec::new())), "{languages:?}");
        assert_eq!(serde_json::to_value(&outcome.results[0]).unwrap()["language"].is_array(), true);
    }

    #[tokio::test]
    async fn the_english_title_of_a_result_is_the_title_a_pair_or_a_saved_translation_and_says_where_it_is_from() {
        let (engine, _, store) = setup(&config()).await;
        let work = |path: &str, title: &str| NewWork { path: path.into(), title: title.into(), romaji: title.into(), language: crate::language::detect(title), extra: Default::default() };
        let row = |english: &str, japanese: &str, source: &str| crate::entity::translation::Model {
            key: crate::hitomi::squash(japanese),
            gallery_id: 0,
            position: 0,
            url: String::new(),
            english: english.into(),
            japanese: japanese.into(),
            english_key: crate::hitomi::squash(english),
            japanese_key: crate::hitomi::squash(japanese),
            exact: true,
            source: source.into(),
        };

        store
            .save_crawled("Good", 1, &[work("/1", "kanojo plain"), work("/2", "kanojo | 彼女です"), work("/3", "彼女A kanojo"), work("/4", "彼女B kanojo"), work("/5", "彼女C kanojo")], None)
            .await
            .unwrap();
        store.save_translations("k3", "hitomi", "彼女A kanojo", "ja", 1, &[row("Her A", "彼女A kanojo", "hitomi")]).await.unwrap();
        store.save_translations("k4", "google", "彼女B kanojo", "ja", 1, &[row("Her B", "彼女B kanojo", "google")]).await.unwrap();

        let outcome = engine.search(&Request { live: Live::Off, ..Request::new("kanojo") }).await.unwrap();
        let english: Vec<_> = outcome.results.iter().map(|hit| (hit.path.as_str(), hit.title_english.as_ref().map(|t| t.text.as_str()), hit.title_english.as_ref().map(|t| t.source.as_str()))).collect();

        assert!(english.contains(&("/1", Some("kanojo plain"), Some("official"))), "{english:?}");
        assert!(english.contains(&("/2", Some("kanojo"), Some("official"))), "{english:?}");
        assert!(english.contains(&("/3", Some("Her A"), Some("official"))), "Hitomi.La's is the work's own title: {english:?}");
        assert!(english.contains(&("/4", Some("Her B"), Some("google"))), "{english:?}");
        assert!(english.contains(&("/5", None, None)), "nothing saved, nothing asked: {english:?}");
        // an object with the text and where it is from, `null` when there is none
        let of = |path: &str| serde_json::to_value(outcome.results.iter().find(|hit| hit.path == path).unwrap()).unwrap();
        assert_eq!(of("/4")["title_english"], serde_json::json!({ "text": "Her B", "source": "google" }));
        assert!(of("/5")["title_english"].is_null());
        assert!(of("/5").get("title_english_source").is_none());
    }

    /// Asks the real sites of Support::Cloudflare (by hand: `cargo test --release live_cloudflare -- --ignored --nocapture`).
    #[tokio::test]
    #[ignore = "asks the real sites"]
    async fn live_cloudflare() {
        let engine = Engine::new(&config(), Arc::new(SearchStore::in_memory().await.unwrap()), crate::testing::romanizer_arc());
        for (name, result) in engine.check_cloudflare_sites().await {
            println!("LIVE {name} {result:?}");
        }
    }
}
