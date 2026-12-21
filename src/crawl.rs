//! Reading every work of the sites that list them all, in the background of the server (`[crawl]`).
//!
//! A search only knows the works that a query listed. This walks the lists the sites have for their newest works (a
//! page after a page, or an index file) and saves the title of every work, so that a query finds a work before anyone asked
//! for it. The search of every site stays: a work that is newer than the last walk, and a site that has no list, are found
//! by it.
//!
//! The walk of a site has two parts, and its state is saved (`crawls`), so a restart goes on where it stopped:
//! - **the first walk** goes from the newest work to the oldest, a page after a page, and is done when the list ends;
//! - **the next walks** (at the `schedule` of `[crawl]`) start from the newest page again, and stop at the first page that has
//!   nothing new in it, so they are a few requests.
//!
//! Every request waits for the turn of its site (`min_delay_ms`, the delay of the site), the same turn the searches wait for, so
//! the crawl and the searches together never ask a site more often than that. The sites are walked at the same time.
//! `shard = "k/N"` splits the first walk between N machines (page n is read by the machine whose k is the rest of n / N).

use crate::config::CrawlConfig;
use crate::schedule::{parse_utc_offset, Minute, Schedule};
use crate::engine::Engine;
use crate::sites::{decode, Link, Site};
use crate::utils::Result;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;

mod gap;
use gap::{gap_checked, next_ms, page_reads};
#[cfg(test)]
mod gap_tests;

/// How a site lists all of its works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The index file `index-all.nozomi` of Hitomi.La (the ids, the newest first), and the file of each gallery for its title.
    Hitomi,
    /// WordPress: `{api}`, 100 posts a page, the newest first. `{n}` is the number of the page.
    WordPress(String),
    /// A page of a list: the address with `{n}` for the number of the page (from 1), read the way a page of search results is.
    Pages(String),
    /// A JSON answer with the cards of the works and the address of the next page in `next` (RokuHentai).
    Cards(String),
    /// E-Hentai: the list page, and `?next=` the id of the last gallery of the page before.
    GalleryIds(String),
    /// Several lists of pages, one after the other (a site whose list stops after some pages is cut in parts: a price range, a category). Each is an
    /// address with `{n}` for the number of the page (from 1; the first page is asked without `&page={n}`, which some sites answer with a redirect).
    /// A list ends at an empty page, at a page after the last one that its links name, or at an error 403, 404 or 302 of a page after the first.
    Lists(Vec<String>),
}

/// The lists of the sites (checked in 2026-11). A site that is not here has no list that can be read: it is only searched.
/// Does `[crawl] sites` (empty: every site) name the site?
fn is_wanted(config: &CrawlConfig, name: &str) -> bool {
    config.sites.is_empty() || config.sites.iter().any(|wanted| wanted.eq_ignore_ascii_case(name))
}

/// The names (lower case) of the sites that a crawl with this `[crawl]` reads.
pub fn crawled_sites(config: &CrawlConfig) -> HashSet<String> {
    sources()
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| is_wanted(config, name) && !config.disabled_sites.iter().any(|off| off.eq_ignore_ascii_case(name)))
        .map(str::to_lowercase)
        .collect()
}

pub fn sources() -> Vec<(&'static str, Source)> {
    let pages = |template: &str| Source::Pages(template.to_string());

    vec![
        ("Hitomi.La", Source::Hitomi),
        ("momon:GA", Source::WordPress("https://momon-ga.la/wp-json/wp/v2/posts?per_page=100&page={n}&orderby=date&order=desc&_fields=id,link,title,date,tags,class_list".to_string())),
        ("Nya:Hentai", Source::WordPress("https://nyahentai.one/wp-json/wp/v2/posts?per_page=100&page={n}&orderby=date&order=desc&_fields=id,link,title,date,tags,class_list".to_string())),
        ("DLsite", pages("https://www.dlsite.com/books/fsr/=/language/jp/sex_category[0]/male/ana_flg/all/order/release_d/per_page/100/page/{n}/")),
        ("Wnacg", pages("https://www.wnacg.com/albums-index-page-{n}.html")),
        ("AsmHentai", pages("https://asmhentai.com/?page={n}")),
        ("HentaiEra", pages("https://hentaiera.com/?page={n}")),
        ("HentaiEnvy", pages("https://hentaienvy.com/?page={n}")),
        ("RokuHentai", Source::Cards("https://rokuhentai.com/_search?sort=recent".to_string())),
        ("EHentai", Source::GalleryIds("https://e-hentai.org/".to_string())),
        ("R18Best", Source::WordPress("https://r18.best/wp-json/wp/v2/posts?per_page=100&page={n}&orderby=date&order=desc&_fields=id,link,title,date,tags,categories,class_list".to_string())),
        ("177Picyy", Source::WordPress("https://www.177picyy.com/wp-json/wp/v2/posts?per_page=100&page={n}&orderby=date&order=desc&_fields=id,link,title,date,tags,categories,class_list".to_string())),
        // the site lists only what a search finds: every hiragana is searched, and a work has some of them in its title
        ("同人の森", Source::Lists("あいうえおかきくけこさしすせそたちつてとなにぬねのはひふへほまみむめもやゆよらりるれろわをん".chars().map(|kana| format!("https://doujinnomori.com/comics/free-search?keyword={kana}&page={{n}}")).collect())),
        // the list stops after 417 pages of 120, so it is cut by price (the newest first in each part)
        ("FANZA", Source::Lists(fanza_lists())),
        ("JComic", Source::Lists(JCOMIC_CATEGORIES.iter().map(|category| format!("https://jcomic.net/cat/{category}/{{n}}")).collect())),
        // the list stops after some 100 pages of 75, so it is cut by category, and read from both ends
        ("Sukebei", Source::Lists(sukebei_lists())),
        // Cloudflare sites: the WordPress REST API where it answers; IMHentai has none and NukiBooks is not
        // WordPress (its works are /articles/{id}, listed 28 per page under /categories/{c}?page={n})
        ("IMHentai", pages("https://imhentai.xxx/?page={n}")),
        ("HentaiOMG", Source::WordPress("https://hentaiomg.com/wp-json/wp/v2/posts?per_page=100&page={n}&orderby=date&order=desc&_fields=id,link,title,date,tags,class_list".to_string())),
        ("NukiBooks", Source::Lists((1..=6).map(|c| format!("https://nukibooks.com/categories/{c}?page={{n}}")).collect())),
        ("HentaiCore", Source::WordPress("https://www.hentaicore.net/wp-json/wp/v2/posts?per_page=100&page={n}&orderby=date&order=desc&_fields=id,link,title,date,tags,class_list".to_string())),
    ]
}

/// The price ranges (in yen, `price_min` and `price_max`) that FANZA's book list is cut in; none holds more than 417 pages of 120.
const FANZA_PRICES: &[(Option<u32>, Option<u32>)] = &[
    (None, Some(0)),
    (Some(1), Some(99)),
    (Some(100), Some(299)),
    (Some(300), Some(399)),
    (Some(400), Some(499)),
    (Some(500), Some(699)),
    (Some(700), Some(999)),
    (Some(1000), Some(1099)),
    (Some(1100), Some(1299)),
    (Some(1300), Some(1599)),
    (Some(1600), Some(1999)),
    (Some(2000), None),
];

/// The floors (`floor=`) that the price of 330 yen, the one that holds most of the books (381 pages, near the 417 that can be read), is cut by.
const FANZA_FLOORS: &[&str] = &["Abook", "Atl", "Abl", "Anovel", "Aphoto"];

fn fanza_lists() -> Vec<String> {
    let mut lists: Vec<String> = FANZA_PRICES
        .iter()
        .map(|(min, max)| {
            let mut address = "https://book.dmm.co.jp/list/?sort=date".to_string();
            if let Some(min) = min {
                address.push_str(&format!("&price_min={min}"));
            }
            if let Some(max) = max {
                address.push_str(&format!("&price_max={max}"));
            }
            address.push_str("&page={n}");
            address
        })
        .collect();

    // after the ones above, whose places in the walk stay: the band of 300-399 holds 417 pages or more (it was cut at 417), so its parts are read too
    // (the price of 330 alone is 381 pages; by floor each is far under the limit)
    for (min, max) in [(300, 329), (331, 399)] {
        lists.push(format!("https://book.dmm.co.jp/list/?sort=date&price_min={min}&price_max={max}&page={{n}}"));
    }
    for floor in FANZA_FLOORS {
        lists.push(format!("https://book.dmm.co.jp/list/?sort=date&price_min=330&price_max=330&floor={floor}&page={{n}}"));
    }
    lists
}

/// The categories of JComic (`/cat/<name>/<page>`); "最近更新" (the newest) comes first so that the walks that look for new works read it.
const JCOMIC_CATEGORIES: &[&str] = &[
    "最近更新", "同人", "單行本", "短篇", "長篇", "全彩", "CG雜圖", "Cosplay", "Fate", "Love Live", "NTR", "SAO 刀劍神域", "SM", "WEBTOON", "人妻", "偽娘哲學", "圓神領域", "妹妹系",
    "姐姐系", "強暴", "後宮閃光", "性轉換", "扶他樂園", "東方", "歐美", "生肉", "百合花園", "碧藍幻想", "禁書目錄", "純愛", "耽美花園", "艦隊收藏", "英語 ENG", "足の恋", "重口地帶", "非人類",
];

/// Sukebei: the categories doujinshi, games, manga and pictures, the newest first and the oldest first (a list stops after some 100 pages).
fn sukebei_lists() -> Vec<String> {
    let mut lists = Vec::new();
    for order in ["", "&o=asc"] {
        for category in ["1_2", "1_4", "1_3", "1_5"] {
            lists.push(format!("https://sukebei.nyaa.si/?f=0&c={category}{order}&p={{n}}"));
        }
    }
    lists
}

/// A list of pages goes on past empty pages at its very start, up to this many of them (the first pages of DLsite have no work that is out yet).
const EMPTY_PAGES_AT_START: usize = 20;

/// The most pages of a list of pages in a row that may have no new work before a first walk takes the list for read to its end.
const IDLE_PAGES_AT_END: usize = 100;

/// The time a ban of the address lasts, from the page of the site ("The ban expires in 5 minutes and 0 seconds",
/// "... in 1 hours"). `None` when the error is not a ban or names no time.
fn ban_wait(error: &str) -> Option<Duration> {
    if !error.contains("banned") {
        return None;
    }

    let rest = error.split("expires in").nth(1)?;
    let words: Vec<&str> = rest.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).collect();
    let mut seconds = 0u64;

    for pair in words.windows(2) {
        let Ok(number) = pair[0].parse::<u64>() else { continue };
        let unit = match pair[1] {
            word if word.starts_with("day") => 86_400,
            word if word.starts_with("hour") => 3_600,
            word if word.starts_with("minute") => 60,
            word if word.starts_with("second") => 1,
            _ => continue,
        };
        seconds = seconds.saturating_add(number.saturating_mul(unit));
    }

    // a page of a site must not park the walk for good: at most a week
    (seconds > 0).then(|| Duration::from_secs(seconds.min(7 * 86_400)))
}

/// The waits, in seconds, before a page that failed is asked again (then the walk gives up until `retry_minutes` have passed).
const STEP_RETRY_SECS: [u64; 4] = [5, 20, 60, 120];

/// The most links one page of a list is read for.
const MOST_LINKS: usize = 1000;

/// One page of a list: its works, and where the next page is (None: the list ended).
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Step {
    pub links: Vec<Link>,
    pub next: Option<String>,
    /// For each page of the job, the milliseconds from the start of the job to the end of that page's read (the host adds them to the time it handed the job
    /// out; the clocks of the machines are never compared). Empty for a job of one page that is not timed.
    pub at: Vec<u32>,
}

/// One part of the walk of a site: the pages of this shard, the ids of E-Hentai of this part, and the name its state is saved under (`crawls`).
#[derive(Debug, Clone)]
struct Lane {
    shard: (u64, u64),
    ids: (Option<u64>, Option<u64>),
    key: String,
    /// The part that reads the newest pages again once the list was read (the others stop when their part is read).
    refresher: bool,
}

/// `lo-hi` of `[crawl] gallery_ids`: (`lo`, `hi`), each one empty or an id.
pub fn parse_gallery_ids(text: &str) -> Result<(Option<u64>, Option<u64>)> {
    let error = || format!("[crawl] gallery_ids must look like 100000-2000000, -2000000 or 100000- (lo-hi), got {text:?}");
    let text = text.trim();

    if text.is_empty() {
        return Ok((None, None));
    }

    let (lo, hi) = text.split_once('-').ok_or_else(error)?;
    let number = |part: &str| -> Result<Option<u64>> {
        let part = part.trim();
        if part.is_empty() { Ok(None) } else { Ok(Some(part.parse().map_err(|_| error())?)) }
    };
    let (lo, hi) = (number(lo)?, number(hi)?);

    if lo.is_some() && hi.is_some() && lo > hi {
        return Err(error().into());
    }

    Ok((lo, hi))
}

/// `k/N` of `[crawl] shard`.
pub fn parse_shard(text: &str) -> Result<(u64, u64)> {
    let error = || format!("[crawl] shard must look like 0/1 or 2/4 (k/N with k < N), got {text:?}");
    let (k, n) = text.trim().split_once('/').ok_or_else(error)?;
    let (k, n): (u64, u64) = (k.trim().parse().map_err(|_| error())?, n.trim().parse().map_err(|_| error())?);

    if n == 0 || k >= n {
        return Err(error().into());
    }

    Ok((k, n))
}

/// What one walk of a site did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Walk {
    pub pages: usize,
    pub new: usize,
    /// The first walk reached the end of the list.
    pub finished: bool,
}

pub struct Crawler {
    engine: Arc<Engine>,
    config: CrawlConfig,
    sources: Vec<(usize, Source)>,
    shard: (u64, u64),
    /// The ids of E-Hentai that this machine reads (`lo`, `hi`).
    ids: (Option<u64>, Option<u64>),
    schedule: Schedule,
    offset_seconds: i64,
    /// The names of the tags of the WordPress sites, by the index of the site and the id of the tag: asked of the site once, kept in memory.
    tag_names: std::sync::Mutex<HashMap<(usize, u64), String>>,
    /// The sites whose names in `tag_names` are read from the database already.
    names_loaded: std::sync::Mutex<HashSet<usize>>,
    /// What is learned of the numbers of the tags of AsmHentai and HentaiEra, by the index of the site.
    learners: std::sync::Mutex<HashMap<usize, Arc<tokio::sync::Mutex<Learner>>>>,
    /// The host of workers (`[distribute]`): the pages are read by the workers.
    hub: Option<Arc<crate::dist::Hub>>,
    /// With workers: how many pages a job of the first walk reads (`[distribute] job_pages`).
    job_pages: usize,
    /// With workers: the longest a job of the first walk reads, in seconds (`[distribute] job_seconds`).
    job_seconds: u64,
    /// The sites (by index) that banned the address, and until when (the gap check leaves them alone).
    bans: std::sync::Mutex<HashMap<usize, std::time::Instant>>,
    /// The sites whose pages the workers look at (the verified ones): the id check sends its probes only to them.
    probe_sites: Vec<String>,
    /// Of a worker: the host, which keeps the names of the tags of the sites (`site_tag_names`) for all the workers.
    remote: Option<crate::dist::Remote>,
}

/// How many pages of tags (`/tag/big-breasts/`) are read for each page of the list while a number that works carry has no name.
const LEARN_PER_PAGE: usize = 3;

/// The names of the numbers a site gives its tags (`data-tags="29 39"`). The site does not tell them: a page of one tag lists galleries that all
/// carry its number, so the number that every card of the page has (and no name has yet) is the number of the tag. Only the numbers that the works
/// read so far carry are looked for and kept.
#[derive(Default)]
struct Learner {
    loaded: bool,
    names: HashMap<(&'static str, u64), String>,
    used: HashSet<(&'static str, u64)>,
    /// By attribute: the next page of the listing, the slugs read from it and not asked yet, and whether the listing is read to its end.
    queues: HashMap<&'static str, (u64, std::collections::VecDeque<String>, bool)>,
}

/// Moves the URLs of a built-in crawl `Source` to `site.origin()` when `[search.site_origins]` overrides the site's origin.
fn rebase_source(source: Source, site: &Site) -> Source {
    match source {
        Source::Hitomi => Source::Hitomi,
        Source::WordPress(url) => Source::WordPress(site.rebase(&url)),
        Source::Pages(url) => Source::Pages(site.rebase(&url)),
        Source::Cards(url) => Source::Cards(site.rebase(&url)),
        Source::GalleryIds(url) => Source::GalleryIds(site.rebase(&url)),
        Source::Lists(urls) => Source::Lists(urls.into_iter().map(|url| site.rebase(&url)).collect()),
    }
}

impl Crawler {
    /// Checks `[crawl]` and finds its sites. The sites that the engine does not have are an error, so a typo shows at once.
    pub fn new(engine: Arc<Engine>, config: CrawlConfig) -> Result<Self> {
        let named: Vec<(String, Source)> = sources()
            .into_iter()
            .map(|(name, source)| {
                let source = match engine.site_named(name) {
                    Some(index) => rebase_source(source, engine.site(index)),
                    None => source,
                };
                (name.to_string(), source)
            })
            .collect();

        Self::with_sources(engine, config, named)
    }

    pub fn with_sources(engine: Arc<Engine>, config: CrawlConfig, sources: Vec<(String, Source)>) -> Result<Self> {
        let shard = parse_shard(&config.shard)?;
        let ids = parse_gallery_ids(&config.gallery_ids)?;
        let schedule = Schedule::parse(&config.schedule).map_err(|e| format!("[crawl] schedule: {e}"))?;
        let offset_seconds = parse_utc_offset(&config.utc_offset).map_err(|e| format!("[crawl] {e}"))?;

        for name in &config.sites {
            if !sources.iter().any(|(known, _)| known.eq_ignore_ascii_case(name)) {
                return Err(format!("[crawl] sites: {name:?} has no list that can be read ({})", sources.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")).into());
            }
        }

        let off: HashSet<String> = config.disabled_sites.iter().map(|name| name.to_lowercase()).collect();
        let mut chosen = Vec::new();

        for (name, source) in sources {
            if !is_wanted(&config, &name) {
                continue;
            }
            match engine.site_named(&name) {
                Some(_) if off.contains(&name.to_lowercase()) => log::info!("crawl: {name} is in [crawl] disabled_sites, left out"),
                Some(index) => chosen.push((index, source)),
                None => log::warn!("crawl: {name} is not one of the sites of this program, left out"),
            }
        }

        Ok(Self { engine, config, sources: chosen, shard, ids, schedule, offset_seconds, tag_names: Default::default(), names_loaded: Default::default(), learners: Default::default(), hub: None, job_pages: 0, job_seconds: 0, bans: Default::default(), probe_sites: Vec::new(), remote: None })
    }

    /// A worker asks the host for the names of the tags and gives it the ones it learns, so no worker asks a site again for what another one knows.
    pub fn with_remote(mut self, remote: crate::dist::Remote) -> Self {
        self.remote = Some(remote);
        self
    }

    /// The names of the numbers a site gives its tags (`site_tag_names`): of the host when this is a worker (the own database when the host does not answer).
    async fn known_names(&self, website: &str) -> Vec<(String, u64, String)> {
        if let Some(remote) = &self.remote {
            match remote.names(website).await {
                Ok(names) => return names,
                Err(e) => log::warn!("crawl {website}: the names of the tags of the host: {e}"),
            }
        }
        self.engine.store().site_tag_names(website).await.unwrap_or_default()
    }

    /// Keeps a name learned (with the host when this is a worker). False when it could not be kept.
    async fn remember_name(&self, website: &str, attribute: &str, id: u64, name: &str) -> bool {
        if let Some(remote) = &self.remote {
            match remote.learned(website, attribute, id, name).await {
                Ok(()) => return true,
                Err(e) => log::warn!("crawl {website}: the name of a tag was not given to the host: {e}"),
            }
        }
        self.engine.store().save_site_tag_name(website, attribute, id, name).await.is_ok()
    }

    /// The pages of the sites are read by the workers of this host: the first walk of a numbered list is cut in jobs of `job_pages` pages that any worker takes, twice
    /// as many of them waiting or running as there are workers alive in the hub (a worker that stopped answering is not counted any more).
    pub fn with_hub(mut self, hub: Arc<crate::dist::Hub>, job_pages: usize, job_seconds: u64) -> Self {
        self.hub = Some(hub);
        self.job_pages = job_pages;
        self.job_seconds = job_seconds;
        self
    }

    /// The sites whose pages the workers of the host look at (the verified sites): the id check of the other sites is left out while there are workers.
    pub fn with_probe_sites(mut self, sites: Vec<&'static str>) -> Self {
        self.probe_sites = sites.into_iter().map(str::to_string).collect();
        self
    }

    /// The names of the sites that this crawl reads.
    pub fn site_names(&self) -> Vec<&'static str> {
        self.sources.iter().map(|(index, _)| self.engine.site(*index).def.name).collect()
    }

    /// The part of the walk that this server reads, for each site: the whole of it (the host of workers cuts the first walk of a numbered list into jobs of pages that
    /// the workers take, `walk_ranges`, so there are no parts of a site to keep).
    fn lanes(&self, _source: &Source, name: &str) -> Vec<Lane> {
        let shard = if self.hub.is_some() { (0, 1) } else { self.shard };

        vec![Lane { shard, ids: self.ids, key: name.to_string(), refresher: true }]
    }

    /// Walks every site, each in a task of its own (each part of it, with workers), for as long as the server runs.
    pub async fn run(self: Arc<Self>) {
        let mut tasks = JoinSet::new();

        log::info!("crawl: {} sites, shard {}/{}", self.sources.len(), self.shard.0, self.shard.1);

        for place in 0..self.sources.len() {
            let (index, source) = &self.sources[place];
            let name = self.engine.site(*index).def.name;

            for lane in self.lanes(source, name) {
                tasks.spawn(self.clone().run_site(place, lane));
            }
            // the host of workers looks at the top of a list while its first walk is going (the gap check)
            if self.watched_sites().contains(&name) {
                tasks.spawn(self.clone().watch_site(place));
            }
        }
        while tasks.join_next().await.is_some() {}
    }

    async fn run_site(self: Arc<Self>, place: usize, lane: Lane) {
        let (index, source) = &self.sources[place];
        let name = self.engine.site(*index).def.name;

        // a list that is read with the cursor of the page before cannot be shared: the first machine reads it
        // (the ids of E-Hentai can be cut into ranges instead: `gallery_ids`)
        let ranged = matches!(source, Source::GalleryIds(_)) && lane.ids != (None, None);

        if matches!(source, Source::Cards(_) | Source::GalleryIds(_)) && lane.shard.0 != 0 && !ranged {
            log::info!("crawl {name}: the pages follow one another, so shard 0 reads this site");
            return;
        }

        let retry = Duration::from_secs(self.config.retry_minutes.max(1) * 60);

        loop {
            let done = match self.engine.store().crawl_state(&lane.key).await {
                // a part that has no place yet of a site that was read to its end before it was cut in parts is read to its end
                Ok(None) if lane.key != name => match self.engine.store().crawl_state(name).await {
                    Ok(state) => state.is_some_and(|row| row.done),
                    Err(_) => false,
                },
                Ok(state) => state.is_some_and(|row| row.done),
                Err(e) => {
                    log::warn!("crawl {name}: {e}");
                    tokio::time::sleep(retry).await;
                    continue;
                }
            };

            // a machine that reads the ids below `hi` has read its range: the newest pages are read again by the machine with no `hi`
            if done && ranged && lane.ids.1.is_some() {
                log::info!("crawl {name}: the ids {} are read", self.config.gallery_ids);
                return;
            }
            // a part of a site that is read by workers: only one part reads the newest pages again
            if done && !lane.refresher {
                log::info!("crawl {}: this part is read", lane.key);
                return;
            }

            if done {
                self.wait_for_schedule().await;
            }

            match self.walk_lane(*index, source, &lane).await {
                Ok(walk) => {
                    if walk.finished {
                        log::info!("crawl {name}: the list is read to its end ({} new works in the last walk)", walk.new);
                        if (ranged && lane.ids.1.is_some()) || !lane.refresher {
                            return;
                        }
                    } else if done {
                        log::info!("crawl {name}: {} pages read again, {} new works", walk.pages, walk.new);
                    }
                    // the ids that no list showed are looked at after the newest pages (once the list is read, the refresher goes on)
                    if done && lane.refresher {
                        if let Err(e) = self.id_gap_pass(*index).await {
                            log::warn!("id gap {name}: {e}");
                        }
                    }
                }
                Err(e) => {
                    self.note_ban(*index, &e);
                    // a ban says how long it lasts: the next try waits that long (a request while banned may make it longer)
                    let wait = ban_wait(&e).map_or(retry, |ban| ban.max(retry));
                    log::warn!("crawl {name}: {e}, again in {} minutes", wait.as_secs() / 60);
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }

    /// Waits for the next minute that the schedule names.
    async fn wait_for_schedule(&self) {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;

            if self.schedule.matches(&Minute::from_unix(unix_now(), self.offset_seconds)) {
                return;
            }
        }
    }

    /// One walk of a site: the rest of the first walk when it is not done, the newest pages again when it is. Stops at the first
    /// error (what was saved stays saved, and the cursor with it).
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn walk(&self, index: usize, source: &Source) -> std::result::Result<Walk, String> {
        let name = self.engine.site(index).def.name;

        self.walk_lane(index, source, &Lane { shard: self.shard, ids: self.ids, key: name.to_string(), refresher: true }).await
    }

    async fn walk_lane(&self, index: usize, source: &Source, lane: &Lane) -> std::result::Result<Walk, String> {
        let site = self.engine.site(index);
        let name = site.def.name;
        let mut state = self.engine.store().crawl_state(&lane.key).await.map_err(|e| e.to_string())?;
        if state.is_none() && lane.key != name {
            state = self.engine.store().crawl_state(name).await.map_err(|e| e.to_string())?.filter(|row| row.done);
        }
        let first = !state.as_ref().is_some_and(|row| row.done);

        // the host of workers reads the first walk of a numbered list in jobs of pages that any worker takes; a reversed site is not one of them,
        // since its walk goes down from the last page while the ranges of the jobs go up from the first
        if first && self.hub.is_some() && lane.key == name && numbered(source) && !crawls_reverse(name) {
            return self.walk_ranges(index, source, lane).await;
        }
        let cursor = if first { state.map(|row| row.cursor).unwrap_or_default() } else { String::new() };
        let mut walk = Walk::default();

        // a first walk that is taken up again: the list moved while it was stopped (new works are on the first pages, and what was
        // read is further down than the cursor says), so the newest pages are read again up to a page that is known, as every later
        // walk does, and then the walk goes on from its cursor
        if first && !cursor.is_empty() && lane.ids.1.is_none() && lane.refresher {
            let caught_up = self.pages(index, source, String::new(), (0, 1), false, lane).await?;
            log::info!("crawl {name}: {} pages read again from the newest, {} new works, before the walk goes on", caught_up.pages, caught_up.new);
            walk.pages += caught_up.pages;
            walk.new += caught_up.new;
        }

        let rest = self.pages(index, source, cursor, if first { lane.shard } else { (0, 1) }, first, lane).await?;
        walk.pages += rest.pages;
        walk.new += rest.new;
        walk.finished = rest.finished;

        Ok(walk)
    }

    /// The cursor that makes a job start at `page` of a numbered list.
    fn cursor_of(&self, source: &Source, page: u64) -> String {
        match source {
            Source::Hitomi => ((page - 1) * self.config.hitomi_batch.max(1) as u64).to_string(),
            _ => page.to_string(),
        }
    }

    /// The page that a cursor of a numbered list names (the other way of `cursor_of`).
    fn page_of(&self, source: &Source, cursor: &str) -> Option<u64> {
        let number: u64 = cursor.parse().ok()?;

        Some(match source {
            Source::Hitomi => number / self.config.hitomi_batch.max(1) as u64 + 1,
            _ => number,
        })
    }

    /// The first walk of a numbered list by the host of workers: the pages are given out in ranges of `job_pages` (at most twice as many of them out as there are workers
    /// alive, counted again at each round so a worker that joined or died changes it right away), the
    /// workers read them in any order, and what is read is kept as ranges in the database (the place a restart goes on from is the first page that is not read). The
    /// list is read when a job meets its end (an empty page, a page that is the one before) and every page before it is read. A list that the site can give with the oldest
    /// works first is read so, since its pages do not move while it is read.
    async fn walk_ranges(&self, index: usize, source: &Source, _lane: &Lane) -> std::result::Result<Walk, String> {
        let name = self.engine.site(index).def.name;
        let Some(hub) = self.hub.clone() else { return Err("no workers".to_string()) };
        let store = self.engine.store();
        let mut done = Ranges::new(&store.crawl_ranges(name).await.map_err(|e| e.to_string())?);
        // the rows are one for each job of the walks before: they are written as the joined ranges
        store.save_crawl_ranges(name, &done.list()).await.map_err(|e| e.to_string())?;

        let oldest = can_oldest(source);
        let absent_is_gone = oldest && self.engine.site(index).def.absent_is_gone;
        // a newest-first list moves when a work is added at the top: when each page is read is kept, and the top is looked at (`gap.rs`)
        let check = gap_checked(source) && self.config.gap_check;
        let width = self.job_pages.max(1) as u64;
        let mut pending: HashMap<u64, u64> = HashMap::new();
        let mut tasks: JoinSet<(u64, std::result::Result<(crate::dist::Done, i64, i64), String>)> = JoinSet::new();
        let mut walk = Walk::default();
        // the start of the lowest job in which the list ended
        let mut end: Option<u64> = None;
        let mut from = 1;
        let mut reported = 0;

        // the look at the top that the reads are compared with starts before the first job
        if check && self.config.watch_seconds > 0 && store.watch(name).await.map_err(|e| e.to_string())?.is_none() {
            self.watch_once(index, source, true).await?;
        }

        loop {
            // counted again at each round: the workers are as many as are answering now, and two jobs each
            // so a job that runs longer than its pages need does not leave a worker idle
            let lookahead = hub.alive().max(1) * 2;
            while tasks.len() < lookahead {
                let start = next_free(&done, &pending, from);
                if end.is_some_and(|end| start >= end) {
                    break;
                }
                let job = crate::dist::Job::Step { cursor: self.cursor_of(source, start), shard: (0, 1), ids: (None, None), pages: width as usize, seconds: self.job_seconds, oldest };
                let (hub, site) = (hub.clone(), name.to_string());

                pending.insert(start, start + width - 1);
                from = start;
                tasks.spawn(async move {
                    let answer = hub.submit_timed(&site, job).await.map(|(done, taken)| (done, taken, gap::now_ms()));

                    (start, answer)
                });
            }

            let Some(finished) = tasks.join_next().await else { break };
            let (start, answer) = finished.map_err(|e| e.to_string())?;
            let hi = pending.remove(&start).unwrap_or(start + width - 1);
            let (answer, taken, answered) = answer?;
            let step = match answer {
                crate::dist::Done::Step(step) => step?,
                _ => return Err("a worker answered with something that is not a page".to_string()),
            };

            // a job that stopped early (a page could not be read) gives the pages it read, and the rest is given out again
            let read_to = match &step.next {
                Some(next) => self.page_of(source, next).filter(|page| *page > start).ok_or_else(|| format!("a job from page {start} came back with no pages read"))? - 1,
                None => hi,
            };
            let works = self.engine.works_of(step.links).await?;
            // the job that met the end of the list read the pages up to the one that was empty (or repeated): the pages after it were not asked for
            let asked = if step.next.is_none() && !step.at.is_empty() { (step.at.len() as u64).min(read_to - start + 1) } else { read_to - start + 1 };
            let reads = if check { page_reads(start, asked, taken, answered, &step.at, next_ms()) } else { Vec::new() };
            let new = store.save_crawled_range_read(name, unix_now(), &works, start, read_to, &reads).await.map_err(|e| e.to_string())?;

            // a list read in the order of the ids has no room for a saved work whose id is among the ones it gave and is not one of them
            if absent_is_gone {
                let ids: Vec<i64> = works.iter().filter_map(|work| work.extra.site_id).collect();

                if ids.windows(2).all(|pair| pair[0] < pair[1]) {
                    let gone = store.mark_absent(name, &works, unix_now()).await.map_err(|e| e.to_string())?;
                    if gone > 0 {
                        log::info!("crawl {name}: {gone} saved works are not in the pages {start}-{read_to}, marked gone");
                    }
                } else {
                    log::warn!("crawl {name}: the pages {start}-{read_to} are not in the order of the ids, no work is marked gone by them");
                }
            }

            done.add(start, read_to);
            from = from.min(read_to + 1);
            walk.pages += (read_to - start + 1) as usize;
            walk.new += new;
            if step.next.is_none() {
                end = Some(end.map_or(start, |end| end.min(start)));
            }
            if walk.pages / 50 > reported {
                reported = walk.pages / 50;
                log::info!("crawl {name}: {} pages read, {} new works, pages up to {} are read", walk.pages, walk.new, done.first_gap(1) - 1);
            }
        }

        if end.is_some_and(|end| done.first_gap(1) > end) {
            // the boundaries of pages that were read out of order while the top grew are read again, then the list is read
            if check {
                self.gap_pass(index, source, &hub).await?;
            }
            store.mark_crawled(name, unix_now()).await.map_err(|e| e.to_string())?;
            walk.finished = true;
            // the whole list was read in the order of the ids: the saved works that none of its pages gave an id to are not in it
            if absent_is_gone {
                store.sweep_unseen(name, unix_now()).await.map_err(|e| e.to_string())?;
            }
        }

        Ok(walk)
    }

    /// Reads pages from `cursor`. A first walk (`first`) goes to the end of the list and saves where it is after each page; any
    /// other stops at the first page with nothing new in it (or after `refresh_pages`) and leaves the saved place as it is.
    async fn pages(&self, index: usize, source: &Source, mut cursor: String, shard: (u64, u64), first: bool, lane: &Lane) -> std::result::Result<Walk, String> {
        let name = self.engine.site(index).def.name;
        let mut walk = Walk::default();
        let mut idle = 0;
        // the first pages of DLsite are sparse (a few works among the ones not out yet), so a page of this machine may be empty after a work
        let leading_empty = if name == "DLsite" && cursor.is_empty() { EMPTY_PAGES_AT_START } else { 0 };

        loop {
            // the first walk is read in jobs of `job_pages` pages; the newest pages are read again one page at a time (they stop at the first page with nothing new)
            let step = self.step_again(index, source, &cursor, shard, lane.ids, if first { self.job_pages } else { 0 }, self.job_seconds, false).await?;
            let mut next = step.next.clone();
            let listed = step.links.len();
            if next.is_none() && matches!(source, Source::Pages(_)) && walk.pages < leading_empty {
                next = Some((page_number(&cursor, shard) + shard.1).to_string());
            }
            let works = self.engine.works_of(step.links).await?;
            // a list that repeats its last page (Wnacg) never has an empty one: this many pages in a row without a new work end a first walk
            if first && idle >= IDLE_PAGES_AT_END && matches!(source, Source::Pages(_)) {
                next = None;
            }
            let finished = next.is_none();
            let position = if first { Some((next.as_deref().unwrap_or(""), finished)) } else { None };
            let new = self.engine.store().save_crawled_in(&lane.key, name, unix_now(), &works, position).await.map_err(|e| e.to_string())?;

            walk.pages += 1;
            walk.new += new;
            idle = if new == 0 { idle + 1 } else { 0 };
            log::debug!("crawl {name}: {listed} works on the page after {cursor:?}, {new} new");
            if first && walk.pages % 50 == 0 {
                log::info!("crawl {name}: {} pages read, {} new works, at {:?}", walk.pages, walk.new, next.as_deref().unwrap_or("the end"));
            }

            match next {
                None => {
                    walk.finished = first;
                    return Ok(walk);
                }
                Some(next) => cursor = next,
            }
            if !first && ((new == 0 && listed > 0) || walk.pages >= self.config.refresh_pages.max(1)) {
                return Ok(walk);
            }
        }
    }

    /// `step`, asked again after a short wait when it fails (the sites answer 502, 504 and broken bodies now and then), so a walk does
    /// not wait `retry_minutes` for every one of them. A ban of the address is not asked again.
    async fn step_again(&self, index: usize, source: &Source, cursor: &str, shard: (u64, u64), ids: (Option<u64>, Option<u64>), pages: usize, seconds: u64, oldest: bool) -> std::result::Result<Step, String> {
        // the host of workers: a worker reads the page (and tries again as a server on its own does)
        if let Some(hub) = &self.hub {
            let job = crate::dist::Job::Step { cursor: cursor.to_string(), shard, ids, pages, seconds, oldest };

            return match hub.submit(self.engine.site(index).def.name, job).await? {
                crate::dist::Done::Step(step) => step,
                _ => Err("a worker answered with something that is not a page".to_string()),
            };
        }

        self.step_retried(index, source, cursor, shard, ids, oldest).await
    }

    /// What a worker does with a job: the page of a site of this crawl, by the name of the site.
    /// Reads pages one after another until `pages` pages are read (0 or 1: one page) or `seconds` have passed (0: no time limit), the list ends, or a page cannot be read (what was read is
    /// given, and `next` is the page that failed, so the host goes on from there). A page that is the same as the one before it (the last page
    /// of a list that repeats it) ends the job too.
    pub async fn step_local(&self, site: &str, cursor: &str, shard: (u64, u64), ids: (Option<u64>, Option<u64>), pages: usize, seconds: u64, oldest: bool) -> std::result::Result<Step, String> {
        let started = std::time::Instant::now();
        let Some((index, source)) = self.sources.iter().find(|(index, _)| self.engine.site(*index).def.name == site) else { return Err(format!("{site} is not read by this worker")) };
        let mut step = self.step_retried(*index, source, cursor, shard, ids, oldest).await?;
        step.at = vec![started.elapsed().as_millis().min(u32::MAX as u128) as u32];
        let mut last: Vec<String> = step.links.iter().map(|link| link.path.clone()).collect();

        // a job ends with enough pages or when it has read for `seconds` (a slow site gives fewer pages, so a job is never longer than a few minutes)
        let mut read = 1;

        while read < pages && (seconds == 0 || started.elapsed().as_secs() < seconds) {
            let Some(next) = step.next.clone() else { break };
            let more = match self.step_retried(*index, source, &next, shard, ids, oldest).await {
                Ok(more) => more,
                Err(e) => {
                    log::warn!("crawl {site}: {e}, the job is given back with {} works", step.links.len());
                    break;
                }
            };
            let paths: Vec<String> = more.links.iter().map(|link| link.path.clone()).collect();

            // the page is the one before: the list repeats its last page (Wnacg), so it has ended
            if paths == last {
                step.next = None;
                break;
            }
            last = paths;
            read += 1;
            step.links.extend(more.links);
            step.next = more.next;
            step.at.push(started.elapsed().as_millis().min(u32::MAX as u128) as u32);
        }

        Ok(step)
    }

    async fn step_retried(&self, index: usize, source: &Source, cursor: &str, shard: (u64, u64), ids: (Option<u64>, Option<u64>), oldest: bool) -> std::result::Result<Step, String> {
        let mut waits = STEP_RETRY_SECS.iter();

        loop {
            match self.step_with(index, source, cursor, shard, ids, oldest).await {
                Err(e) if !e.contains("banned") => match waits.next() {
                    Some(secs) => {
                        log::debug!("crawl {}: {e}, again in {secs} s", self.engine.site(index).def.name);
                        tokio::time::sleep(Duration::from_secs(*secs)).await;
                    }
                    None => return Err(e),
                },
                other => return other,
            }
        }
    }

    /// The page of the list at `cursor` (empty: the first), and where the next one is.
    #[cfg(test)]
    async fn step(&self, index: usize, source: &Source, cursor: &str, shard: (u64, u64), ids: (Option<u64>, Option<u64>)) -> std::result::Result<Step, String> {
        self.step_with(index, source, cursor, shard, ids, false).await
    }

    /// `step`, with `oldest` the list of the oldest works first when the site can (`oldest_first`): the pages of such a list do not move when works are added.
    async fn step_with(&self, index: usize, source: &Source, cursor: &str, shard: (u64, u64), ids: (Option<u64>, Option<u64>), oldest: bool) -> std::result::Result<Step, String> {
        let site = self.engine.site(index);

        match source {
            Source::Hitomi => self.hitomi_step(index, cursor, shard).await,
            Source::WordPress(template) => {
                let number = page_number(cursor, shard);
                let url = if oldest { oldest_first(template) } else { template.clone() }.replace("{n}", &number.to_string());
                // a page beyond the last one is a 400 of WordPress: the end of the list
                let body = match self.engine.get_page(index, &url).await {
                    Ok((_, body)) => body,
                    Err(e) if e == "HTTP 400" => return Ok(Step { links: Vec::new(), next: None, at: Vec::new() }),
                    Err(e) => return Err(e),
                };

                let mut links = wordpress_links(site, &body)?;
                self.name_tags(index, &body, &mut links).await;
                let next = (!links.is_empty()).then(|| (number + shard.1).to_string());

                Ok(Step { links, next, at: Vec::new() })
            }
            Source::Pages(template) => {
                // a reversed site carries no sort parameter of its own (?order=asc, ?sort=id_asc, ?orderby=id&order=asc and ?dir=asc are all ignored by it), so it is walked down from the last page instead (`crawls_reverse`): the first step reads page one only to learn how many pages there are, and every step after that goes down from there. The newest works land on page one, which the walk reads last, so the pages already read stay put while it runs.
                let reverse = crawls_reverse(site.def.name);
                let discovering = reverse && cursor.is_empty();
                let number = if discovering { 1 } else { page_number(cursor, shard) };
                // a page beyond the last one is a 404 (DLsite)
                let template = if oldest { oldest_first(template) } else { template.clone() };
                let (page_url, body) = match self.engine.get_page(index, &template.replace("{n}", &number.to_string())).await {
                    Ok(page) => page,
                    Err(e) if e == "HTTP 404" && number > 1 => return Ok(Step { links: Vec::new(), next: None, at: Vec::new() }),
                    Err(e) => return Err(e),
                };
                let mut links = site.read(&page_url, &body, MOST_LINKS)?;
                if matches!(site.def.name, "AsmHentai" | "HentaiEra") {
                    self.name_cards(index, &body, &mut links).await;
                }
                if discovering {
                    // the descent starts at the far end of the list, one machine's offset in from it so the shards still spread out; a list too short to paginate holds only the page just read
                    let total = last_page(&template, site.origin(), &body).unwrap_or(1);
                    let start = total.saturating_sub(shard.0).max(1);

                    return Ok(Step { links, next: (total > 1).then(|| start.to_string()), at: Vec::new() });
                }
                let next = if reverse {
                    // down one stride each step until page one itself has been read; that is where the newest works are, so once it has been read the walk is done with the list
                    (number > 1).then(|| number.saturating_sub(shard.1).max(1).to_string())
                } else {
                    (!links.is_empty()).then(|| (number + shard.1).to_string())
                };

                Ok(Step { links, next, at: Vec::new() })
            }
            Source::Lists(templates) => self.lists_step(index, templates, cursor, shard).await,
            Source::Cards(first) => {
                let url = if cursor.is_empty() { first.clone() } else { site.rebase(cursor) };
                let (page_url, body) = self.engine.get_page(index, &url).await?;
                let links = site.read(&page_url, &body, MOST_LINKS)?;
                let next = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|json| json.get("next")?.as_str().map(str::to_string))
                    .filter(|next| !links.is_empty() && !next.is_empty());

                Ok(Step { links, next, at: Vec::new() })
            }
            Source::GalleryIds(first) => {
                // a machine of a range starts under its `hi` (`?next=` lists the galleries with a smaller id)
                let url = match (cursor.is_empty(), ids.1) {
                    (true, Some(hi)) => format!("{first}?next={}", hi + 1),
                    (true, None) => first.clone(),
                    (false, _) => format!("{first}?next={cursor}"),
                };
                let (page_url, body) = self.engine.get_page(index, &url).await?;
                let links = site.read(&page_url, &body, MOST_LINKS)?;
                // below an id that has galleries under it, a page with none is not the end of the list but an answer that is not a list:
                // the walk is not ended by it (vultr was ended at 1 771 304 of 1 859 999 by one), and the page is asked again later
                if links.is_empty() && cursor.parse::<u64>().is_ok_and(|id| id > 1000) {
                    return Err(format!("E-Hentai answered a page with no gallery after the id {cursor}"));
                }
                // the walk of a range ends at its `lo`
                let next = links.iter().filter_map(|link| gallery_id(&link.path)).min().filter(|id| ids.0.is_none_or(|lo| *id > lo)).map(|id| id.to_string());

                Ok(Step { links, next, at: Vec::new() })
            }
        }
    }

    /// A batch of the galleries of Hitomi.La: the ids at the cursor (an offset in the index, in ids), and the title of each id that is not saved.
    async fn hitomi_step(&self, index: usize, cursor: &str, shard: (u64, u64)) -> std::result::Result<Step, String> {
        use crate::hitomi::{parse_gallery, Fetch};

        let batch = self.config.hitomi_batch.max(1) as u64;
        // the cursor is the offset of the next batch of this machine; the first one is the k-th batch of the index
        let offset = if cursor.is_empty() { shard.0 * batch } else { cursor.parse::<u64>().map_err(|_| format!("the cursor {cursor:?} is not an offset"))? };
        let mut fetch = self.engine.hitomi(index);
        let path = format!("/{}", self.config.hitomi_index.trim_start_matches('/'));

        let bytes = match fetch.get(&path, Some((offset * 4, (offset + batch) * 4 - 1))).await {
            Ok(bytes) => bytes,
            // an offset beyond the end of the file is a 416
            Err(e) if e.contains("416") => Vec::new(),
            Err(e) => return Err(e),
        };
        let ids: Vec<u32> = bytes.chunks_exact(4).map(|id| u32::from_be_bytes([id[0], id[1], id[2], id[3]])).collect();

        if ids.is_empty() {
            return Ok(Step { links: Vec::new(), next: None, at: Vec::new() });
        }

        let paths: Vec<String> = ids.iter().map(|id| format!("/galleries/{id}.html")).collect();
        let known = self.engine.store().known_paths(self.engine.site(index).def.name, &paths).await.map_err(|e| e.to_string())?;
        let mut links = Vec::new();
        let mut failed = None;

        for (id, path) in ids.iter().zip(&paths) {
            if known.contains(path) {
                continue;
            }
            match fetch.get(&format!("/galleries/{id}.js"), None).await {
                Ok(body) => links.extend(parse_gallery(*id, &String::from_utf8_lossy(&body)).map(|gallery| gallery.link())),
                // a gallery whose file is gone (HTTP 404) is not an error: it is left out
                Err(e) if e.contains("404") => {}
                Err(e) => failed = Some(e),
            }
        }
        if let Some(error) = failed.filter(|_| links.is_empty() && known.len() < ids.len()) {
            return Err(error);
        }

        let more = bytes.len() as u64 >= batch * 4;

        Ok(Step { links, next: more.then(|| (offset + batch * shard.1).to_string()), at: Vec::new() })
    }
}

impl Crawler {
    /// One page of `Source::Lists`. The cursor is `list:page`; a reversed site spends its first visit of a list on the page zero that stands for "the first page is not read yet" (`crawls_reverse`).
    async fn lists_step(&self, index: usize, templates: &[String], cursor: &str, shard: (u64, u64)) -> std::result::Result<Step, String> {
        let site = self.engine.site(index);
        let reverse = crawls_reverse(site.def.name);
        let (list, number) = cursor
            .split_once(':')
            .and_then(|(list, number)| Some((list.parse::<usize>().ok()?, number.parse::<u64>().ok()?)))
            .unwrap_or((0, if reverse { 0 } else { shard.0 + 1 }));
        let Some(template) = templates.get(list) else { return Ok(Step { links: Vec::new(), next: None, at: Vec::new() }) };
        // the first visit of a list of a reversed site reads page one to learn how many pages the list has, then goes down from there
        let discovering = reverse && number == 0;
        let page = if discovering { 1 } else { number };
        let address = if page == 1 { template.replace("&page={n}", "") } else { template.clone() }.replace("{n}", &page.to_string());
        let after_list = || (list + 1 < templates.len()).then(|| format!("{}:{}", list + 1, if reverse { 0 } else { shard.0 + 1 }));

        let (page_url, body) = match self.engine.get_page(index, &address).await {
            Ok(page) => page,
            Err(e) if page > 1 && matches!(e.as_str(), "HTTP 403" | "HTTP 404" | "HTTP 302") => return Ok(Step { links: Vec::new(), next: after_list(), at: Vec::new() }),
            Err(e) => return Err(e),
        };
        let links = site.read(&page_url, &body, MOST_LINKS)?;
        let last = last_page(template, site.origin(), &body);

        if discovering {
            // the descent starts at the far end of the category, one machine's offset in from it so the shards still spread out; a category too short to paginate holds only the page just read
            let total = last.unwrap_or(1);
            let start = total.saturating_sub(shard.0).max(1);

            return Ok(Step { links, next: if total > 1 { Some(format!("{list}:{start}")) } else { after_list() }, at: Vec::new() });
        }
        if reverse {
            // down one stride each step until page one itself has been read - that is where the newest works of the category are - and then on to the next category
            let next = if number > 1 { Some(format!("{list}:{}", number.saturating_sub(shard.1).max(1))) } else { after_list() };

            return Ok(Step { links, next, at: Vec::new() });
        }

        let ended = links.is_empty() || last.is_some_and(|last| number + shard.1 > last);
        let next = if ended { after_list() } else { Some(format!("{list}:{}", number + shard.1)) };

        Ok(Step { links, next, at: Vec::new() })
    }

    /// Puts the tags, the artists and the groups on the links of a list page of AsmHentai or HentaiEra, which only carry numbers. A number whose
    /// name is not learned yet is left out (the work is saved without it).
    async fn name_cards(&self, index: usize, body: &str, links: &mut [Link]) {
        let cards = crate::sites::card_ids(body);
        let learner = self.learners.lock().unwrap().entry(index).or_default().clone();
        let mut learner = learner.lock().await;
        let website = self.engine.site(index).def.name;

        if !learner.loaded {
            learner.loaded = true;
            for (attribute, id, name) in self.known_names(website).await {
                if let Some((attribute, ..)) = crate::sites::CARD_ATTRIBUTES.iter().find(|(known, ..)| *known == attribute) {
                    learner.names.insert((*attribute, id), name);
                }
            }
        }
        for (_, ids) in &cards {
            learner.used.extend(ids.iter().copied());
        }
        for _ in 0..LEARN_PER_PAGE {
            if !self.learn_one(index, &mut learner).await {
                break;
            }
        }

        for link in links.iter_mut() {
            let Some(gallery) = link.path.split('/').find(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())) else { continue };
            let Some((_, ids)) = cards.iter().find(|(id, _)| id == gallery) else { continue };

            for (attribute, id) in ids {
                let Some(name) = learner.names.get(&(*attribute, *id)) else { continue };
                let kind = crate::sites::CARD_ATTRIBUTES.iter().find(|(known, ..)| known == attribute).map_or(crate::sites::TagKind::Tag, |entry| entry.3);
                let tag = crate::sites::Tag::new(name.clone(), kind);
                if !link.extra.tags.contains(&tag) {
                    link.extra.tags.push(tag);
                }
            }
        }
    }

    /// Reads one page of a tag (or artist, group, ...) to learn the number of it. False when there is nothing left to learn.
    async fn learn_one(&self, index: usize, learner: &mut Learner) -> bool {
        let site = self.engine.site(index);
        let origin = site.origin().to_string();

        // the attribute with the most numbers that works carry and that have no name yet
        let wanted = crate::sites::CARD_ATTRIBUTES
            .iter()
            .filter(|(attribute, ..)| !learner.queues.get(attribute).is_some_and(|(_, slugs, done)| *done && slugs.is_empty()))
            .map(|entry| (learner.used.iter().filter(|(a, id)| a == &entry.0 && !learner.names.contains_key(&(entry.0, *id))).count(), entry))
            .filter(|(missing, _)| *missing > 0)
            .max_by_key(|(missing, _)| *missing);
        let Some((_, (attribute, list, word, _))) = wanted else { return false };
        let queue = learner.queues.entry(attribute).or_insert((1, Default::default(), false));

        if queue.1.is_empty() {
            let url = format!("{origin}{list}?page={}", queue.0);
            queue.0 += 1;
            match self.engine.get_page(index, &url).await {
                Ok((_, page)) => {
                    let slugs = crate::sites::listed_slugs(&page, word);
                    if slugs.is_empty() {
                        queue.2 = true;
                    }
                    queue.1.extend(slugs);
                }
                Err(_) => queue.2 = true,
            }
            return true;
        }

        let Some(slug) = queue.1.pop_front() else { return true };
        let Ok((_, page)) = self.engine.get_page(index, &format!("{origin}/{word}/{slug}/")).await else { return true };
        let cards: Vec<Vec<u64>> = crate::sites::card_ids(&page).into_iter().map(|(_, ids)| ids.into_iter().filter(|(a, _)| a == attribute).map(|(_, id)| id).collect()).collect();

        if cards.len() < 2 {
            return true;
        }
        let mut common: HashSet<u64> = cards[0].iter().copied().collect();
        for card in &cards[1..] {
            common.retain(|id| card.contains(id));
        }
        common.retain(|id| !learner.names.contains_key(&(*attribute, *id)));

        // the one number left is the tag's; a number that no work read carries is not kept
        if let [id] = common.into_iter().collect::<Vec<_>>()[..] {
            if learner.used.contains(&(*attribute, id)) {
                let name = slug.replace('-', " ");
                if self.remember_name(site.def.name, attribute, id, &name).await {
                    learner.names.insert((*attribute, id), name);
                }
            }
        }

        true
    }

    /// Puts the names of the tags on the links of a page of the WordPress API (the posts only have their ids). The name of an id is asked of the
    /// site once (up to 100 ids in a request) and kept in memory; a failed request leaves the tags out, and the works are saved without them.
    /// A site whose posts have no `class_list` (177Picyy) tells the categories only by their ids too: they are named the same way and are tags (the ids of the terms of
    /// WordPress are one series, so a tag and a category never share an id).
    async fn name_tags(&self, index: usize, body: &str, links: &mut [Link]) {
        let Ok(posts) = serde_json::from_str::<Vec<serde_json::Value>>(body) else { return };
        let site = self.engine.site(index);
        let attributes: &[&str] = if posts.iter().any(|post| post.get("class_list").is_some()) { &["tags"] } else { &["tags", "categories"] };

        // the names learned before (kept in `site_tag_names`) are read once
        if self.names_loaded.lock().unwrap().insert(index) {
            let known = self.known_names(site.def.name).await;
            let mut names = self.tag_names.lock().unwrap();
            for (_, id, name) in known.into_iter().filter(|(attribute, ..)| attribute == "tags" || attribute == "categories") {
                names.entry((index, id)).or_insert(name);
            }
        }
        let ids_of = |post: &serde_json::Value, attribute: &str| -> Vec<u64> { post.get(attribute).and_then(|ids| ids.as_array()).map(|ids| ids.iter().filter_map(|id| id.as_u64()).collect()).unwrap_or_default() };

        for attribute in attributes {
            let unknown: Vec<u64> = {
                let names = self.tag_names.lock().unwrap();
                let mut ids: Vec<u64> = posts.iter().flat_map(|post| ids_of(post, attribute)).filter(|id| !names.contains_key(&(index, *id))).collect();
                ids.sort_unstable();
                ids.dedup();
                ids
            };

            for chunk in unknown.chunks(100) {
                let list: Vec<String> = chunk.iter().map(u64::to_string).collect();
                let url = format!("{}/wp-json/wp/v2/{attribute}?per_page=100&include={}&_fields=id,name", site.origin(), list.join(","));
                let Ok((_, answer)) = self.engine.get_page(index, &url).await else { continue };
                let Ok(found) = serde_json::from_str::<Vec<serde_json::Value>>(&answer) else { continue };
                let mut learned: Vec<(u64, String)> = Vec::new();

                for tag in found {
                    if let (Some(id), Some(name)) = (tag.get("id").and_then(|id| id.as_u64()), tag.get("name").and_then(|name| name.as_str())) {
                        learned.push((id, decode(name).trim().to_lowercase()));
                    }
                }
                {
                    let mut names = self.tag_names.lock().unwrap();
                    for (id, name) in &learned {
                        names.insert((index, *id), name.clone());
                    }
                    // an id the site does not know is not asked again (while this process runs)
                    for id in chunk {
                        names.entry((index, *id)).or_default();
                    }
                }
                for (id, name) in learned.iter().filter(|(_, name)| !name.is_empty()) {
                    self.remember_name(site.def.name, attribute, *id, name).await;
                }
            }
        }

        let names = self.tag_names.lock().unwrap();
        for link in links.iter_mut() {
            let Some(post) = posts.iter().find(|post| post.get("link").and_then(|l| l.as_str()).and_then(|l| site.path_of(l)).is_some_and(|path| path == link.path)) else { continue };

            for attribute in attributes {
                for id in ids_of(post, attribute) {
                    if let Some(name) = names.get(&(index, id)).filter(|name| !name.is_empty()) {
                        let tag = crate::sites::Tag::new(name.clone(), crate::sites::TagKind::Tag);
                        if !link.extra.tags.contains(&tag) {
                            link.extra.tags.push(tag);
                        }
                    }
                }
            }
        }
    }
}

/// The lists whose pages have numbers (`{n}`, or a batch of the index of Hitomi.La): any page can be read without the ones before it, so a walk cuts them
/// in ranges of pages that workers take at the same time. The others (the cursor is the address of the next page) are read one page after another.
fn numbered(source: &Source) -> bool {
    matches!(source, Source::Pages(_) | Source::WordPress(_) | Source::Hitomi)
}

/// The address of a list with the oldest works first, from the address with the newest first (WordPress `order=desc`, DLsite `order/release_d/`). A WordPress list is
/// ordered by `id`, not by the date: the date of a post can be set to the past, so a post that is new may come in the middle of the pages read, and the id of a new one is always the highest.
fn oldest_first(template: &str) -> String {
    template.replace("orderby=date&order=desc", "orderby=id&order=asc").replace("order=desc", "order=asc").replace("order/release_d/", "order/release/")
}

/// Whether the list of the site can be read with the oldest works first (`oldest_first`). The pages of such a list do not move when a work is added (a new work
/// is at the end), so the pages that are read at different times leave no work out; the newest-first list moves by every new work.
fn can_oldest(source: &Source) -> bool {
    match source {
        Source::WordPress(template) => template.contains("order=desc"),
        Source::Pages(template) => template.contains("order/release_d/"),
        _ => false,
    }
}

/// Whether the site is walked down from its last page instead of up from its first. Both carry no sort parameter of their own (?order=asc, ?sort=id_asc,
/// ?orderby=id&order=asc and ?dir=asc were all tried live through the solver and ignored), so old-id order cannot be asked for and has to be walked:
/// the walk discovers the number of pages from the pagination links of page one and then goes T, T-1, ... down to 1. New works land on page one, which a
/// descending walk reads last, so every page already read stays put while it runs - the same guarantee the oldest-first ordering gives the WordPress lists.
fn crawls_reverse(name: &str) -> bool {
    matches!(name, "IMHentai" | "NukiBooks")
}

/// The pages of a list that are read, as ranges (`lo..=hi`, joined when they touch).
#[derive(Debug, Default, Clone)]
struct Ranges(std::collections::BTreeMap<u64, u64>);

impl Ranges {
    fn new(list: &[(u64, u64)]) -> Self {
        let mut ranges = Self::default();
        for (lo, hi) in list {
            ranges.add(*lo, *hi);
        }
        ranges
    }

    fn add(&mut self, lo: u64, hi: u64) {
        let (mut lo, mut hi) = (lo, hi);
        let touching: Vec<u64> = self.0.range(..=hi.saturating_add(1)).filter(|(_, end)| end.saturating_add(1) >= lo).map(|(start, _)| *start).collect();

        for start in touching {
            if let Some(end) = self.0.remove(&start) {
                lo = lo.min(start);
                hi = hi.max(end);
            }
        }
        self.0.insert(lo, hi);
    }

    /// The first page from `from` that is not in a range.
    fn first_gap(&self, from: u64) -> u64 {
        match self.0.range(..=from).next_back() {
            Some((_, end)) if *end >= from => end + 1,
            _ => from,
        }
    }

    fn list(&self) -> Vec<(u64, u64)> {
        self.0.iter().map(|(lo, hi)| (*lo, *hi)).collect()
    }
}

/// The first page from `from` that is neither read nor given to a worker (`pending`: start and last page of each job that is out).
fn next_free(done: &Ranges, pending: &HashMap<u64, u64>, from: u64) -> u64 {
    let mut page = from;

    loop {
        page = done.first_gap(page);
        match pending.iter().find(|(lo, hi)| **lo <= page && page <= **hi) {
            Some((_, hi)) => page = hi + 1,
            None => return page,
        }
    }
}

/// The number of the page to read: the first page of this machine, or the one the cursor names.
fn page_number(cursor: &str, shard: (u64, u64)) -> u64 {
    cursor.parse().unwrap_or(shard.0 + 1)
}

/// The number of the last page that a page of a list names: the biggest number in the place of `{n}` in the links of the page (`/cat/x/199`, `&page=417`).
fn last_page(template: &str, origin: &str, html: &str) -> Option<u64> {
    let before = &template[..template.find("{n}")?];
    let key = if before.contains('?') { before.rsplit(['&', '?']).next()? } else { before.strip_prefix(origin)? };
    if key.is_empty() {
        return None;
    }
    let pattern = regex::Regex::new(&format!("{}(\\d+)", regex::escape(key))).ok()?;

    pattern.captures_iter(&html.replace("&amp;", "&")).filter_map(|c| c[1].parse::<u64>().ok()).max()
}

/// The id in `/g/3000000/abcdef0123/`.
fn gallery_id(path: &str) -> Option<u64> {
    path.strip_prefix("/g/")?.split('/').next()?.parse().ok()
}

/// The posts of a page of the WordPress API.
fn wordpress_links(site: &Site, body: &str) -> std::result::Result<Vec<Link>, String> {
    let posts: Vec<serde_json::Value> = serde_json::from_str(body).map_err(|e| format!("not the answer of WordPress: {e}"))?;

    Ok(posts
        .iter()
        .filter_map(|post| {
            let path = site.path_of(post.get("link")?.as_str()?)?;
            let title = decode(post.get("title")?.get("rendered")?.as_str()?).trim().to_string();

            let mut extra = crate::sites::Extra::default();
            // `category-fanzine` and `parody-trickcal-revive` of the classes are tags (a number after the name is the id of a term the post only points at)
            for class in post.get("class_list").and_then(|c| c.as_array()).into_iter().flatten().filter_map(|c| c.as_str()) {
                if let Some(name) = class.strip_prefix("category-").or_else(|| class.strip_prefix("parody-")).filter(|name| !name.chars().all(|c| c.is_ascii_digit())) {
                    extra.tags.push(crate::sites::Tag::new(name.replace('-', " "), crate::sites::TagKind::Tag));
                }
            }
            extra.posted_at = post.get("date").and_then(|d| d.as_str()).and_then(wordpress_time);
            extra.site_id = post.get("id").and_then(|id| id.as_i64());

            (!title.is_empty()).then_some(Link { path, title, extra })
        })
        .collect())
}

/// `2026-11-25T05:35:44` (the time the site is in, which is not told: taken as UTC) as seconds since the epoch.
fn wordpress_time(text: &str) -> Option<i64> {
    let (date, time) = text.split_once('T')?;
    let number = |part: Option<&str>| part?.parse::<i64>().ok();
    let mut date = date.split('-');
    let mut time = time.split(':');

    Some(crate::sites::epoch(number(date.next())?, number(date.next())?, number(date.next())?, number(time.next())?, number(time.next())?))
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_fanza_lists_keep_their_places_and_the_price_of_330_is_cut_by_floor() {
        let lists = super::fanza_lists();

        // the first ones are the ones of the walks that ran (their places are in the saved state)
        assert_eq!(lists[2], "https://book.dmm.co.jp/list/?sort=date&price_min=100&price_max=299&page={n}");
        assert_eq!(lists[3], "https://book.dmm.co.jp/list/?sort=date&price_min=300&price_max=399&page={n}");
        assert!(lists.iter().all(|list| list.contains("{n}")));
        assert!(lists.contains(&"https://book.dmm.co.jp/list/?sort=date&price_min=330&price_max=330&floor=Atl&page={n}".to_string()));
        assert!(lists.contains(&"https://book.dmm.co.jp/list/?sort=date&price_min=331&price_max=399&page={n}".to_string()));
        assert_eq!(lists.len(), lists.iter().collect::<std::collections::HashSet<_>>().len());
    }

    #[test]
    fn a_ban_is_waited_for_as_long_as_the_site_says() {
        use super::ban_wait;
        use std::time::Duration;

        let ban = |tail: &str| format!("the address is banned by the site for a while (This IP address has been temporarily banned due to an excessive request rate. {tail})");

        assert_eq!(ban_wait(&ban("The ban expires in 5 minutes and 0 seconds")), Some(Duration::from_secs(300)));
        assert_eq!(ban_wait(&ban("The ban expires in 1 hours")), Some(Duration::from_secs(3600)));
        assert_eq!(ban_wait(&ban("The ban expires in 1 days, 2 hours and 3 minutes")), Some(Duration::from_secs(86_400 + 7_200 + 180)));
        assert_eq!(ban_wait(&ban("")), None, "a ban without a time is waited for as long as `retry_minutes`");
        assert_eq!(ban_wait("HTTP 503"), None);
    }

    use super::*;
    use crate::config::SearchConfig;
    use crate::sites::{Clean, Format, SiteDef, Support};
    use crate::store::SearchStore;
    use axum::extract::Path as UrlPath;
    use axum::routing::get;
    use axum::Router;

    fn def(name: &'static str, port: u16) -> &'static SiteDef {
        Box::leak(Box::new(SiteDef {
            name,
            legal: false,
            origin: "http://127.0.0.1",
            keep_query: &[],
            pattern: Box::leak(format!(r"^http://127\.0\.0\.1:{port}/work/\d+").into_boxed_str()),
            filter: None,
            search: Some("http://127.0.0.1/?q={q}"),
            cookie: None,
            clean: Clean::Plain,
            format: Format::Html,
            delay_ms: 0,
            japanese: true,
            keep_times: false,
            support: Support::Ready,
            note: "",
            plain_agent: false,
            absent_is_gone: false,
        }))
    }

    /// Three pages of two works, then an empty page; the newest works are on page 1. `moved` adds a work to the top of page 1.
    async fn server(works_per_page: usize, pages: usize) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        let router = Router::new()
            .route(
                "/list/{n}",
                get(move |UrlPath(n): UrlPath<usize>| {
                    let counted = counted.clone();
                    async move {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let links: String = if n <= pages {
                            (0..works_per_page)
                                .map(|i| format!("<a href=\"http://127.0.0.1:{port}/work/{}\">Work number {}</a>", n * 100 + i, n * 100 + i))
                                .collect()
                        } else {
                            String::new()
                        };
                        format!("<html><body>{links}</body></html>")
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        (port, hits)
    }

    /// 177Picyy: the posts have no `class_list`, only the ids of their categories: the names are asked of the site and are tags (tags of the posts are named too).
    #[tokio::test]
    async fn the_categories_of_posts_without_class_list_are_tags() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = Router::new()
            .route("/wp-json/wp/v2/categories", get(|| async { r#"[{"id":30,"name":"Chinese (tt)"},{"id":24,"name":"Japanese (jj)"}]"# }))
            .route("/wp-json/wp/v2/tags", get(|| async { r#"[{"id":7,"name":"Color"}]"# }));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let origin: &'static str = Box::leak(format!("http://127.0.0.1:{port}").into_boxed_str());
        let site: &'static SiteDef = Box::leak(Box::new(SiteDef {
            name: "Listed",
            legal: false,
            origin,
            keep_query: &[],
            pattern: Box::leak(format!(r"^http://127\.0\.0\.1:{port}/html/\d+").into_boxed_str()),
            filter: None,
            search: None,
            cookie: None,
            clean: Clean::Plain,
            format: Format::Html,
            delay_ms: 0,
            japanese: true,
            keep_times: false,
            support: Support::Ready,
            note: "",
            plain_agent: false,
            absent_is_gone: false,
        }));
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let search = SearchConfig { min_delay_ms: 0, ..SearchConfig::default() };
        let engine = Engine::with_sites(vec![Site::new(site)], &search, store.clone(), crate::testing::romanizer_arc());
        let crawler = Crawler::with_sources(engine, CrawlConfig::default(), vec![("Listed".to_string(), Source::Pages(String::new()))]).unwrap();

        let body = format!(r#"[{{"id":1,"link":"{origin}/html/1","title":{{"rendered":"One"}},"categories":[30],"tags":[7]}},{{"id":2,"link":"{origin}/html/2","title":{{"rendered":"Two"}},"categories":[24],"tags":[]}}]"#);
        let mut links = wordpress_links(crawler.engine.site(0), &body).unwrap();
        crawler.name_tags(0, &body, &mut links).await;

        let names = |link: &Link| link.extra.tags.iter().map(|tag| tag.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&links[0]), ["color", "chinese (tt)"]);
        assert_eq!(names(&links[1]), ["japanese (jj)"]);
    }

    async fn crawler(port: u16, config: CrawlConfig) -> (Arc<Crawler>, Arc<SearchStore>) {
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let search = SearchConfig { min_delay_ms: 0, ..SearchConfig::default() };
        let engine = Engine::with_sites(vec![Site::new(def("Listed", port))], &search, store.clone(), crate::testing::romanizer_arc());
        let source = Source::Pages(format!("http://127.0.0.1:{port}/list/{{n}}"));

        (Arc::new(Crawler::with_sources(engine, config, vec![("Listed".to_string(), source)]).unwrap()), store)
    }

    #[test]
    fn ranges_join_when_they_touch_and_say_the_first_page_that_is_not_read() {
        let mut ranges = Ranges::new(&[(1, 10), (21, 30)]);
        assert_eq!(ranges.first_gap(1), 11);
        assert_eq!(ranges.first_gap(15), 15);
        assert_eq!(ranges.first_gap(25), 31);

        ranges.add(11, 20);
        assert_eq!(ranges.list(), [(1, 30)]);
        ranges.add(5, 8);
        ranges.add(40, 45);
        assert_eq!(ranges.list(), [(1, 30), (40, 45)]);

        let pending = HashMap::from([(31, 35), (36, 39)]);
        assert_eq!(next_free(&ranges, &pending, 1), 46);
        assert_eq!(next_free(&Ranges::default(), &HashMap::new(), 1), 1);
    }

    /// A crawler of the host with one worker of its own (as the host reads too).
    async fn host_crawler(port: u16, pages_per_job: usize) -> (Arc<Crawler>, Arc<SearchStore>, Arc<crate::dist::Hub>) {
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let search = SearchConfig { min_delay_ms: 0, ..SearchConfig::default() };
        let engine = Engine::with_sites(vec![Site::new(def("Listed", port))], &search, store.clone(), crate::testing::romanizer_arc());
        let source = Source::Pages(format!("http://127.0.0.1:{port}/list/{{n}}"));
        let hub = Arc::new(crate::dist::Hub::new("token".to_string()));
        // the gap check reads the top of the list too: these tests count the requests of the ranges alone (`gap_tests.rs` has the ones of the check)
        let config = CrawlConfig { gap_check: false, ..CrawlConfig::default() };
        let crawler = Arc::new(Crawler::with_sources(engine, config, vec![("Listed".to_string(), source)]).unwrap().with_hub(hub.clone(), pages_per_job, 0));

        for worker in 0..2 {
            let (hub, crawler) = (hub.clone(), crawler.clone());
            tokio::spawn(async move {
                loop {
                    match hub.take("Listed", "step", &format!("test-{worker}")) {
                        Some((id, crate::dist::Job::Step { cursor, shard, ids, pages, seconds, oldest })) => {
                            let done = crate::dist::Done::Step(crawler.step_local("Listed", &cursor, shard, ids, pages, seconds, oldest).await);
                            hub.report(id, done);
                        }
                        _ => tokio::time::sleep(Duration::from_millis(5)).await,
                    }
                }
            });
        }

        // the lookahead is the number of machines that are alive, so these workers are marked as heard of right
        // away: a hub nothing has asked through yet only promises two pages of jobs at a time, and the walk of
        // the test below counts the requests that reading them costs
        hub.heard_of("test-0");
        hub.heard_of("test-1");

        (crawler, store, hub)
    }

    #[tokio::test]
    async fn the_host_reads_a_numbered_list_in_ranges_that_workers_take() {
        let (port, _hits) = server(2, 7).await;
        let (crawler, store, _hub) = host_crawler(port, 2).await;
        let (index, source) = crawler.sources[0].clone();

        let walk = crawler.walk(index, &source).await.unwrap();

        assert!(walk.finished);
        assert_eq!(store.count_works().await.unwrap(), 14, "7 pages of 2 works");
        assert!(store.crawl_state("Listed").await.unwrap().unwrap().done);
        let ranges = store.crawl_ranges("Listed").await.unwrap();
        assert_eq!(ranges.len(), 1, "the ranges are joined: {ranges:?}");
        assert_eq!(ranges[0].0, 1);
        assert!(ranges[0].1 >= 8, "up to the page that is empty: {ranges:?}");
    }

    #[tokio::test]
    async fn a_walk_in_ranges_goes_on_with_the_pages_that_are_not_read() {
        let (port, hits) = server(2, 7).await;
        let (crawler, store, _hub) = host_crawler(port, 2).await;
        let (index, source) = crawler.sources[0].clone();

        // pages 1 to 4 were read before the server stopped (out of order: 3 and 4 first, and 1 and 2 are not)
        for (lo, hi) in [(3, 4), (5, 6)] {
            let page = crawler.step_local("Listed", &lo.to_string(), (0, 1), (None, None), 2, 0, false).await.unwrap();
            let works = crawler.engine.works_of(page.links).await.unwrap();
            store.save_crawled_range("Listed", 1, &works, lo, hi).await.unwrap();
        }
        let before = hits.load(std::sync::atomic::Ordering::SeqCst);

        let walk = crawler.walk(index, &source).await.unwrap();

        assert!(walk.finished);
        assert_eq!(store.count_works().await.unwrap(), 14);
        // pages 1, 2, 7 and the empty page(s) after: not pages 3 to 6 again. Three machines (the two workers and
        // the host) put out two jobs of two pages each, so the pages from 7 on are asked for by at most six jobs
        let asked = hits.load(std::sync::atomic::Ordering::SeqCst) - before;
        assert!(asked <= 12, "pages 3 to 6 are not read again: {asked} requests");
    }

    #[test]
    fn the_oldest_first_address_is_made_for_the_lists_that_have_one() {
        assert_eq!(oldest_first("https://x/wp-json/wp/v2/posts?page={n}&orderby=date&order=desc"), "https://x/wp-json/wp/v2/posts?page={n}&orderby=id&order=asc");
        assert_eq!(oldest_first("https://www.dlsite.com/books/fsr/order/release_d/per_page/100/page/{n}/"), "https://www.dlsite.com/books/fsr/order/release/per_page/100/page/{n}/");
        assert!(can_oldest(&Source::WordPress("https://x/?order=desc".to_string())));
        assert!(!can_oldest(&Source::Pages("https://wnacg/albums-index-page-{n}.html".to_string())));
        assert!(!can_oldest(&Source::Cards("https://x".to_string())));
    }

    #[tokio::test]
    async fn a_disabled_site_is_not_crawled() {
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let search = SearchConfig { min_delay_ms: 0, ..SearchConfig::default() };
        let engine = Engine::with_sites(vec![Site::new(def("Listed", 1))], &search, store, crate::testing::romanizer_arc());
        let source = Source::Pages("http://127.0.0.1:1/list/{n}".to_string());

        let crawler = Crawler::with_sources(engine.clone(), CrawlConfig { disabled_sites: vec!["listed".into()], ..CrawlConfig::default() }, vec![("Listed".to_string(), source.clone())]).unwrap();
        assert!(crawler.sources.is_empty());

        // a site that the searches leave out (`[search] disabled_sites`) is still crawled
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let search = SearchConfig { min_delay_ms: 0, disabled_sites: vec!["listed".into()], ..SearchConfig::default() };
        let engine = Engine::with_sites(vec![Site::new(def("Listed", 1))], &search, store, crate::testing::romanizer_arc());
        let crawler = Crawler::with_sources(engine, CrawlConfig::default(), vec![("Listed".to_string(), source)]).unwrap();
        assert_eq!(crawler.sources.len(), 1);
    }

    #[test]
    fn the_ids_of_a_range_are_lo_hi() {
        assert_eq!(parse_gallery_ids("").unwrap(), (None, None));
        assert_eq!(parse_gallery_ids("100-2000").unwrap(), (Some(100), Some(2000)));
        assert_eq!(parse_gallery_ids("-2000").unwrap(), (None, Some(2000)));
        assert_eq!(parse_gallery_ids(" 100- ").unwrap(), (Some(100), None));
        assert!(parse_gallery_ids("2000-100").is_err());
        assert!(parse_gallery_ids("abc").is_err());
        assert!(parse_gallery_ids("1-x").is_err());
    }

    #[test]
    fn a_shard_is_k_of_n() {
        assert_eq!(parse_shard("0/1").unwrap(), (0, 1));
        assert_eq!(parse_shard(" 2 / 4 ").unwrap(), (2, 4));
        assert!(parse_shard("4/4").is_err());
        assert!(parse_shard("1/0").is_err());
        assert!(parse_shard("one").is_err());
    }

    #[test]
    fn the_id_of_a_gallery_is_in_its_path() {
        assert_eq!(gallery_id("/g/3000000/abcdef0123/"), Some(3_000_000));
        assert_eq!(gallery_id("/s/abc/1-2"), None);
    }

    #[tokio::test]
    async fn the_first_walk_reads_the_list_to_its_end_and_the_next_one_stops_at_a_known_page() {
        let (port, hits) = server(2, 3).await;
        let (crawler, store) = crawler(port, CrawlConfig::default()).await;
        let (index, source) = crawler.sources[0].clone();

        let first = crawler.walk(index, &source).await.unwrap();
        assert_eq!(first, Walk { pages: 4, new: 6, finished: true }, "three pages of works and the empty page that ends the list");
        assert_eq!(store.counts().await.unwrap().1, 6);
        assert!(store.crawl_state("Listed").await.unwrap().unwrap().done);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 4);

        // the list is done: a walk reads page 1, finds nothing new, and stops
        let next = crawler.walk(index, &source).await.unwrap();
        assert_eq!(next, Walk { pages: 1, new: 0, finished: false });
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn lists_are_read_one_after_the_other_and_lists_are_read_one_after_the_other() {
        let (port, hits) = server(2, 3).await;
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let search = SearchConfig { min_delay_ms: 0, ..SearchConfig::default() };
        let engine = Engine::with_sites(vec![Site::new(def("Listed", port))], &search, store.clone(), crate::testing::romanizer_arc());
        let source = Source::Lists(vec![format!("http://127.0.0.1:{port}/list/{{n}}"), format!("http://127.0.0.1:{port}/list/{{n}}?other=1")]);
        let crawler = Arc::new(Crawler::with_sources(engine, CrawlConfig::default(), vec![("Listed".to_string(), source)]).unwrap());
        let (index, source) = crawler.sources[0].clone();

        // the pages 1 to 3 of the first list and the empty one that ends it, then the same of the second: its works are the ones of the first
        let walk = crawler.walk(index, &source).await.unwrap();
        assert_eq!(walk, Walk { pages: 8, new: 6, finished: true });
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 8);
        assert!(store.crawl_state("Listed").await.unwrap().unwrap().done);
    }

    #[test]
    fn the_last_page_is_the_biggest_number_in_the_place_of_n() {
        let html = r#"<a href="/cat/x/2">2</a><a href="/cat/x/199">199</a><a href="/cat/y/500">y</a>"#;
        assert_eq!(last_page("https://jcomic.net/cat/x/{n}", "https://jcomic.net", html), Some(199));
        let query = r#"<a href="https://b.example/list/?sort=date&amp;page=417">last</a><a href="?sort=date&amp;page=3">3</a>"#;
        assert_eq!(last_page("https://b.example/list/?sort=date&price_min=1&page={n}", "https://b.example", query), Some(417));
        assert_eq!(last_page("https://b.example/list/?page={n}", "https://b.example", "no pager"), None);
    }

    #[test]
    fn the_reversed_sites_are_the_two_that_carry_no_sort_parameter() {
        assert!(crawls_reverse("IMHentai"));
        assert!(crawls_reverse("NukiBooks"));
        assert!(!crawls_reverse("HentaiOMG"));
        assert!(!crawls_reverse("HentaiCore"));
        assert!(!crawls_reverse("DLsite"));
        assert!(!crawls_reverse("Listed"));
        assert!(!crawls_reverse(""));
    }

    #[test]
    fn the_last_page_is_read_from_the_pagination_links_of_the_reversed_sites() {
        // IMHentai: absolute protocol-relative links to its own pages
        let imhentai = r#"<a href="//imhentai.xxx/?page=1">1</a><a href="//imhentai.xxx/?page=68225">prev</a><a href="//imhentai.xxx/?page=68226">last</a>"#;
        assert_eq!(last_page("https://imhentai.xxx/?page={n}", "https://imhentai.xxx", imhentai), Some(68_226));
        // NukiBooks: relative links of each category page
        let nukibooks = r#"<a href="/categories/1?page=7400">prev</a><a href="/categories/1?page=7401">last</a>"#;
        assert_eq!(last_page("https://nukibooks.com/categories/1?page={n}", "https://nukibooks.com", nukibooks), Some(7_401));
    }

    /// A reversed Pages site: every page answers with the pagination link of its last page in the format IMHentai uses.
    async fn reverse_pages_server(pages: usize) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = Router::new().route("/", get(move || async move {
            format!(r#"<html><body><a href="//imhentai.xxx/?page={pages}">{pages}</a></body></html>"#)
        }));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        port
    }

    /// The cursor values a reversed walk emits for one shard, from the empty first cursor until the walk ends.
    async fn descending_cursors(crawler: &Crawler, index: usize, source: &Source, shard: (u64, u64)) -> Vec<String> {
        let mut cursors = Vec::new();
        let mut cursor = String::new();

        for _ in 0..200 {
            let step = crawler.step(index, source, &cursor, shard, (None, None)).await.unwrap();
            match step.next {
                Some(next) => { cursors.push(next.clone()); cursor = next; }
                None => return cursors,
            }
        }

        panic!("the reversed walk did not end within 200 steps");
    }

    #[tokio::test]
    async fn the_reversed_pages_walk_goes_down_from_the_last_page_in_every_shard() {
        let port = reverse_pages_server(50).await;
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let search = SearchConfig { min_delay_ms: 0, ..SearchConfig::default() };
        let engine = Engine::with_sites(vec![Site::new(def("IMHentai", port))], &search, store.clone(), crate::testing::romanizer_arc());
        let source = Source::Pages(format!("http://127.0.0.1:{port}/?page={{n}}"));
        let crawler = Crawler::with_sources(engine, CrawlConfig::default(), vec![("IMHentai".to_string(), source.clone())]).unwrap();
        let (index, _) = crawler.sources[0].clone();

        // machine 1 of stride 3 starts one page in from the far end and goes down by three until it clamps at page one
        let mut expected = Vec::new();
        let mut n: i64 = 49;
        loop { expected.push(n.to_string()); if n == 1 { break } n = n.saturating_sub(3).max(1); }
        assert_eq!(descending_cursors(&crawler, index, &source, (1, 3)).await, expected);

        // machine 0 of stride 1 walks every page down to page one, which is read last
        let whole = descending_cursors(&crawler, index, &source, (0, 1)).await;
        assert_eq!(whole.len(), 50);
        assert_eq!(whole.first().unwrap(), "50");
        assert_eq!(whole.last().unwrap(), "1");

        // the three shards of stride 3 together reach every page of the list
        let mut covered = std::collections::BTreeSet::new();
        covered.insert(1u64); // the discovery step of every walk reads page one
        for shard in [(0, 3), (1, 3), (2, 3)] {
            covered.extend(descending_cursors(&crawler, index, &source, shard).await.iter().filter_map(|c| c.parse::<u64>().ok()));
        }
        assert_eq!(covered.into_iter().collect::<Vec<_>>(), (1..=50).collect::<Vec<_>>());
    }

    /// A reversed Lists site: every category answers with its own pagination links in the format NukiBooks uses (relative to the origin).
    async fn reverse_lists_server(totals: Vec<usize>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let totals = Arc::new(totals);
        let router = Router::new().route("/categories/{c}", get(move |UrlPath(c): UrlPath<usize>| {
            let totals = totals.clone();
            async move {
                let total = c.checked_sub(1).and_then(|i| totals.get(i)).copied().unwrap_or(1);
                format!(r#"<html><body><a href="/categories/{c}?page={total}">{total}</a></body></html>"#)
            }
        }));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        port
    }

    #[tokio::test]
    async fn the_reversed_lists_walk_descends_each_category_before_the_next_one() {
        let port = reverse_lists_server(vec![7, 4]).await;
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let search = SearchConfig { min_delay_ms: 0, ..SearchConfig::default() };
        let engine = Engine::with_sites(vec![Site::new(def("NukiBooks", port))], &search, store.clone(), crate::testing::romanizer_arc());
        let source = Source::Lists(vec![format!("http://127.0.0.1:{port}/categories/1?page={{n}}"), format!("http://127.0.0.1:{port}/categories/2?page={{n}}")]);
        let crawler = Crawler::with_sources(engine, CrawlConfig::default(), vec![("NukiBooks".to_string(), source.clone())]).unwrap();
        let (index, _) = crawler.sources[0].clone();

        // category 1 is discovered at its seven pages and descended by two to page one; only then does the sentinel "1:0" open category 2,
        // which discovers its own four pages and descends them the same way before the walk ends
        assert_eq!(descending_cursors(&crawler, index, &source, (0, 2)).await, ["0:7", "0:5", "0:3", "0:1", "1:0", "1:4", "1:2", "1:1"]);
    }

    #[tokio::test]
    async fn a_walk_that_stops_goes_on_where_it_stopped() {
        let (port, hits) = server(2, 3).await;
        let (crawler, store) = crawler(port, CrawlConfig::default()).await;
        let (index, source) = crawler.sources[0].clone();

        // what the first walk had saved before the server stopped: page 1 is read, the cursor is at page 2
        let page = crawler.step(index, &source, "", (0, 1), (None, None)).await.unwrap();
        let works = crawler.engine.works_of(page.links).await.unwrap();
        store.save_crawled("Listed", 1, &works, Some((page.next.as_deref().unwrap(), false))).await.unwrap();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let rest = crawler.walk(index, &source).await.unwrap();
        assert_eq!(rest, Walk { pages: 4, new: 4, finished: true });
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 5, "page 1 is read again (it is known: one request), then pages 2, 3 and the empty 4");
        assert_eq!(store.counts().await.unwrap().1, 6);
    }

    #[tokio::test]
    async fn after_a_pause_the_next_walk_goes_back_to_the_first_known_page() {
        let (port, hits) = server(2, 5).await;
        let (crawler, store) = crawler(port, CrawlConfig::default()).await;
        let (index, source) = crawler.sources[0].clone();

        // the list was read to its end a while ago, when it was only page 4 and 5 (the works of pages 1 to 3 came after)
        for n in [4, 5] {
            let page = crawler.step(index, &source, &n.to_string(), (0, 1), (None, None)).await.unwrap();
            let works = crawler.engine.works_of(page.links).await.unwrap();
            store.save_crawled("Listed", 1, &works, Some(("", true))).await.unwrap();
        }
        hits.store(0, std::sync::atomic::Ordering::SeqCst);

        let walk = crawler.walk(index, &source).await.unwrap();
        assert_eq!(walk, Walk { pages: 4, new: 6, finished: false }, "pages 1 to 3 are new, page 4 is known");
        assert_eq!(store.counts().await.unwrap().1, 10);

        // the safety limit stops it early, and the next walk goes on from the newest page again
        let limited = CrawlConfig { refresh_pages: 2, ..CrawlConfig::default() };
        let (crawler, store) = self::crawler(port, limited).await;
        let page = crawler.step(index, &source, "5", (0, 1), (None, None)).await.unwrap();
        let works = crawler.engine.works_of(page.links).await.unwrap();
        store.save_crawled("Listed", 1, &works, Some(("", true))).await.unwrap();
        assert_eq!(crawler.walk(index, &source).await.unwrap().pages, 2);
    }

    #[tokio::test]
    async fn a_first_walk_that_is_taken_up_again_first_reads_the_newest_pages_up_to_a_known_one() {
        let (port, hits) = server(2, 5).await;
        let (crawler, store) = crawler(port, CrawlConfig::default()).await;
        let (index, source) = crawler.sources[0].clone();

        // pages 2 and 3 were read, the cursor is at 4; page 1 is what came to the list while the walk was stopped
        for n in [2, 3] {
            let page = crawler.step(index, &source, &n.to_string(), (0, 1), (None, None)).await.unwrap();
            let works = crawler.engine.works_of(page.links).await.unwrap();
            store.save_crawled("Listed", 1, &works, Some(("4", false))).await.unwrap();
        }
        hits.store(0, std::sync::atomic::Ordering::SeqCst);

        let walk = crawler.walk(index, &source).await.unwrap();

        assert_eq!(walk, Walk { pages: 5, new: 6, finished: true }, "page 1 and the known page 2, then pages 4, 5 and the empty 6");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 5);
        assert_eq!(store.counts().await.unwrap().1, 10);
        assert!(store.crawl_state("Listed").await.unwrap().unwrap().done);
    }

    #[tokio::test]
    async fn a_shard_reads_every_nth_page() {
        let (port, hits) = server(2, 4).await;
        let (crawler, store) = crawler(port, CrawlConfig { shard: "1/2".to_string(), ..CrawlConfig::default() }).await;
        let (index, source) = crawler.sources[0].clone();

        let walk = crawler.walk(index, &source).await.unwrap();

        // pages 2 and 4, then page 6 is empty
        assert_eq!(walk, Walk { pages: 3, new: 4, finished: true });
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(store.counts().await.unwrap().1, 4);
    }

    #[tokio::test]
    async fn the_works_a_crawl_saved_can_be_searched_by_the_index() {
        let (port, _) = server(2, 1).await;
        let (crawler, store) = crawler(port, CrawlConfig::default()).await;
        let (index, source) = crawler.sources[0].clone();

        crawler.walk(index, &source).await.unwrap();

        let found = store.candidates_owned(&["worknumber100"]).await.unwrap();
        assert_eq!(found.iter().map(|work| work.path.as_str()).collect::<Vec<_>>(), ["/work/100"]);
    }

    #[tokio::test]
    async fn a_site_that_is_not_in_the_list_is_an_error() {
        let (port, _) = server(1, 1).await;
        let store = Arc::new(SearchStore::in_memory().await.unwrap());
        let engine = Engine::with_sites(vec![Site::new(def("Listed", port))], &SearchConfig::default(), store, crate::testing::romanizer_arc());
        let config = CrawlConfig { sites: vec!["Nowhere".to_string()], ..CrawlConfig::default() };

        let error = Crawler::with_sources(engine, config, vec![("Listed".to_string(), Source::Hitomi)]).err().unwrap();
        assert!(error.to_string().contains("Nowhere"), "{error}");
    }

    #[test]
    fn rebase_source_moves_crawl_urls_to_the_overridden_origin() {
        let overrides = std::collections::BTreeMap::from([
            ("momon:GA".to_string(), "https://momon-ga.example".to_string()),
            ("JComic".to_string(), "https://jcomic.example".to_string()),
            ("RokuHentai".to_string(), "https://rokuhentai.example".to_string()),
        ]);
        let sites = crate::sites::all_with_origins(&overrides).unwrap();
        let site = |name: &str| sites.iter().find(|s| s.def.name == name).unwrap();
        let src = |name: &str| sources().into_iter().find(|(n, _)| *n == name).unwrap().1;

        match rebase_source(src("momon:GA"), site("momon:GA")) {
            Source::WordPress(url) => assert!(url.starts_with("https://momon-ga.example/wp-json/wp/v2/posts?"), "{url}"),
            other => panic!("unexpected {other:?}"),
        }
        match rebase_source(src("JComic"), site("JComic")) {
            Source::Lists(urls) => assert!(urls.iter().all(|u| u.starts_with("https://jcomic.example/cat/"))),
            other => panic!("unexpected {other:?}"),
        }
        match rebase_source(src("RokuHentai"), site("RokuHentai")) {
            Source::Cards(url) => assert_eq!(url, "https://rokuhentai.example/_search?sort=recent"),
            other => panic!("unexpected {other:?}"),
        }
    }
}
