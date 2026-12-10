//! The websites the search engine searches: the same list as `okazuri_bot/src/websites.ts`.
//!
//! Every site has a search of its own. The engine asks it for the query and reads the links on the
//! page it answers with: a link is a result when it matches the site's `pattern` (the one
//! `websites.ts` uses to recognize a work's page). So a site needs only a search URL here.
//!
//! What is kept of a result is what the list page says: the title as the page writes it, and the
//! path of the work's page (no scheme or domain). No image, and no address of an image.
//!
//! Not every site can be searched with a plain HTTP request. `Support` says why, and the engine
//! leaves those sites out (the ones behind a Cloudflare challenge are read when `[cloudflare]` is on, `cloudflare.rs`).

use crate::query::has_japanese;
use crate::utils::Result;
use regex::{Regex, RegexBuilder};
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;
use url::Url;

/// Whether the site can be searched by a plain HTTP request (checked in 2026-10 from a home IP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    /// Answers the search with a page whose links are the results.
    Ready,
    /// Answers with a Cloudflare challenge ("Just a moment..."), which needs a browser.
    Cloudflare,
    /// The search needs an account: it is a POST with a token, or the site answers a guest with its own error page.
    Account,
    /// The site is closed, or does not answer.
    Closed,
}

impl Support {
    pub fn as_str(self) -> &'static str {
        match self {
            Support::Ready => "ready",
            Support::Cloudflare => "cloudflare",
            Support::Account => "account",
            Support::Closed => "closed",
        }
    }
}

/// How the address of a result is tidied up, so that one work has one address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clean {
    /// Only the `#fragment` is cut off.
    Plain,
    /// `?locale=ja_JP` is removed (DLsite).
    DeleteLocale,
    /// `/view/123/1/` is the reader of `/gallery/123/` (IMHentai).
    ViewToGallery,
    /// `/eps/name/3` is a chapter of `/page/name` (JComic).
    EpsToPage,
    /// `/id/0` is the reader of the work `/id` (RokuHentai).
    ReaderToDetails,
}

/// What the search of a site answers with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// A page of HTML.
    Html,
    /// JSON with the cards of the results, as HTML, in the array of this key (RokuHentai: the page is drawn
    /// by JavaScript from this answer).
    JsonCards(&'static str),
    /// No page: the answer is read from the index files of the site (`hitomi.rs`).
    Hitomi,
}

/// Where the list page of a site keeps the title of a work. A link whose card has the price, the number of
/// pages or the date in its text would give those with the title; this reads only the title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Title {
    /// The text of the link (the title attribute, or the alt of its image, when it has no text).
    Text,
    /// The alt of the image of the link.
    ImgAlt,
    /// The text of the first element of this tag in the link.
    Tag(&'static str),
    /// The text of the first element in the link that has this class.
    Class(&'static str),
    /// The text of a link marked rel="bookmark" (the others, such as "Read More", say nothing).
    Bookmark,
}

/// The sites whose title is not the text of the link.
const TITLES: &[(&str, Title)] = &[
    ("FANZA", Title::Class("line-clamp-2 m-boxListBookProduct2Tmb__ttl")),
    ("momon:GA", Title::ImgAlt),
    ("Nya:Hentai", Title::Tag("span")),
    ("JComic", Title::Class("comic-title")),
    ("R18Best", Title::Bookmark),
    ("RokuHentai", Title::Class("site-manga-card__title--primary")),
];

pub struct SiteDef {
    pub name: &'static str,
    /// A site that sells the work, not one that copies it.
    pub legal: bool,
    /// The scheme and domain of the pages of works. Only the path is saved; this puts the address back.
    pub origin: &'static str,
    /// The parameters of the query string that name the work (同人の森: `uuid`). The others are dropped.
    pub keep_query: &'static [&'static str],
    /// The address of a work's page (`websites.ts`), tested against every link of the search page.
    pub pattern: &'static str,
    /// A second test for sites whose `pattern` is wider than the results (FANZA's is every page).
    pub filter: Option<&'static str>,
    /// The search page. `{q}` is the query, percent-encoded; `{q+}` writes a space as `+`; `{p}` and `{p+}` are those with the query
    /// in double quotes, unless it has Japanese in it.
    pub search: Option<&'static str>,
    /// Cookies that get past an age check.
    pub cookie: Option<&'static str>,
    pub clean: Clean,
    pub format: Format,
    /// The shortest time between two requests to this site, when it is longer than `[search] min_delay_ms` (a site that
    /// answers 429 to a rush).
    pub delay_ms: u64,
    /// The search finds works by their Japanese title: a query in Japanese is asked as it is (and in romaji as
    /// well). A site that does not (checked with 快楽天 in 2026-10) is only asked the romaji.
    pub japanese: bool,
    /// The search needs `×` as it is written (DLsite, FANZA); the other sites are asked `x`.
    pub keep_times: bool,
    pub support: Support,
    pub note: &'static str,
    /// Cloudflare challenges a browser that is not one (HentaiName, checked 2026-11-26) but lets a plain client through: the pages
    /// are asked with the User-Agent of this program and without the headers of a browser.
    pub plain_agent: bool,
    /// The list of the site, read in the order of the ids of its posts (WordPress, `orderby=id`), is the whole of what is published (checked 2026-11-26 for momon:GA):
    /// a saved work whose id lies among the ids a read of the list gave, and is not one of them, is gone (`Store::mark_absent`), and the works that no read of the whole list
    /// met are gone too (`Store::sweep_unseen`).
    pub absent_is_gone: bool,
}

const AGE: &str = "adultchecked=1; age_check_done=1; nw=1; ckcy=1; is_intarnal=true";

const fn site(
    name: &'static str,
    legal: bool,
    origin: &'static str,
    pattern: &'static str,
    search: Option<&'static str>,
    support: Support,
    note: &'static str,
) -> SiteDef {
    SiteDef {
        name,
        legal,
        origin,
        keep_query: &[],
        pattern,
        filter: None,
        search,
        cookie: Some(AGE),
        clean: Clean::Plain,
        format: Format::Html,
        delay_ms: 0,
        japanese: true,
        keep_times: false,
        support,
        note,
        plain_agent: false,
        absent_is_gone: false,
    }
}

pub const SITES: &[SiteDef] = &[
    SiteDef {
        clean: Clean::DeleteLocale,
        keep_times: true,
        ..site(
            "DLsite",
            true,
            "https://www.dlsite.com",
            r"^https://(?:[A-Za-z]+\.)?dlsite\.com/[a-z\-]+/work/=/product_id/(?:RJ|BJ)\d+\.html.*",
            Some("https://www.dlsite.com/books/fsr/=/language/jp/sex_category[0]/male/keyword/{p+}/ana_flg/all/order/release_d/options_and_or/and/per_page/30"),
            Support::Ready,
            "",
        )
    },
    SiteDef {
        filter: Some(r"^https://book\.dmm\.co\.jp/product/[^/?]+/[^/?]+/?(?:\?|$)"),
        keep_times: true,
        ..site(
            "FANZA",
            true,
            "https://book.dmm.co.jp",
            r"^https://(?:[a-z]+\.)?dmm\.co\.jp/[a-z]+/[^/]+/.+",
            Some("https://www.dmm.co.jp/search/=/searchstr={p}/"),
            Support::Ready,
            "the pattern matches every page of the site, so only product pages of the book store count",
        )
    },
    SiteDef {
        format: Format::Hitomi,
        // the index files are on a static host: a short wait between two of them is enough (a query is some 20 requests)
        delay_ms: 150,
        ..site(
            "Hitomi.La",
            false,
            "https://hitomi.la",
            r"^https://hitomi\.la/[a-z]+/.+",
            // the page of the site that has the search box; this program does not ask it (`hitomi.rs`)
            Some("https://hitomi.la/search.html?{q}"),
            Support::Ready,
            "no search page: the words of the query are looked up in the index files that the site's JavaScript reads (SHA-256 of a word, a B-tree, Range requests), the ids are intersected and the title of each gallery is read. The words of Japanese titles and of English titles are in the same index, so a query in Japanese finds the English titles too; the work is kept with both titles",
        )
    },
    site(
        "Anime-Sharing",
        false,
        "https://www.anime-sharing.com",
        r"^https://www\.anime-sharing\.com/threads/.+",
        None,
        Support::Account,
        "analysed (2026-10): the search is a POST with a token (XenForo), and the site answers a guest with its own 503 page, so it cannot be searched without logging in",
    ),
    SiteDef {
        clean: Clean::ViewToGallery,
        ..site(
            "IMHentai",
            false,
            "https://imhentai.xxx",
            r"^https://imhentai\.xxx/[a-z]+/\d+.*",
            Some("https://imhentai.xxx/search/?key={q}"),
            Support::Cloudflare,
            "",
        )
    },
    SiteDef {
        absent_is_gone: true,
        ..site(
            "momon:GA",
            false,
            "https://momon-ga.la",
            r"^https://momon-ga\.(?:com|la)/(?:fanzine|magazine)/mo\d+.*",
            Some("https://momon-ga.la/?s={q}"),
            Support::Ready,
            "moved from momon-ga.com to momon-ga.la; both addresses are accepted",
        )
    },
    site(
        "Nya:Hentai",
        false,
        "https://nyahentai.one",
        r"^https://nyahentai\.(?:re|one)/(?:fanzine|magazine)/re\d+.*",
        Some("https://nyahentai.one/?s={q}"),
        Support::Ready,
        "moved from nyahentai.re to nyahentai.one; both addresses are accepted",
    ),
    SiteDef {
        keep_query: &["uuid"],
        ..site(
            "同人の森",
            false,
            "https://doujinnomori.com",
            r"^https://doujinnomori\.com/comics/detail/?\?uuid=[a-z\d\-]+.*",
            Some("https://doujinnomori.com/comics/free-search?keyword={q}"),
            Support::Ready,
            "",
        )
    },
    SiteDef {
        clean: Clean::EpsToPage,
        ..site(
            "JComic",
            false,
            "https://jcomic.net",
            r"^https://jcomic\.net/(?:page|eps)/[^/]+.*",
            Some("https://jcomic.net/search/{q}"),
            Support::Ready,
            "",
        )
    },
    SiteDef {
        delay_ms: 5000,
        ..site(
            "R18Best",
            false,
            "https://r18.best",
            r"^https://r18\.best/\d+.*",
            Some("https://r18.best/?s={q}"),
            Support::Ready,
            "answers 429 to requests less than a few seconds apart",
        )
    },
    site(
        "HentaiOMG",
        false,
        "https://hentaiomg.com",
        r"^https://hentaiomg\.com/[^\s]+",
        Some("https://hentaiomg.com/?s={q}"),
        Support::Cloudflare,
        "",
    ),
    site(
        "HentaiCore",
        false,
        "https://www.hentaicore.net",
        r"^https://www\.hentaicore\.net/[a-z]+/\d+.*",
        Some("https://www.hentaicore.net/?s={q}"),
        Support::Cloudflare,
        "",
    ),
    site(
        "Sukebei",
        false,
        "https://sukebei.nyaa.si",
        r"^https://sukebei\.nyaa\.si/view/(?:\d+|[a-zA-Z0-9]+).*",
        Some("https://sukebei.nyaa.si/?f=0&c=0_0&q={q}"),
        Support::Ready,
        "",
    ),
    site(
        "NijiGazo",
        false,
        "https://niji-gazo.com",
        r"^https://niji-gazo\.com/view/\d+.*",
        None,
        Support::Cloudflare,
        "",
    ),
    SiteDef {
        clean: Clean::ReaderToDetails,
        format: Format::JsonCards("manga-cards"),
        ..site(
            "RokuHentai",
            false,
            "https://rokuhentai.com",
            r"^https://rokuhentai\.com/[a-z0-9]+(?:/\d+)?/?$",
            Some("https://rokuhentai.com/_search?q={q}"),
            Support::Ready,
            "the page is drawn by JavaScript from a JSON answer of the same search URL, which holds the cards as HTML; the pages of works are /id (details) and /id/0 (reader)",
        )
    },
    site(
        "HentaiEnvy",
        false,
        "https://hentaienvy.com",
        r"^https://hentaienvy\.com/[a-z]+/\d+.*",
        Some("https://hentaienvy.com/search/?key={q}"),
        Support::Ready,
        "",
    ),
    SiteDef {
        japanese: false,
        ..site(
            "HentaiEra",
            false,
            "https://hentaiera.com",
            r"^https://hentaiera\.com/[a-z]+/\d+.*",
            Some("https://hentaiera.com/search/?key={q}"),
            Support::Ready,
            "answers 快楽天 with nothing; the romaji finds the works",
        )
    },
    site("MasDr", false, "https://mas-dr.com", r"^https://mas-dr\.com/[a-z]+/\d+.*", None, Support::Closed, "does not answer"),
    site("JMwu", false, "https://m.jmwu.vip", r"^https://m\.jmwu\.vip/[a-z]+/\d+.*", None, Support::Closed, "HTTP 522"),
    site(
        "NukiBooks",
        false,
        "https://nukibooks.com",
        r"^https://nukibooks\.com/[a-z]+/\d+.*",
        Some("https://nukibooks.com/?s={q}"),
        Support::Cloudflare,
        "",
    ),
    SiteDef {
        delay_ms: 29_000,
        ..site(
            "177Picyy",
            false,
            "http://www.177picyy.com",
            r"^http://www\.177picyy\.com/[a-z]+/\d+.*",
            Some("http://www.177picyy.com/?s={q}"),
            Support::Ready,
            "answers 429 (Retry-After a few seconds) to requests less than 29 seconds apart (measured 2026-11-22: 28 s fails on the third request, 29 s passes), so it is asked that slowly",
        )
    },
    site("BatoTo", false, "https://bato.to", r"^https://bato\.to/[a-z]+/\d+.*", None, Support::Closed, "the site is closed"),
    site(
        "Wnacg",
        false,
        "https://www.wnacg.com",
        r"^https://www\.wnacg\.com/(?:[a-z]+/\d+|photos-index-aid-\d+\.html).*",
        Some("https://www.wnacg.com/search/?q={q}&f=_all&s=create_time_DESC&syn=yes"),
        Support::Ready,
        "the pages of albums are /photos-index-aid-N.html",
    ),
    SiteDef {
        plain_agent: true,
        ..site(
            "HentaiName",
            false,
            "https://www.hentai.name",
            r"^https://www\.hentai\.name/g/\d+/?$",
            Some("https://www.hentai.name/search/{q}/"),
            Support::Ready,
            "Cloudflare challenges a browser's User-Agent here, not a plain client",
        )
    },
    site(
        "HentaiDesi",
        false,
        "http://jp.hentai.desi",
        r"^http://jp\.hentai\.desi/[a-z]+/\d+.*",
        None,
        Support::Closed,
        "does not answer",
    ),
    site(
        "AsmHentai",
        false,
        "https://asmhentai.com",
        r"^https://asmhentai\.com/[a-z]+/\d+.*",
        Some("https://asmhentai.com/search/?q={q}"),
        Support::Ready,
        "",
    ),
    site(
        "HentaiPaw",
        false,
        "https://hentaipaw.com",
        r"^https://hentaipaw\.com/[a-z]+/\d+.*",
        None,
        Support::Cloudflare,
        "",
    ),
    SiteDef {
        japanese: false,
        ..site(
            "EHentai",
            false,
            "https://e-hentai.org",
            r"^https://e-hentai\.org/[a-z]+/\d+.*",
            Some("https://e-hentai.org/?f_search={q}"),
            Support::Ready,
            "answers 快楽天 with nothing; the romaji finds the works",
        )
    },
];

/// A site with its patterns compiled.
pub struct Site {
    pub def: &'static SiteDef,
    origin: String,
    search: Option<String>,
    pattern: Regex,
    filter: Option<Regex>,
    title: Title,
}

/// A result of a list page: all that is kept of it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Link {
    /// The path of the work's page, without the scheme and the domain (`/fanzine/mo4102658/`), and with
    /// the parameters of the query string that name the work.
    pub path: String,
    /// The title as the list page writes it.
    pub title: String,
    /// What else the list page shows of the work (tags, uploader, posted date); empty when the site shows none.
    pub extra: Extra,
}

/// What a list page shows of a work besides its title. Every part is optional: a site shows what it shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Extra {
    /// The tags, flat: the namespace of E-Hentai (`female:`) is dropped, the category (`Cosplay`) is a tag, the hashtags of other sites are tags.
    pub tags: Vec<Tag>,
    /// The account that posted the work (not its author: the artist and the circle are tags).
    pub uploader: Option<Account>,
    /// When the work was posted, in seconds since the epoch (UTC).
    pub posted_at: Option<i64>,
    /// The romaji of the tags and then of the name of the account (one line each, in this order), made with the title: what a query is matched with.
    pub romaji: Vec<String>,
    /// The id the site gives the post (WordPress): the ids of the posts of a list read in the order of the ids say which saved works are not listed any more.
    /// It is not part of `is_empty`: a page that shows nothing else is still a page without extras.
    #[serde(default)]
    pub site_id: Option<i64>,
}

/// What a tag is (`tags.kind`): the score of a match depends on it (`store.rs`, `KIND_BOOST`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum TagKind {
    #[default]
    Tag = 0,
    /// The artist, the author.
    Author = 1,
    /// The circle, the group.
    Circle = 2,
    /// A tag the site shows as weak (E-Hentai's dotted tags: few votes).
    Weak = 3,
}

impl TagKind {
    pub fn code(self) -> i64 {
        self as i64
    }

    /// The kind of a code (`tags.kind`); a code that is not known is a plain tag.
    pub fn from_code(code: i64) -> Self {
        match code {
            1 => Self::Author,
            2 => Self::Circle,
            3 => Self::Weak,
            _ => Self::Tag,
        }
    }
}

/// A tag of a work: its name (flat, lower case) and what it is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct Tag {
    pub name: String,
    pub kind: TagKind,
}

impl Tag {
    pub fn new(name: impl Into<String>, kind: TagKind) -> Self {
        Self { name: name.into(), kind }
    }
}

/// An account of a site (`entity/uploader.rs`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Account {
    /// The id on the site.
    pub id: String,
    pub name: String,
}

impl Extra {
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.uploader.is_none() && self.posted_at.is_none()
    }

    /// The texts that are romanized: the tags, then the name of the account.
    pub fn texts(&self) -> Vec<String> {
        self.tags.iter().map(|tag| tag.name.clone()).chain(self.uploader.iter().map(|account| account.name.clone())).collect()
    }
}

/// Seconds since the epoch of a date and a time (UTC, the civil calendar).
pub fn epoch(year: i64, month: i64, day: i64, hour: i64, minute: i64) -> i64 {
    let (y, m) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;

    days * 86400 + hour * 3600 + minute * 60
}

/// The works of a DLsite list page, by product id: the circle (maker, a tag), the kind (CG・イラスト) and the age mark
/// (全年齢) as tags. The list shows no date.
fn dlsite_extras(html: &str) -> HashMap<String, Extra> {
    static MAKER: OnceLock<Regex> = OnceLock::new();
    static KIND: OnceLock<Regex> = OnceLock::new();
    static MARK: OnceLock<Regex> = OnceLock::new();
    let maker = MAKER.get_or_init(|| Regex::new(r#"(?s)class="maker_name">\s*<a href="[^"]*/maker_id/([A-Z0-9]+)\.html">([^<]+)</a>"#).unwrap());
    let kind = KIND.get_or_init(|| Regex::new(r#"(?s)class="work_category[^"]*">\s*<a [^>]*>([^<]+)</a>"#).unwrap());
    let mark = MARK.get_or_init(|| Regex::new(r#"<span class="icon_[A-Za-z]+" title="([^"]+)""#).unwrap());
    let mut found = HashMap::new();

    for item in html.split("data-list_item_product_id=\"").skip(1) {
        let Some(id) = item.split('"').next().filter(|id| !id.is_empty()) else { continue };
        let mut extra = Extra::default();

        if let Some(c) = kind.captures(item) {
            extra.tags.push(Tag::new(decode(c[1].trim()), TagKind::Tag));
        }
        for c in mark.captures_iter(item) {
            let tag = Tag::new(decode(c[1].trim()), TagKind::Tag);
            if !tag.name.is_empty() && !extra.tags.contains(&tag) {
                extra.tags.push(tag);
            }
        }
        if let Some(c) = maker.captures(item) {
            // the maker is the circle (or the artist), not the one who posted the work: it is a tag, and DLsite has no uploader
            extra.tags.push(Tag::new(decode(c[2].trim()), TagKind::Circle));
        }
        if !extra.is_empty() {
            found.insert(id.to_string(), extra);
        }
    }

    found
}

/// The works of a HentaiEnvy list page, by gallery id: the category (`Artist CG`) as a tag and the time.
/// The attributes of a card of AsmHentai and HentaiEra that hold ids of the site, and what the ids are: (attribute, listing path, word of the page of one).
/// The ids are numbers of the site; their names are not on the list page (see `Crawler::name_cards`).
pub const CARD_ATTRIBUTES: [(&str, &str, &str, TagKind); 5] = [
    ("tags", "/tags/", "tag", TagKind::Tag),
    ("artists", "/artists/", "artist", TagKind::Author),
    ("groups", "/groups/", "group", TagKind::Circle),
    ("characters", "/characters/", "character", TagKind::Tag),
    ("parodies", "/parodies/", "parody", TagKind::Tag),
];

/// The cards of a list page of AsmHentai or HentaiEra: the gallery, and the ids the card carries by attribute (`data-tags="29 39"`).
pub fn card_ids(html: &str) -> Vec<(String, Vec<(&'static str, u64)>)> {
    static CARD: OnceLock<Regex> = OnceLock::new();
    static GALLERY: OnceLock<Regex> = OnceLock::new();
    static ATTRIBUTE: OnceLock<Regex> = OnceLock::new();
    let card = CARD.get_or_init(|| Regex::new(r#"<div class="(?:preview_item|thumb)"([^>]*)>"#).unwrap());
    let gallery = GALLERY.get_or_init(|| Regex::new(r#"href="/(?:g|gallery)/(\d+)/""#).unwrap());
    let attribute = ATTRIBUTE.get_or_init(|| Regex::new(r#"data-(tags|artists|groups|characters|parodies)="([^"]*)""#).unwrap());
    let starts: Vec<_> = card.captures_iter(html).map(|c| (c.get(0).unwrap().start(), c.get(0).unwrap().end(), c[1].to_string())).collect();
    let mut found = Vec::new();

    for (n, (_, end, attributes)) in starts.iter().enumerate() {
        let stop = starts.get(n + 1).map_or(html.len(), |next| next.0);
        let Some(id) = gallery.captures(&html[*end..stop]).map(|c| c[1].to_string()) else { continue };
        let mut ids = Vec::new();

        for c in attribute.captures_iter(attributes) {
            let Some((name, ..)) = CARD_ATTRIBUTES.iter().find(|(name, ..)| *name == &c[1]) else { continue };
            ids.extend(c[2].split_whitespace().filter_map(|number| number.parse::<u64>().ok()).map(|number| (*name, number)));
        }
        found.push((id, ids));
    }

    found
}

/// The pages of a listing of AsmHentai or HentaiEra (`/tags/?page=2`): the slugs of what it lists, in the order of the page, of the kind `word` (`tag`).
pub fn listed_slugs(html: &str, word: &str) -> Vec<String> {
    let link = Regex::new(&format!(r#"href="/{}/([^/"?]+)/""#, regex::escape(word))).unwrap();
    let mut slugs: Vec<String> = Vec::new();

    for c in link.captures_iter(html) {
        let slug = c[1].to_string();
        if slug != "popular" && !slugs.contains(&slug) {
            slugs.push(slug);
        }
    }

    slugs
}

/// The cards of a list page of JComic: the author (`/author/…`) and the categories (`/cat/…`) of each, by the address of the work (`/page/<name>`, as the page writes it).
fn jcomic_extras(html: &str) -> HashMap<String, Extra> {
    static LINK: OnceLock<Regex> = OnceLock::new();
    static AUTHOR: OnceLock<Regex> = OnceLock::new();
    static CATEGORY: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| Regex::new(r#"<a [^>]*href="/(?:page|eps)/([^"]*)""#).unwrap());
    let author = AUTHOR.get_or_init(|| Regex::new(r#"href="/author/([^"]*)""#).unwrap());
    let category = CATEGORY.get_or_init(|| Regex::new(r#"href="/cat/([^"]*)""#).unwrap());
    let mut found = HashMap::new();
    let cards: Vec<_> = link.captures_iter(html).map(|c| (c.get(0).unwrap().end(), c[1].to_string())).collect();

    for (n, (start, path)) in cards.iter().enumerate() {
        let stop = cards.get(n + 1).map_or(html.len(), |next| next.0);
        let card = &html[*start..stop];
        let mut extra = Extra::default();

        for c in author.captures_iter(card) {
            // an author may be `name (circle)`: the whole text is the tag
            extra.tags.push(Tag::new(decode(c[1].trim()).to_lowercase(), TagKind::Author));
        }
        for c in category.captures_iter(card) {
            extra.tags.push(Tag::new(decode(c[1].trim()).to_lowercase(), TagKind::Tag));
        }
        // the address as the link of the work has it (the characters of the name percent-encoded)
        let encoded = Url::parse(&format!("https://jcomic.net/page/{}", decode(path))).ok().and_then(|url| url.path().strip_prefix("/page/").map(str::to_string));
        if let (Some(encoded), false) = (encoded, extra.is_empty()) {
            found.insert(encoded, extra);
        }
    }

    found
}

fn hentaienvy_extras(html: &str) -> HashMap<String, Extra> {
    static ID: OnceLock<Regex> = OnceLock::new();
    static CATEGORY: OnceLock<Regex> = OnceLock::new();
    static TIME: OnceLock<Regex> = OnceLock::new();
    let id = ID.get_or_init(|| Regex::new(r#"href="/gallery/(\d+)/""#).unwrap());
    let category = CATEGORY.get_or_init(|| Regex::new(r#"hnv-gallery-card__category"[^>]*>([^<]+)</a>"#).unwrap());
    let time = TIME.get_or_init(|| Regex::new(r#"<time datetime="(\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d)"#).unwrap());
    let mut found = HashMap::new();

    for card in html.split("<article class=\"hnv-gallery-card\"").skip(1) {
        let Some(gallery) = id.captures(card).map(|c| c[1].to_string()) else { continue };
        let mut extra = Extra::default();

        if let Some(c) = category.captures(card) {
            extra.tags.push(Tag::new(decode(c[1].trim()).to_lowercase(), TagKind::Tag));
        }
        extra.posted_at = time.captures(card).and_then(|c| {
            let number = |n: usize| c[n].parse::<i64>().ok();
            Some(epoch(number(1)?, number(2)?, number(3)?, number(4)?, number(5)?))
        });
        if !extra.is_empty() {
            found.insert(gallery, extra);
        }
    }

    found
}

/// The tags of a category of Wnacg (`pic_box cate-12`): the group and the language the site's menu gives it.
fn wnacg_category(number: u32) -> &'static [&'static str] {
    match number {
        1 => &["同人誌", "漢化"],
        12 => &["同人誌", "日語"],
        16 => &["同人誌", "English"],
        5 => &["同人誌"],
        2 => &["CG畫集"],
        37 => &["AI圖集"],
        22 => &["3D漫畫"],
        3 => &["Cosplay"],
        9 => &["單行本", "漢化"],
        13 => &["單行本", "日語"],
        17 => &["單行本", "English"],
        6 => &["單行本"],
        10 => &["雜誌&短篇", "漢化"],
        14 => &["雜誌&短篇", "日語"],
        18 => &["雜誌&短篇", "English"],
        7 => &["雜誌&短篇"],
        _ => &[],
    }
}

/// The works of a Wnacg list page, by album id: the day it was created (`創建於2026-11-25`) and the category (`pic_box cate-12`, as tags).
fn wnacg_extras(html: &str) -> HashMap<String, Extra> {
    static ITEM: OnceLock<Regex> = OnceLock::new();
    static CATEGORY: OnceLock<Regex> = OnceLock::new();
    let item = ITEM.get_or_init(|| Regex::new(r#"(?s)href="/photos-index-aid-(\d+)\.html".*?創建於(\d{4})-(\d\d)-(\d\d)"#).unwrap());
    let mut found = HashMap::new();

    for c in item.captures_iter(html) {
        let number = |n: usize| c[n].parse::<i64>().ok();
        if let (Some(y), Some(m), Some(d)) = (number(2), number(3), number(4)) {
            found.entry(c[1].to_string()).or_insert_with(|| Extra { posted_at: Some(epoch(y, m, d, 0, 0)), ..Default::default() });
        }
    }

    let category = CATEGORY.get_or_init(|| Regex::new(r#"pic_box cate-(\d+)">\s*<a href="/photos-index-aid-(\d+)\.html""#).unwrap());
    for c in category.captures_iter(html) {
        let tags: Vec<Tag> = c[1].parse().map(wnacg_category).unwrap_or(&[]).iter().map(|name| Tag::new(name.to_string(), TagKind::Tag)).collect();
        if !tags.is_empty() {
            found.entry(c[2].to_string()).or_default().tags = tags;
        }
    }

    found
}

/// The works of a Sukebei list page, by id: the category (`Art - Doujinshi`, as the two tags `Art` and `Doujinshi`) and the time of the upload (`data-timestamp`).
fn sukebei_extras(html: &str) -> HashMap<String, Extra> {
    static ROW: OnceLock<Regex> = OnceLock::new();
    let row = ROW.get_or_init(|| Regex::new(r#"(?s)<a href="/\?c=[0-9_]+" title="([^"]+)">.*?href="/view/(\d+)".*?data-timestamp="(\d+)""#).unwrap());
    let mut found = HashMap::new();

    for c in row.captures_iter(html) {
        let tags = decode(c[1].trim()).split(" - ").map(|name| Tag::new(name.trim().to_string(), TagKind::Tag)).filter(|tag| !tag.name.is_empty()).collect();
        found.entry(c[2].to_string()).or_insert_with(|| Extra { tags, posted_at: c[3].parse().ok(), ..Default::default() });
    }

    found
}

/// The works of a FANZA book list page, by content id: the authors (the links of the "author" line of a card) as author tags.
fn fanza_extras(html: &str) -> HashMap<String, Extra> {
    static AUTHORS: OnceLock<Regex> = OnceLock::new();
    static LINK: OnceLock<Regex> = OnceLock::new();
    let authors = AUTHORS.get_or_init(|| Regex::new(r#"(?s)<span class="[^"]*authorTxt[^"]*">(.*?)</span>"#).unwrap());
    let link = LINK.get_or_init(|| Regex::new(r#"(?s)<a [^>]*>(.*?)</a>"#).unwrap());
    let mut found = HashMap::new();

    for item in html.split("data-content-id=\"").skip(1) {
        let Some(id) = item.split('"').next().filter(|id| !id.is_empty()) else { continue };
        let Some(line) = authors.captures(item) else { continue };
        let mut tags: Vec<Tag> = Vec::new();

        for c in link.captures_iter(&line[1]) {
            let tag = Tag::new(decode(c[1].trim()), TagKind::Author);
            if !tag.name.is_empty() && !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        if !tags.is_empty() {
            found.insert(id.to_string(), Extra { tags, ..Default::default() });
        }
    }

    found
}

/// The tags that the page of one work shows (the page of the work, not a list): what the crawl cannot get where a list has no tags. Names are lower case and flat;
/// the kind is the artist or the circle where the page says so. Empty for a site whose page is not read for tags.
pub fn detail_tags(site: &str, html: &str) -> Vec<Tag> {
    static ROKU: OnceLock<Regex> = OnceLock::new();
    static ASM: OnceLock<Regex> = OnceLock::new();
    static ASM_TAG: OnceLock<Regex> = OnceLock::new();
    static ERA: OnceLock<Regex> = OnceLock::new();
    static ERA_TAG: OnceLock<Regex> = OnceLock::new();
    static DNM: OnceLock<Regex> = OnceLock::new();
    let mut found: Vec<Tag> = Vec::new();
    let kind_of = |section: &str| match section.to_lowercase().as_str() {
        "artist" | "artists" => Some(TagKind::Author),
        "group" | "groups" | "circle" => Some(TagKind::Circle),
        // the language is the column of its own, and the kind of the file is not a tag
        "language" | "languages" | "kind" => None,
        _ => Some(TagKind::Tag),
    };

    match site {
        "RokuHentai" => {
            // `<a class="mdc-chip__text" href="...?q=male%3Aanal">male: anal </a>`
            let chip = ROKU.get_or_init(|| Regex::new(r#"mdc-chip__text"[^>]*>\s*([a-z]+):\s*([^<]+?)\s*</a>"#).unwrap());
            for c in chip.captures_iter(html) {
                if let Some(kind) = kind_of(&c[1]) {
                    found.push(Tag::new(decode(&c[2]).to_lowercase(), kind));
                }
            }
        }
        "AsmHentai" => {
            // `<h3>Tags:</h3><div class="tag_list"><a ...><span class="badge tag">stockings <span class="gallery_count">`
            let section = ASM.get_or_init(|| Regex::new(r#"(?s)<h3>([A-Za-z]+):</h3>\s*<div class="tag_list">(.*?)</div>"#).unwrap());
            let tag = ASM_TAG.get_or_init(|| Regex::new(r#"<span class="badge tag">([^<]+?)\s*<span class="gallery_count">"#).unwrap());
            for c in section.captures_iter(html) {
                if let Some(kind) = kind_of(&c[1]) {
                    found.extend(tag.captures_iter(&c[2]).map(|t| Tag::new(decode(&t[1]).trim().to_lowercase(), kind)));
                }
            }
        }
        "HentaiEra" => {
            // `<span class='tags_text'>Tags</span> <div class='info_tags'><a ...><span class='item_name'> lolicon</span>`
            let section = ERA.get_or_init(|| Regex::new(r#"(?s)<span class='tags_text'>([A-Za-z]+)</span>\s*<div class='info_tags'>(.*?)</div>"#).unwrap());
            let tag = ERA_TAG.get_or_init(|| Regex::new(r#"<span class='item_name'>([^<]+)</span>"#).unwrap());
            for c in section.captures_iter(html) {
                if let Some(kind) = kind_of(&c[1]) {
                    found.extend(tag.captures_iter(&c[2]).map(|t| Tag::new(decode(&t[1]).trim().to_lowercase(), kind)));
                }
            }
        }
        "同人の森" => {
            // `<a href="/comics/search?type=3&amp;id=199" class="tag__link ...">フルカラー</a>` (type 1 the series, 2 the character, 3 the tag)
            let tag = DNM.get_or_init(|| Regex::new(r#"href="/comics/search\?type=\d&amp;id=\d+" class="tag__link[^"]*">([^<]+)</a>"#).unwrap());
            found.extend(tag.captures_iter(html).map(|t| Tag::new(decode(&t[1]).trim().to_lowercase(), TagKind::Tag)));
        }
        _ => {}
    }

    found.retain(|tag| !tag.name.is_empty());
    found.sort();
    found.dedup();
    found
}

/// The works of a RokuHentai answer, by id: the time of a card (`Nov 24, 2026,  9:00 pm`).
fn rokuhentai_extras(html: &str) -> HashMap<String, Extra> {
    static CARD: OnceLock<Regex> = OnceLock::new();
    let card = CARD.get_or_init(|| Regex::new(r#"(?s)id="site-manga-card-([a-z0-9]+)".*?([A-Z][a-z]{2}) (\d{1,2}), (\d{4}),\s+(\d{1,2}):(\d\d) ([ap])m"#).unwrap());
    let mut found = HashMap::new();

    for c in card.captures_iter(html) {
        let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|name| *name == &c[2]).map(|m| m as i64 + 1);
        let number = |n: usize| c[n].parse::<i64>().ok();
        if let (Some(month), Some(day), Some(year), Some(hour), Some(minute)) = (month, number(3), number(4), number(5), number(6)) {
            let hour = hour % 12 + if &c[7] == "p" { 12 } else { 0 };
            found.entry(c[1].to_string()).or_insert_with(|| Extra { posted_at: Some(epoch(year, month, day, hour, minute)), ..Default::default() });
        }
    }

    found
}

/// The works of an E-Hentai list page (the extended view the crawl reads), by gallery id: the category and the tags (flat), the uploader and the
/// posted date, which the page shows for every row.
fn ehentai_extras(html: &str) -> HashMap<String, Extra> {
    static GID: OnceLock<Regex> = OnceLock::new();
    static CATEGORY: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    static UPLOADER: OnceLock<Regex> = OnceLock::new();
    static POSTED: OnceLock<Regex> = OnceLock::new();
    let gid = GID.get_or_init(|| Regex::new(r#"/g/(\d+)/"#).unwrap());
    let category = CATEGORY.get_or_init(|| Regex::new(r#"<div class="cn c[a-z]+"[^>]*>([^<]+)</div>"#).unwrap());
    let tag = TAG.get_or_init(|| Regex::new(r#"<div class="(gt[a-z]*)" title="([^"]+)""#).unwrap());
    let uploader = UPLOADER.get_or_init(|| Regex::new(r#"/uploader/([^"/]+)">([^<]+)</a>"#).unwrap());
    let posted = POSTED.get_or_init(|| Regex::new(r#"id="posted_\d+">(\d{4})-(\d\d)-(\d\d) (\d\d):(\d\d)</div>"#).unwrap());
    let mut found = HashMap::new();

    for row in html.split("<tr>").skip(1) {
        let Some(id) = gid.captures(row).map(|c| c[1].to_string()) else { continue };
        let mut extra = Extra::default();

        if let Some(c) = category.captures(row) {
            extra.tags.push(Tag::new(decode(c[1].trim()).to_lowercase(), TagKind::Tag));
        }
        for c in tag.captures_iter(row) {
            let label = decode(&c[2]);
            // `female:big breasts` is `big breasts`; a tag that is the same twice (other namespaces) is kept once. `artist:` and `group:` say what
            // the tag is, and a dotted tag (class `gtl`: few votes) is a weak one.
            let (space, name) = label.split_once(':').unwrap_or(("", label.as_str()));
            let kind = match space {
                "artist" => TagKind::Author,
                "group" => TagKind::Circle,
                _ if &c[1] == "gtl" => TagKind::Weak,
                _ => TagKind::Tag,
            };
            let tag = Tag::new(name.trim().to_lowercase(), kind);

            if !tag.name.is_empty() && !extra.tags.contains(&tag) {
                extra.tags.push(tag);
            }
        }
        extra.uploader = uploader.captures(row).map(|c| Account { id: c[1].to_string(), name: decode(c[2].trim()) }).filter(|account| !account.name.is_empty());
        extra.posted_at = posted.captures(row).and_then(|c| {
            let number = |n: usize| c[n].parse::<i64>().ok();
            let (year, month, day) = (number(1)?, number(2)?, number(3)?);
            Some(epoch(year, month, day, number(4)?, number(5)?))
        });

        if !extra.is_empty() {
            found.insert(id, extra);
        }
    }

    found
}

impl Site {
    pub fn new(def: &'static SiteDef) -> Self {
        Self::with_origin(def, None)
    }

    /// A site with an optional `[search.site_origins]` override (already normalized, without a trailing `/`):
    /// the search URL, the work URLs and the crawl URLs move to the new origin, while `pattern` and `filter`
    /// accept both the new origin and the built-in one.
    pub fn with_origin(def: &'static SiteDef, origin_override: Option<&str>) -> Self {
        let build = |pattern: &str| {
            RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .unwrap_or_else(|e| panic!("the pattern of {} is wrong: {e}", def.name))
        };

        let def_origin = def.origin.trim_end_matches('/');
        let origin = origin_override.map(|o| o.trim().trim_end_matches('/')).unwrap_or(def_origin).to_string();
        let overridden = !origin.eq_ignore_ascii_case(def_origin);

        let search = def.search.map(|template| if overridden { rebase_url(template, def_origin, &origin) } else { template.to_string() });
        let pattern = if overridden { build(&add_origin_to_pattern(def.pattern, &origin)) } else { build(def.pattern) };
        let filter = def.filter.map(|f| if overridden { build(&add_origin_to_pattern(f, &origin)) } else { build(f) });
        let title = TITLES.iter().find(|(name, _)| *name == def.name).map_or(Title::Text, |(_, title)| *title);

        Site { def, origin, search, pattern, filter, title }
    }

    /// The scheme and domain of the pages of works (without a trailing `/`): `[search.site_origins]` when set, else `def.origin`.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Replaces the site's built-in origin at the start of `url` with `self.origin()` when `[search.site_origins]` moved it.
    pub fn rebase(&self, url: &str) -> String {
        rebase_url(url, self.def.origin, &self.origin)
    }

    /// The address of the search page for `query`. `None` for a site with no search URL.
    pub fn search_url(&self, query: &str) -> Option<String> {
        self.search.as_deref().map(|template| {
            // {q+} writes a space as + (DLsite answers 403 to %20 in a path); {p+} does the same and puts a query without
            // Japanese in double quotes: DLsite finds the words in any place and lists the newest first, so an old issue
            // (COMIC E×E 11) is on page 3 of a plain search, and the first of a search for the phrase
            let phrase = if has_japanese(query) { query.to_string() } else { format!("\"{query}\"") };

            template
                .replace("{p+}", &percent_encode(&phrase).replace("%20", "+"))
                .replace("{p}", &percent_encode(&phrase))
                .replace("{q+}", &percent_encode(query).replace("%20", "+"))
                .replace("{q}", &percent_encode(query))
        })
    }

    /// The address of a work's page from its saved path.
    pub fn address(&self, path: &str) -> String {
        format!("{}{}", self.origin, path)
    }

    /// Whether the address is the page of a work of this site (the pattern of `websites.ts`).
    pub fn matches(&self, url: &str) -> bool {
        self.pattern.is_match(url)
    }

    pub fn clean(&self, url: &str) -> String {
        let without_fragment = url.split('#').next().unwrap_or(url);

        match self.def.clean {
            Clean::Plain => without_fragment.to_string(),
            Clean::DeleteLocale => {
                static LOCALE: OnceLock<Regex> = OnceLock::new();
                let pattern = LOCALE.get_or_init(|| Regex::new(r"([?&])locale=[A-Za-z_]+&?").unwrap());

                pattern.replace_all(without_fragment, "$1").trim_end_matches(['?', '&']).to_string()
            }
            Clean::ViewToGallery => {
                static VIEW: OnceLock<Regex> = OnceLock::new();
                let pattern = VIEW.get_or_init(|| Regex::new(r"/view/(\d+)/\d+/?").unwrap());

                pattern.replace_all(without_fragment, "/gallery/$1/").to_string()
            }
            Clean::EpsToPage => {
                static EPS: OnceLock<Regex> = OnceLock::new();
                let pattern = EPS.get_or_init(|| Regex::new(r"/(?:page|eps)/([^/]+)/?\d*").unwrap());

                pattern.replace_all(without_fragment, "/page/$1").to_string()
            }
            Clean::ReaderToDetails => {
                static READER: OnceLock<Regex> = OnceLock::new();
                let pattern = READER.get_or_init(|| Regex::new(r"^(https://[^/]+/[^/]+)/\d+/?$").unwrap());

                pattern.replace(without_fragment, "$1").to_string()
            }
        }
    }

    /// The path that is saved for the address of a work: the path, and the parameters of the query that
    /// name the work. `None` for something that is not an address.
    pub fn path_of(&self, url: &str) -> Option<String> {
        let parsed = Url::parse(url).ok()?;
        let mut path = parsed.path().to_string();

        let kept: Vec<String> = parsed
            .query_pairs()
            .filter(|(name, _)| self.def.keep_query.contains(&name.as_ref()))
            .map(|(name, value)| format!("{name}={value}"))
            .collect();

        if !kept.is_empty() {
            path.push('?');
            path.push_str(&kept.join("&"));
        }

        Some(path)
    }

    /// The works of an answer of the search, whatever its format: the page, or the JSON that holds the cards.
    pub fn read(&self, page_url: &str, body: &str, limit: usize) -> std::result::Result<Vec<Link>, String> {
        match self.def.format {
            Format::Html => Ok(self.extract(page_url, body, limit)),
            Format::Hitomi => Err("the answer of this site is not a page".to_string()),
            Format::JsonCards(key) => {
                let json: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("the answer is not JSON: {e}"))?;
                let cards = json.get(key).and_then(|cards| cards.as_array()).ok_or_else(|| format!("the answer has no \"{key}\""))?;
                let html: String = cards.iter().filter_map(|card| card.as_str()).collect::<Vec<_>>().join("\n");

                Ok(self.extract(page_url, &html, limit))
            }
        }
    }

    /// The links of `html` (the page at `page_url`) that are results, without repeats, in the order of the
    /// page. A link without text gets the `title` attribute, or the `alt` of its image (the text of the
    /// image, not its address). A link that has no title at all is left out: it cannot be searched.
    pub fn extract(&self, page_url: &str, html: &str, limit: usize) -> Vec<Link> {
        static ANCHOR: OnceLock<Regex> = OnceLock::new();
        static HREF: OnceLock<Regex> = OnceLock::new();
        let anchor = ANCHOR.get_or_init(|| Regex::new(r"(?is)<a\b([^>]*)>(.*?)</a>").unwrap());
        let href = HREF.get_or_init(|| Regex::new(r#"(?is)\bhref\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());

        let Ok(base) = Url::parse(page_url) else { return Vec::new() };
        let mut links: Vec<Link> = Vec::new();

        for caps in anchor.captures_iter(html) {
            let attributes = &caps[1];
            let Some(target) = href.captures(attributes).and_then(|c| c.get(1).or(c.get(2))) else { continue };
            let Ok(absolute) = base.join(&decode(target.as_str())) else { continue };
            let absolute = absolute.to_string();

            if !self.pattern.is_match(&absolute) {
                continue;
            }

            let url = self.clean(&absolute);

            if self.filter.as_ref().is_some_and(|filter| !filter.is_match(&url)) {
                continue;
            }

            let Some(path) = self.path_of(&url) else { continue };
            let Some(title) = self.title_of(attributes, &caps[2]) else { continue };

            match links.iter_mut().find(|link| same_page(&link.path, &path)) {
                // the same work is linked more than once: keep the longest title
                Some(known) => {
                    if title.chars().count() > known.title.chars().count() {
                        known.title = title;
                    }
                    // `/g/1/` and `/g/1`: a site that links the page without the slash too is one that does not need it,
                    // so that is the one kept; a site that only links it with the slash keeps the slash
                    if known.path.ends_with('/') && !path.ends_with('/') {
                        known.path = path;
                    }
                }
                None => links.push(Link { path, title, extra: Extra::default() }),
            }
        }

        // what the list page shows besides the title, found by a part of the path of the work that names it
        type Key = fn(&str) -> Option<String>;
        let site_extras: Option<(HashMap<String, Extra>, Key)> = match self.def.name {
            "EHentai" => Some((ehentai_extras(html), |path| path.split('/').filter(|part| !part.is_empty()).nth(1).map(str::to_string))),
            "DLsite" => Some((dlsite_extras(html), |path| path.rsplit('/').next()?.strip_suffix(".html").map(str::to_string))),
            "HentaiEnvy" => Some((hentaienvy_extras(html), |path| path.split('/').filter(|part| !part.is_empty()).nth(1).map(str::to_string))),
            "Wnacg" => Some((wnacg_extras(html), |path| path.rsplit_once("aid-")?.1.strip_suffix(".html").map(str::to_string))),
            "JComic" => Some((jcomic_extras(html), |path| Some(path.strip_prefix("/page/")?.to_string()))),
            "Sukebei" => Some((sukebei_extras(html), |path| path.rsplit('/').find(|part| !part.is_empty()).map(str::to_string))),
            "FANZA" => Some((fanza_extras(html), |path| path.rsplit('/').find(|part| !part.is_empty()).map(str::to_string))),
            "RokuHentai" => Some((rokuhentai_extras(html), |path| path.split('/').find(|part| !part.is_empty()).map(str::to_string))),
            _ => None,
        };
        if let Some((mut extras, key)) = site_extras {
            for link in &mut links {
                if let Some(extra) = key(&link.path).and_then(|id| extras.remove(&id)) {
                    link.extra = extra;
                }
            }
        }

        // JComic writes the number of the images after the title (`... [DL版] (92)`)
        if self.def.name == "JComic" {
            static COUNT: OnceLock<Regex> = OnceLock::new();
            let count = COUNT.get_or_init(|| Regex::new(r"\s*\(\d+\)$").unwrap());
            for link in &mut links {
                link.title = count.replace(&link.title, "").to_string();
            }
        }

        links.truncate(limit);
        links
    }

    /// The title a link gives: the text of the link, or the part of its card that the site keeps the title in.
    /// None when the link does not carry the title (the picture of a card, its price).
    fn title_of(&self, attributes: &str, inner: &str) -> Option<String> {
        let title = match self.title {
            Title::Text => link_title(attributes, inner),
            Title::ImgAlt => image_alt(inner),
            Title::Tag(tag) => element_text(inner, |name, _| name == tag),
            // `class` may name several classes (any of them): the list page and the search page of a site show the title in different ones
            Title::Class(class) => element_text(inner, |_, classes| classes.split_whitespace().any(|c| class.split(' ').any(|wanted| wanted == c))),
            Title::Bookmark if attributes.contains("rel=\"bookmark\"") => text_of(inner),
            Title::Bookmark => String::new(),
        };

        (!title.is_empty()).then_some(title)
    }
}

/// The number of the work in its path, for the sites whose ids are numbers in the order the works came (`/gallery/123/`, `/g/123/`, `/photos-index-aid-123.html`, `/view/123`,
/// `/galleries/123.html`). `None` for another site and for a path that has no number.
pub fn work_id(site: &str, path: &str) -> Option<u32> {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let second = |first: &str| -> Option<u32> {
        let mut parts = path.split('/').filter(|part| !part.is_empty());

        (parts.next()? == first).then_some(())?;
        let id = parts.next()?;

        if parts.next().is_some_and(|rest| !rest.is_empty()) && site != "Sukebei" {
            return None;
        }
        id.parse().ok()
    };

    match site {
        "HentaiEnvy" | "HentaiEra" => second("gallery"),
        "AsmHentai" => second("g"),
        "Sukebei" => second("view"),
        "Wnacg" => path.strip_prefix("/photos-index-aid-")?.strip_suffix(".html")?.parse().ok(),
        "Hitomi.La" => path.strip_prefix("/galleries/")?.strip_suffix(".html")?.parse().ok(),
        _ => None,
    }
}

/// The path (as the lists of the site write it, which is how it is saved) of the work with the number `id`; the other way of `work_id`.
pub fn path_of(site: &str, id: u32) -> Option<String> {
    Some(match site {
        "HentaiEnvy" | "HentaiEra" => format!("/gallery/{id}/"),
        "AsmHentai" => format!("/g/{id}/"),
        "Sukebei" => format!("/view/{id}"),
        "Wnacg" => format!("/photos-index-aid-{id}.html"),
        "Hitomi.La" => format!("/galleries/{id}.html"),
        _ => return None,
    })
}

/// `/g/1/` and `/g/1` are the same page (the part before a `?` is what counts).
pub fn same_page(a: &str, b: &str) -> bool {
    a == b || (toggle_slash(a) == b && a != b)
}

/// The path with the slash at the end of its path part put on or taken off (the path as it is when that is the root).
pub fn toggle_slash(path: &str) -> String {
    let (base, query) = match path.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (path, None),
    };

    let base = match base {
        "" | "/" => base.to_string(),
        _ if base.ends_with('/') => base.trim_end_matches('/').to_string(),
        _ => format!("{base}/"),
    };

    match query {
        Some(query) => format!("{base}?{query}"),
        None => base,
    }
}

/// Validates and normalizes an origin from `[search.site_origins]`: `http://` or `https://`, a host,
/// optional port, and no path (other than a trailing `/`), query, fragment, or userinfo.
pub fn normalize_origin(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed).map_err(|e| format!("{raw:?} is not a valid URL: {e}"))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("{raw:?} has to start with http:// or https://"));
    }
    if parsed.host_str().is_none() {
        return Err(format!("{raw:?} has no host"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("{raw:?} must not have a user or password"));
    }
    if parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(format!("{raw:?} must be an origin only (scheme and host, no path or query)"));
    }

    Ok(trimmed.to_string())
}

/// Checks every entry of `[search.site_origins]`: known site name and valid `http://`/`https://` origin.
pub fn validate_origins(origins: &BTreeMap<String, String>) -> Result<()> {
    for (name, raw) in origins {
        if !SITES.iter().any(|def| def.name.eq_ignore_ascii_case(name)) {
            return Err(format!("[search.site_origins]: unknown site {name:?}").into());
        }
        normalize_origin(raw).map_err(|e| format!("[search.site_origins] {name:?}: {e}"))?;
    }
    Ok(())
}

/// Replaces `old_origin` at the start of `url` (matching host and port, whatever the scheme) with `new_origin`.
/// Works on URL templates (`{q}`, `{n}`, non-ASCII characters) without percent-encoding the rest of the URL.
fn rebase_url(url: &str, old_origin: &str, new_origin: &str) -> String {
    let old_origin = old_origin.trim_end_matches('/');
    let new_origin = new_origin.trim_end_matches('/');
    if old_origin.eq_ignore_ascii_case(new_origin) {
        return url.to_string();
    }
    let Ok(old_parsed) = Url::parse(old_origin) else { return url.to_string() };
    let Some(scheme_end) = url.find("://") else { return url.to_string() };
    let after_scheme = scheme_end + 3;
    let authority_end = url[after_scheme..].find(['/', '?', '#']).map_or(url.len(), |i| after_scheme + i);
    let Ok(url_origin) = Url::parse(&url[..authority_end]) else { return url.to_string() };

    let same_host = old_parsed.host_str().zip(url_origin.host_str()).is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
    if same_host && old_parsed.port() == url_origin.port() {
        format!("{new_origin}{}", &url[authority_end..])
    } else {
        url.to_string()
    }
}

/// Extends a `^https?://<host>/<path>` regex so it also matches `new_origin` with the same `<path>`.
fn add_origin_to_pattern(pattern: &str, new_origin: &str) -> String {
    let Some(rest_after_hat) = pattern.strip_prefix('^') else { return pattern.to_string() };
    let Some(scheme_end) = rest_after_hat.find("://") else { return pattern.to_string() };
    let after_scheme = scheme_end + 3;
    let Some(rel_slash) = rest_after_hat[after_scheme..].find('/') else { return pattern.to_string() };
    let slash = after_scheme + rel_slash;
    let old_origin_pat = &rest_after_hat[..slash];
    let path_pat = &rest_after_hat[slash..];
    let new_escaped = regex::escape(new_origin.trim_end_matches('/'));

    format!("^(?:{new_escaped}|{old_origin_pat}){path_pat}")
}

pub fn all() -> Vec<Site> {
    SITES.iter().map(Site::new).collect()
}

/// Every site, with any `[search.site_origins]` overrides applied.
pub fn all_with_origins(origins: &BTreeMap<String, String>) -> Result<Vec<Site>> {
    validate_origins(origins)?;
    Ok(SITES
        .iter()
        .map(|def| {
            let override_origin = origins
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(def.name))
                .and_then(|(_, raw)| normalize_origin(raw).ok());
            Site::with_origin(def, override_origin.as_deref())
        })
        .collect())
}

/// The text of a link as the page writes it; the `title` attribute or the `alt` of an image when the link
/// has no text.
fn link_title(attributes: &str, inner: &str) -> String {
    static TAGS: OnceLock<Regex> = OnceLock::new();
    static TITLE: OnceLock<Regex> = OnceLock::new();
    static ALT: OnceLock<Regex> = OnceLock::new();
    let tags = TAGS.get_or_init(|| Regex::new(r"(?is)<[^>]*>").unwrap());
    let title = TITLE.get_or_init(|| Regex::new(r#"(?is)\btitle\s*=\s*"([^"]*)""#).unwrap());
    let alt = ALT.get_or_init(|| Regex::new(r#"(?is)<img\b[^>]*\balt\s*=\s*"([^"]*)""#).unwrap());

    let text = squash(&decode(&tags.replace_all(inner, " ")));
    if !text.is_empty() {
        return text;
    }

    let from_attribute = title.captures(attributes).map(|c| squash(&decode(&c[1]))).unwrap_or_default();
    if !from_attribute.is_empty() {
        return from_attribute;
    }

    alt.captures(inner).map(|c| squash(&decode(&c[1]))).unwrap_or_default()
}

/// The text of some HTML as a page shows it.
fn text_of(html: &str) -> String {
    static TAGS: OnceLock<Regex> = OnceLock::new();
    let tags = TAGS.get_or_init(|| Regex::new(r"(?is)<[^>]*>").unwrap());

    squash(&decode(&tags.replace_all(html, " ")))
}

/// The alt of the first image of some HTML.
fn image_alt(html: &str) -> String {
    static ALT: OnceLock<Regex> = OnceLock::new();
    let alt = ALT.get_or_init(|| Regex::new(r#"(?is)<img\b[^>]*\balt\s*=\s*"([^"]*)""#).unwrap());

    alt.captures(html).map(|c| squash(&decode(&c[1]))).unwrap_or_default()
}

/// The text of the first element of the HTML that the test accepts. The test gets the tag name (lower case)
/// and the class attribute. The element ends at the first closing tag of its name (a title has no element of
/// the same name in it).
fn element_text(html: &str, accepts: impl Fn(&str, &str) -> bool) -> String {
    static OPEN: OnceLock<Regex> = OnceLock::new();
    static CLASS: OnceLock<Regex> = OnceLock::new();
    let open = OPEN.get_or_init(|| Regex::new(r"(?is)<([a-z][a-z0-9]*)\b([^>]*)>").unwrap());
    let class = CLASS.get_or_init(|| Regex::new(r#"(?is)\bclass\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());

    for caps in open.captures_iter(html) {
        let tag = caps[1].to_ascii_lowercase();
        let classes = class
            .captures(&caps[2])
            .and_then(|c| c.get(1).or(c.get(2)))
            .map_or("", |m| m.as_str());

        if !accepts(&tag, classes) {
            continue;
        }

        let rest = &html[caps.get(0).map_or(0, |m| m.end())..];
        let end = rest.to_ascii_lowercase().find(&format!("</{tag}")).unwrap_or(rest.len());
        let text = text_of(&rest[..end]);

        if !text.is_empty() {
            return text;
        }
    }

    String::new()
}

/// A page shows runs of white space (the indentation of the HTML, a line break) as one space.
fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Character references (`&amp;` `&#39;` `&#x3042;`) to characters.
pub fn decode(text: &str) -> String {
    static REFERENCE: OnceLock<Regex> = OnceLock::new();
    let reference =
        REFERENCE.get_or_init(|| Regex::new(r"(?i)&(?:#(\d+)|#x([0-9a-f]+)|(\w+));").unwrap());

    reference
        .replace_all(text, |caps: &regex::Captures| {
            let code = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .or_else(|| caps.get(2).and_then(|m| u32::from_str_radix(m.as_str(), 16).ok()));

            if let Some(c) = code.and_then(char::from_u32) {
                return c.to_string();
            }

            match caps.get(3).map(|m| m.as_str().to_ascii_lowercase()).as_deref() {
                Some("amp") => "&".to_string(),
                Some("lt") => "<".to_string(),
                Some("gt") => ">".to_string(),
                Some("quot") => "\"".to_string(),
                Some("apos") => "'".to_string(),
                Some("nbsp") => " ".to_string(),
                _ => caps[0].to_string(),
            }
        })
        .to_string()
}

/// Percent-encodes everything but the unreserved characters, so it is safe in a path and in a query.
pub fn percent_encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len() * 3);

    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }

    encoded
}

/// Does the page look like a Cloudflare challenge instead of the site? A challenge is also answered with 200 once the
/// cookie stops being accepted (HentaiCore does that), so the words are looked at whatever the status is.
pub fn is_challenge(status: u16, html: &str) -> bool {
    // the marks only a challenge carries whatever the status is; the words a page may say itself only trust a status that
    // was turned away
    let marked = html.contains("cf-chl") || html.contains("Performing security verification");
    match status {
        200 => marked,
        403 | 429 | 503 => marked || html.contains("Just a moment") || html.contains("Attention Required"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(name: &str) -> Site {
        Site::new(SITES.iter().find(|s| s.name == name).unwrap())
    }

    fn link(path: &str, title: &str) -> Link {
        Link { path: path.into(), title: title.into(), extra: Default::default() }
    }

    #[test]
    fn a_challenge_is_a_challenge_whatever_the_status() {
        assert!(is_challenge(403, "<title>Just a moment...</title>"));
        assert!(is_challenge(200, "<h1>Performing security verification</h1>"), "HentaiCore answers its challenge with 200");
        assert!(is_challenge(200, "<div id=\"cf-chl-widget\"></div>"));
        assert!(!is_challenge(200, "<title>[Circle] A work</title>"));
        assert!(!is_challenge(500, "<title>Just a moment...</title>"));
    }

    #[test]
    fn every_pattern_compiles_and_every_ready_site_has_a_search_url() {
        for def in SITES {
            Site::new(def);

            assert!(def.origin.starts_with("http"), "{} has no origin", def.name);
            if def.support == Support::Ready {
                assert!(def.search.is_some_and(|s| s.contains("{q") || s.contains("{p")), "{} has no search URL", def.name);
            }
        }
        assert_eq!(SITES.len(), 28, "websites.ts lists 28 sites");
    }

    #[test]
    fn the_query_is_percent_encoded_for_paths_and_queries() {
        assert_eq!(percent_encode("COMIC ExE 11"), "COMIC%20ExE%2011");
        assert_eq!(percent_encode("快楽天"), "%E5%BF%AB%E6%A5%BD%E5%A4%A9");
        assert_eq!(percent_encode("a&b=c/d"), "a%26b%3Dc%2Fd");
        assert_eq!(
            site("momon:GA").search_url("快楽天").unwrap(),
            "https://momon-ga.la/?s=%E5%BF%AB%E6%A5%BD%E5%A4%A9"
        );
        assert!(site("MasDr").search_url("x").is_none());
        // DLsite refuses %20 in the path: a space is +
        assert!(site("DLsite").search_url("快楽天 2026").unwrap().contains("keyword/%E5%BF%AB%E6%A5%BD%E5%A4%A9+2026/"));
        // ... and a query without Japanese is a phrase (the old issues are far down a plain search, newest first)
        assert!(site("DLsite").search_url("COMIC E×E 11").unwrap().contains("keyword/%22COMIC+E%C3%97E+11%22/"));
        assert!(site("FANZA").search_url("COMIC E×E 11").unwrap().ends_with("searchstr=%22COMIC%20E%C3%97E%2011%22/"));
        assert!(site("FANZA").search_url("快楽天 2026").unwrap().ends_with("searchstr=%E5%BF%AB%E6%A5%BD%E5%A4%A9%202026/"));
    }

    #[test]
    fn the_two_forms_of_a_path_are_one_page() {
        assert!(same_page("/g/1/", "/g/1"));
        assert!(same_page("/g/1", "/g/1/"));
        assert!(same_page("/works?uuid=a", "/works/?uuid=a"));
        assert!(!same_page("/works?uuid=a", "/works?uuid=b"));
        assert!(!same_page("/g/1/", "/g/2/"));
        assert_eq!(toggle_slash("/"), "/");
        assert_eq!(toggle_slash("/g/1"), "/g/1/");
        assert_eq!(toggle_slash("/g/1/"), "/g/1");
    }

    #[test]
    fn work_id_and_path_of_round_trip_for_each_site() {
        for (name, path) in [("HentaiEnvy", "/gallery/1654751/"), ("HentaiEra", "/gallery/4102658/"), ("AsmHentai", "/g/55/"), ("Wnacg", "/photos-index-aid-407198.html"), ("Sukebei", "/view/1234567"), ("Hitomi.La", "/galleries/3500000.html")] {
            let id = work_id(name, path).unwrap_or_else(|| panic!("{name} {path}"));

            assert_eq!(path_of(name, id).as_deref(), Some(path), "{name}");
        }
        // the page of a work that was saved without its slash, and one with a query
        assert_eq!(work_id("AsmHentai", "/g/55"), Some(55));
        assert_eq!(work_id("HentaiEra", "/gallery/9?x=1"), Some(9));
        // not a work, and not a site with numbers
        assert_eq!(work_id("AsmHentai", "/tags/"), None);
        assert_eq!(work_id("AsmHentai", "/gallery/5/"), None);
        assert_eq!(work_id("HentaiEra", "/gallery/5/more/6/"), None);
        assert_eq!(work_id("Sukebei", "/view/abc"), None);
        assert_eq!(work_id("DLsite", "/g/5/"), None);
        assert_eq!(path_of("DLsite", 5), None);
    }

    #[test]
    fn a_page_linked_in_both_forms_is_one_work_without_the_slash_when_the_site_links_that_too() {
        let both = r#"<a href="/gallery/1/">One</a> <a href="/gallery/1">One (longer)</a> <a href="/gallery/2/">Two</a> <a href="/gallery/2/">Two</a>"#;
        let links = site("HentaiEnvy").extract("https://hentaienvy.com/search/?key=x", both, 50);

        assert_eq!(links, vec![link("/gallery/1", "One (longer)"), link("/gallery/2/", "Two")], "a site that only has the slash keeps it");
    }

    #[test]
    fn only_the_path_and_the_title_are_kept() {
        let html = r#"
            <a href="/gallery/4102658/"><img src="https://img.example/cover.jpg" alt="COMIC 快楽天 2026年11月号"></a>
            <a href="/gallery/3767154/#comments">Second &amp; third</a>
            <a href="/gallery/3767154/" title="ignored: the text wins">Second &amp; third (long)</a>
            <a href="/genre/">Genre</a>
            <a href='https://hentaienvy.com/gallery/99/?utm=x'>  one
              two </a>
            <a href="https://other.example/gallery/1/">elsewhere</a>
            <a href="/gallery/5/"><img src="x.jpg"></a>
        "#;
        let links = site("HentaiEnvy").extract("https://hentaienvy.com/search/?key=x", html, 50);

        assert_eq!(
            links,
            vec![
                link("/gallery/4102658/", "COMIC 快楽天 2026年11月号"),
                // the same work, linked twice: one result with the longer title
                link("/gallery/3767154/", "Second & third (long)"),
                // the title as the page writes it; the query string is not part of the path
                link("/gallery/99/", "one two"),
            ],
            "no image address anywhere, and a link without any title (gallery 5) is left out"
        );
        assert!(links.iter().all(|l| !l.path.contains("http") && !l.path.contains("jpg")));
    }

    #[test]
    fn the_address_is_put_back_from_the_origin_and_the_path() {
        assert_eq!(site("momon:GA").address("/fanzine/mo1/"), "https://momon-ga.la/fanzine/mo1/");
        assert_eq!(
            site("同人の森").address("/comics/detail?uuid=abc"),
            "https://doujinnomori.com/comics/detail?uuid=abc"
        );
    }

    #[test]
    fn a_query_parameter_that_names_the_work_is_kept_and_the_others_are_not() {
        let html = r#"<a href="/comics/detail?uuid=c77a6aba-6b02-4b5d-855e-55b5f222fd37&type=prev">Title</a>"#;
        let links = site("同人の森").extract("https://doujinnomori.com/comics/free-search?keyword=x", html, 50);

        assert_eq!(links, vec![link("/comics/detail?uuid=c77a6aba-6b02-4b5d-855e-55b5f222fd37", "Title")]);
    }

    #[test]
    fn addresses_are_tidied_up_per_site() {
        assert_eq!(
            site("DLsite").clean("https://www.dlsite.com/books/work/=/product_id/BJ1.html?locale=ja_JP"),
            "https://www.dlsite.com/books/work/=/product_id/BJ1.html"
        );
        assert_eq!(
            site("DLsite").clean("https://www.dlsite.com/books/work/=/product_id/BJ1.html?a=1&locale=ja_JP&b=2"),
            "https://www.dlsite.com/books/work/=/product_id/BJ1.html?a=1&b=2"
        );
        assert_eq!(site("IMHentai").clean("https://imhentai.xxx/view/477585/3/"), "https://imhentai.xxx/gallery/477585/");
        assert_eq!(site("JComic").clean("https://jcomic.net/eps/abc/12"), "https://jcomic.net/page/abc");
        assert_eq!(site("R18Best").clean("https://r18.best/826249#more-826249"), "https://r18.best/826249");
    }

    #[test]
    fn fanza_counts_only_product_pages_of_the_book_store() {
        let html = r#"
            <a href="https://www.dmm.co.jp/service/-/exchange/=/?url=x"><p class="line-clamp-2">nav</p></a>
            <a href="https://book.dmm.co.jp/product/25199/b915awnmg04607/?i3_ref=search&amp;i3_ord=1"><p class="x line-clamp-2">COMIC快楽天</p></a>
        "#;
        let links = site("FANZA").extract("https://www.dmm.co.jp/search/=/searchstr=x/", html, 50);

        assert_eq!(links, vec![link("/product/25199/b915awnmg04607/", "COMIC快楽天")], "the tracking parameters are dropped");
    }

    #[test]
    fn nya_hentai_is_found_at_either_address_with_the_same_path() {
        let html = r#"<a href="https://nyahentai.one/magazine/re3280150/"><span>a</span></a><a href="https://nyahentai.re/fanzine/re1/"><span>b</span></a>"#;
        let links = site("Nya:Hentai").extract("https://nyahentai.one/?s=x", html, 50);

        assert_eq!(links, vec![link("/magazine/re3280150/", "a"), link("/fanzine/re1/", "b")]);
    }

    /// The tags of the page of a work (`detail_tags`): the kind of the artist and the circle, no language, no kind of the file.
    #[test]
    fn the_page_of_a_work_gives_its_tags() {
        let roku = r#"<a class="mdc-chip__text" href="?q=kind%3Aimageset">kind: imageset </a><a class="mdc-chip__text" href="?q=artist%3A%22canvas+solaris%22">artist: canvas solaris </a><a class="mdc-chip__text" href="?q=language%3Ajapanese">language: japanese </a><a class="mdc-chip__text" href="?q=male%3A%22big+penis%22">male: Big Penis </a>"#;
        assert_eq!(detail_tags("RokuHentai", roku), [Tag::new("big penis", TagKind::Tag), Tag::new("canvas solaris", TagKind::Author)]);

        let asm = r#"<div class="tags"><h3>Tags:</h3><div class="tag_list"><a href="/tag/anal/"><span class="badge tag">anal <span class="gallery_count">(1)</span></span></a></div></div><div class="tags"><h3>Artists:</h3><div class="tag_list"><a href="/artist/po-ju/"><span class="badge tag">po-ju <span class="gallery_count">(174)</span></span></a></div></div><div class="tags"><h3>Languages:</h3><div class="tag_list"><a href="/language/english/"><span class="badge tag">english <span class="gallery_count">(2)</span></span></a></div></div><div class="tags"><h3>Category:</h3><div class="tag_list"><a href="/category/manga/"><span class="badge tag">manga <span class="gallery_count">(3)</span></span></a></div></div>"#;
        assert_eq!(detail_tags("AsmHentai", asm), [Tag::new("anal", TagKind::Tag), Tag::new("manga", TagKind::Tag), Tag::new("po-ju", TagKind::Author)]);

        let era = "<li><span class='tags_text'>Tags</span> <div class='info_tags'><a class='tag  btn' href='/tag/lolicon/'>\n <span class='item_name'> lolicon</span>\n </a></div></li><li><span class='tags_text'>Groups</span> <div class='info_tags'><a class='tag' href='/group/x/'><span class='item_name'> circle x</span></a></div></li><li><span class='tags_text'>Languages</span> <div class='info_tags'><a href='/language/japanese/'><span class='item_name'> japanese</span></a></div></li>";
        assert_eq!(detail_tags("HentaiEra", era), [Tag::new("circle x", TagKind::Circle), Tag::new("lolicon", TagKind::Tag)]);

        let dnm = r#"<a href="/comics/search?type=3&amp;id=199" class="tag__link favorite_tag_x">フルカラー</a> <a href="/comics/search?type=1&amp;id=2" class="tag__link">シリーズ</a>"#;
        assert_eq!(detail_tags("同人の森", dnm).len(), 2);
        assert!(detail_tags("DLsite", asm).is_empty());
    }

    /// HentaiName: the cards are links to /g/N/ and the title is the caption inside.
    #[test]
    fn hentai_name_gives_the_caption_of_the_card() {
        let html = r#"<div class="gallery" data-tags=""><a href="/g/371075/" class="cover" style="padding:0 0 142.0% 0"><img loading="lazy" src="https://pics.hentai.name/p.webp" alt="Sexual♡Special♡Holidays"><div class="caption">Sexual♡Special♡Holidays</div></a></div>"#;

        assert_eq!(
            site("HentaiName").extract("https://www.hentai.name/search/a/", html, 50),
            vec![link("/g/371075/", "Sexual♡Special♡Holidays")]
        );
    }

    /// The cards of the list pages, as the sites write them (the badge, the price and the date are not the title).
    #[test]
    fn the_title_is_read_from_the_part_of_the_card_that_holds_it() {
        // momon:GA: a badge of likes, and the title in the image alt and in a span
        let momon = r#"<a href="https://momon-ga.com/fanzine/mo3813165/"> <div class="post-list-image"> <img src="https://z3.momon-ga.me/1.webp" alt="はたちのつどい COMIC 快楽天 2026年3月号" /> <div class="post-list-wpulike">58+</div> </div> <span>はたちのつどい COMIC 快楽天 2026年3月号</span> </a>"#;
        assert_eq!(
            site("momon:GA").extract("https://momon-ga.com/?s=x", momon, 50),
            vec![link("/fanzine/mo3813165/", "はたちのつどい COMIC 快楽天 2026年3月号")]
        );

        // Nya:Hentai: the date of the post follows the title
        let nya = r#"<a href="https://nyahentai.one/magazine/re3280150/"> <div class="post-list-image"><img src="x.webp"></div> <span>彼女にできること (COMIC 快楽天 2018年8月号)</span> <div class="post-list-time">2026年04月30日</div> </a>"#;
        assert_eq!(
            site("Nya:Hentai").extract("https://nyahentai.one/?s=x", nya, 50),
            vec![link("/magazine/re3280150/", "彼女にできること (COMIC 快楽天 2018年8月号)")]
        );

        // JComic: the author follows the title, in the same card
        let jcomic = r#"<a target="_blank" href="/page/abc"> <div><img class="img-responsive comic-thumb" src="https://images.jcomic.net/1.jpg" alt=""></div> <div> <p class='comic-title'>我が光 (COMIC 快楽天 2026年11月号) (24)</p> <p class='comic-author'>作者:</p><a href="/author/x"><button>どろずみ</button></a>"#;
        assert_eq!(
            site("JComic").extract("https://jcomic.net/search/x", jcomic, 50),
            vec![Link { path: "/page/abc".into(), title: "我が光 (COMIC 快楽天 2026年11月号)".into(), extra: Extra { tags: vec![Tag::new("x", TagKind::Author)], ..Extra::default() } }]
        );

        // R18Best: the "Read More" link and the title link go to the same page
        let r18 = r#"<a href="https://r18.best/826122">Read More &amp;ldquo;[雑誌] WEEKLY快楽天 2026 No.40&amp;rdquo; &raquo;</a><a href="https://r18.best/826122" rel="bookmark">[雑誌] WEEKLY快楽天 2026 No.40</a>"#;
        assert_eq!(
            site("R18Best").extract("https://r18.best/?s=x", r18, 50),
            vec![link("/826122", "[雑誌] WEEKLY快楽天 2026 No.40")]
        );

        // FANZA: the card is several links to the same page; only the one with the title counts
        let fanza = r#"
            <a href="https://book.dmm.co.jp/product/1/a/"><img alt="Product" src="https://ebook-assets.dmm.co.jp/a.jpg"/></a>
            <a href="https://book.dmm.co.jp/product/1/a/"><p class="text-[#b42f59]"><span>990円</span></p><p class="x">作家：誰か</p></a>
            <a href="https://book.dmm.co.jp/product/1/a/"><p class="text-sm font-bold line-clamp-2">COMIC快楽天 2026年11月号</p></a>
        "#;
        assert_eq!(
            site("FANZA").extract("https://www.dmm.co.jp/search/=/searchstr=x/", fanza, 50),
            vec![link("/product/1/a/", "COMIC快楽天 2026年11月号")]
        );
    }

    #[test]
    fn rokuhentai_cards_come_in_json_and_the_reader_is_the_details_page() {
        let card = r#"<div class="mdc-card"><a class="site-popunder-ad-slot" href="https://rokuhentai.com/nfddg5/0"><div class="mdc-card__media" style="background-image: url(&quot;https://rokuhentai.com/_images/cover-thumbnails/nfddg5.jpg&quot;);"></div><div class="site-manga-card__title"><div class="mdc-typography--body1 site-manga-card__title--primary">🇯🇵 [火鳥] 異世快楽天救済秘話 (異世快楽天 Vol.10)</div><div class="mdc-typography--caption">6 images</div></div></a><a class="x" href="https://rokuhentai.com/nfddg5"><span>Details</span></a><a href="https://rokuhentai.com/tag/foo">tag</a></div>"#;
        let body = serde_json::json!({ "manga-ids": ["nfddg5"], "manga-cards": [card], "prev": null }).to_string();
        let roku = site("RokuHentai");

        assert_eq!(
            roku.read("https://rokuhentai.com/_search?q=x", &body, 50).unwrap(),
            vec![link("/nfddg5", "🇯🇵 [火鳥] 異世快楽天救済秘話 (異世快楽天 Vol.10)")],
            "the reader and the details are one work, and the cover is not saved"
        );
        assert!(roku.read("https://rokuhentai.com/_search?q=x", "<html>", 50).is_err());
        assert!(roku.read("https://rokuhentai.com/_search?q=x", "{}", 50).is_err());
        assert_eq!(roku.clean("https://rokuhentai.com/nfddg5/0"), "https://rokuhentai.com/nfddg5");
        assert_eq!(roku.clean("https://rokuhentai.com/nfddg5"), "https://rokuhentai.com/nfddg5");
    }

    #[test]
    fn only_the_sites_that_find_japanese_titles_are_asked_in_japanese() {
        let romaji_only: Vec<_> = SITES.iter().filter(|s| !s.japanese).map(|s| s.name).collect();

        assert_eq!(romaji_only, ["HentaiEra", "EHentai"]);
    }

    #[test]
    fn the_limit_cuts_the_results() {
        let html: String = (1..=10).map(|n| format!(r#"<a href="/gallery/{n}/">w{n}</a>"#)).collect();

        assert_eq!(site("HentaiEnvy").extract("https://hentaienvy.com/", &html, 3).len(), 3);
    }

    #[test]
    fn a_challenge_page_is_told_from_a_page() {
        assert!(is_challenge(403, "<title>Just a moment...</title>"));
        assert!(is_challenge(503, "x cf-chl-opt y"));
        assert!(!is_challenge(200, "Just a moment"), "a normal page that says so is not a challenge");
        assert!(!is_challenge(403, "<title>Forbidden</title>"));
    }

    #[test]
    fn character_references_are_decoded() {
        assert_eq!(decode("a &amp; b &lt;c&gt; &quot;d&quot; &#39;e&#39; &#x3042;"), "a & b <c> \"d\" 'e' あ");
        assert_eq!(decode("&unknown; stays"), "&unknown; stays");
    }

    #[test]
    fn an_ehentai_list_page_gives_the_category_the_tags_the_uploader_and_the_date() {
        let html = r#"<table><tr><td class="gl1c glcat"><div class="cn cta" onclick="x">Cosplay</div></td><td class="gl2c"><div id="posted_3499941">2025-08-23 13:05</div></td><td class="gl3c glname"><a href="https://e-hentai.org/g/3499941/b977883039/"><div class="glink">[Reiki] To Grow</div><div><div class="gt" title="language:english">english</div><div class="gt" title="female:big ass">f:big ass</div><div class="gtl" title="other:glasses">glasses</div><div class="gt" title="male:big ass">m:big ass</div><div class="gt" title="artist:reiki">reiki</div></div></a></td><td class="gl4c glhide"><div><a href="https://e-hentai.org/uploader/masterreviewer1000">masterreviewer1000</a></div></td></tr></table>"#;
        let site = Site::new(SITES.iter().find(|d| d.name == "EHentai").unwrap());
        let links = site.extract("https://e-hentai.org/", html, 10);

        assert_eq!(links.len(), 1);
        let extra = &links[0].extra;
        let names: Vec<(&str, TagKind)> = extra.tags.iter().map(|tag| (tag.name.as_str(), tag.kind)).collect();
        assert_eq!(names, [("cosplay", TagKind::Tag), ("english", TagKind::Tag), ("big ass", TagKind::Tag), ("glasses", TagKind::Weak), ("reiki", TagKind::Author)], "flat, the category first, no repeats");
        assert_eq!(extra.uploader, Some(Account { id: "masterreviewer1000".into(), name: "masterreviewer1000".into() }));
        assert_eq!(extra.posted_at, Some(1_755_954_300), "2025-08-23 13:05 UTC");
    }

    #[test]
    fn an_ehentai_row_with_no_tags_no_uploader_or_no_date_is_read() {
        let site = Site::new(SITES.iter().find(|d| d.name == "EHentai").unwrap());
        // the uploader is gone (no link), no tag, a date
        let row = |inner: &str| format!(r#"<table><tr><td class="gl2c"><div id="posted_7">2025-01-02 03:04</div></td><td class="gl3c glname"><a href="https://e-hentai.org/g/7/abc/"><div class="glink">T</div>{inner}</a></td></tr></table>"#);
        let links = site.extract("https://e-hentai.org/", &row(""), 10);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].extra.uploader, None);
        assert!(links[0].extra.tags.is_empty());
        assert_eq!(links[0].extra.posted_at, Some(epoch(2025, 1, 2, 3, 4)));

        // nothing at all but the title: the work has an empty extra
        let bare = r#"<table><tr><td class="gl3c glname"><a href="https://e-hentai.org/g/8/abc/"><div class="glink">T</div></a></td></tr></table>"#;
        let links = site.extract("https://e-hentai.org/", bare, 10);
        assert_eq!(links.len(), 1);
        assert!(links[0].extra.is_empty());
    }

    #[test]
    fn the_list_pages_of_the_other_sites_give_what_they_show() {
        let read = |name: &str, url: &str, html: &str| Site::new(SITES.iter().find(|d| d.name == name).unwrap()).extract(url, html, 10);

        let dlsite = r#"<li data-list_item_product_id="RJ01592598" class="x"><dd class="work_category_free_sample"><div class="work_category type_ICG"><a href="https://www.dlsite.com/books/fsr/=/work_type/ICG">CG・イラスト</a></div></dd><dd class="work_name"><div class="multiline_truncate"><a href="https://www.dlsite.com/maniax/work/=/product_id/RJ01592598.html" title="作品">作品</a></div></dd><dd class="maker_name"><a href="https://www.dlsite.com/maniax/circle/profile/=/maker_id/RG01015077.html">ユメミ</a></dd><dd class="work_genre"><span class="icon_GEN" title="全年齢">全年齢</span></dd></li>"#;
        let links = read("DLsite", "https://www.dlsite.com/books/fsr/", dlsite);
        assert_eq!(links.len(), 1);
        let names: Vec<(&str, i64)> = links[0].extra.tags.iter().map(|t| (t.name.as_str(), t.kind.code())).collect();
        assert_eq!(names, [("CG・イラスト", 0), ("全年齢", 0), ("ユメミ", 2)]);
        assert_eq!(links[0].extra.uploader, None, "the maker is the circle, not an uploader");

        let envy = r#"<article class="hnv-gallery-card" data-tags="1"><a class="hnv-gallery-card__cover" href="/gallery/1654751/"></a><h2 class="hnv-gallery-card__title"><a href="/gallery/1654751/">[中村] Himari</a></h2><a class="hnv-gallery-card__category" href="/category/artist-cg/">Artist CG</a><time datetime="2026-11-24T21:05:00+00:00">1 hour ago</time></article>"#;
        let links = read("HentaiEnvy", "https://hentaienvy.com/", envy);
        assert_eq!(links[0].extra.tags, [Tag::new("artist cg", TagKind::Tag)]);
        assert_eq!(links[0].extra.posted_at, Some(epoch(2026, 11, 24, 21, 5)));

        let wnacg = r#"<li class="li gallary_item"><div class="pic_box"><a href="/photos-index-aid-407198.html" title="[A] B">x</a></div><div class="info"><div class="title"><a href="/photos-index-aid-407198.html" title="[A] B">[A] B</a></div><div class="info_col">76張圖片， 創建於2026-11-25</div></div></li>"#;
        let links = read("Wnacg", "https://www.wnacg.com/albums-index-page-2.html", wnacg);
        assert_eq!(links[0].extra.posted_at, Some(epoch(2026, 11, 25, 0, 0)));

        let roku = r#"<div id="site-manga-card-gk7aha"><a href="https://rokuhentai.com/gk7aha/0"><div class="mdc-typography--body1 site-manga-card__title--primary">タイトル</div><div class="mdc-typography--caption">14 images <span></span> Nov 24, 2026,  9:00 pm</div></a></div>"#;
        let links = read("RokuHentai", "https://rokuhentai.com/", roku);
        assert_eq!(links.len(), 1, "{links:?}");
        assert_eq!(links[0].extra.posted_at, Some(epoch(2026, 11, 24, 21, 0)));

        let wnacg_cate = r#"<li class="li gallary_item"><div class="pic_box cate-12"><a href="/photos-index-aid-407281.html" title="[A] B">x</a></div><div class="info"><div class="title"><a href="/photos-index-aid-407281.html" title="[A] B">[A] B</a></div><div class="info_col">44張圖片， 創建於2026-11-25</div></div></li>"#;
        let links = read("Wnacg", "https://www.wnacg.com/albums-index-page-2.html", wnacg_cate);
        let names: Vec<&str> = links[0].extra.tags.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["同人誌", "日語"]);
        assert_eq!(links[0].extra.posted_at, Some(epoch(2026, 11, 25, 0, 0)));

        let sukebei = r#"<tr class="success"><td><a href="/?c=1_2" title="Art - Doujinshi"><img alt="Art - Doujinshi"></a></td><td colspan="2"><a href="/view/4770976" title="(同人誌) [A] B">(同人誌) [A] B</a></td><td class="text-center" data-timestamp="1795625626">2026-11-25 16:53</td></tr>"#;
        let links = read("Sukebei", "https://sukebei.nyaa.si/?c=1_2&p=1", sukebei);
        let names: Vec<&str> = links[0].extra.tags.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Art", "Doujinshi"]);
        assert_eq!(links[0].extra.posted_at, Some(1795625626));

        let fanza_list = r#"<li class="m-boxListBookProduct2__item" data-content-id="b401btmep17225"><a href="https://book.dmm.co.jp/product/6278540/b401btmep17225/"><span class="m-boxListBookProduct2Tmb__ttl">タイトル</span></a><div class="m-boxListBookProductTmbInfo"><span class="m-boxListBookProductTmbInfo__authorTxt m-boxListBookProductTmbInfo__authorTxt__multiple"><a href="https://book.dmm.co.jp/list/?actress=1017395"> 神波多一花 </a> 他</span></div></li>"#;
        let links = read("FANZA", "https://book.dmm.co.jp/list/?sort=date", fanza_list);
        assert_eq!(links[0].extra.tags, [Tag::new("神波多一花", TagKind::Author)]);

        // the same pages without any of it: the works are still read
        let links = read("Wnacg", "https://www.wnacg.com/albums-index-page-2.html", r#"<a href="/photos-index-aid-5.html" title="T">T</a>"#);
        assert_eq!(links.len(), 1);
        assert!(links[0].extra.is_empty());
    }

    #[test]
    fn a_dlsite_item_whose_li_breaks_the_line_before_its_attributes_is_read() {
        let html = "<li\n    data-list_item_product_id=\"RJ01774529\"\n class=\"search_result_img_box_inner\"><dd class=\"work_category_free_sample\"><div class=\"work_category type_ICG\">\n<a href=\"https://www.dlsite.com/books/fsr/=/work_type/ICG\">CG・イラスト</a></div></dd><dd class=\"maker_name\">\n<a href=\"https://www.dlsite.com/aix/circle/profile/=/maker_id/RG01004518.html\">RELEASE SOFT</a></dd></li>";
        let extras = dlsite_extras(html);

        assert_eq!(extras["RJ01774529"].uploader, None);
        assert_eq!(extras["RJ01774529"].tags.len(), 2);
    }

    #[test]
    fn the_cards_of_asmhentai_and_hentaiera_give_their_numbers() {
        let asm = r#"<div class="preview_item" data-tags="29 39"data-artists="23774"data-parodies="3107"data-languages="1"><a href="/g/699152/">x</a></div>
            <div class="preview_item" data-tags="25"data-languages="1"><a href="/g/699151/">y</a></div>"#;
        let cards = card_ids(asm);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0], ("699152".to_string(), vec![("tags", 29), ("tags", 39), ("artists", 23774), ("parodies", 3107)]));
        assert_eq!(cards[1], ("699151".to_string(), vec![("tags", 25)]));

        let era = r#"<div class="thumb" data-tags="12 15"data-groups="3001"data-categories="5"><a href="/gallery/1779605/">x</a></div><div class="thumb"><a href="/tag/-asura/">no gallery</a></div>"#;
        assert_eq!(card_ids(era), vec![("1779605".to_string(), vec![("tags", 12), ("tags", 15), ("groups", 3001)])]);

        let listing = r#"<a href="/tag/big-breasts/">big breasts</a><a href="/tag/big-breasts/popular/">p</a><a href="/tag/anal/">anal</a><a href="/tag/big-breasts/">again</a>"#;
        assert_eq!(listed_slugs(listing, "tag"), ["big-breasts", "anal"]);
    }

    #[test]
    fn jcomic_gives_the_author_and_the_categories_and_no_count_in_the_title() {
        let html = "<a target=\"_blank\" href=\"/eps/Alpha [DL]\" ><div><p class='comic-title'>Alpha [DL] (92)</p><p class='comic-author'>作者:</p><a href=\"/author/Circle (Name)\"><button>x</button></a><p class='comic-category'>分類:</p><a href=\"/cat/同人\"><button>同人</button></a></div></a>";
        let links = Site::new(SITES.iter().find(|d| d.name == "JComic").unwrap()).extract("https://jcomic.net/cat/x/1", html, 10);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].title, "Alpha [DL]");
        assert_eq!(links[0].extra.tags, vec![Tag::new("circle (name)", TagKind::Author), Tag::new("同人", TagKind::Tag)]);
    }

    #[test]
    fn site_origins_override_moves_urls_and_keeps_matching_both_domains() {
        let overrides = BTreeMap::from([
            ("momon:ga".to_string(), "https://momon-ga.example/".to_string()),
            ("177Picyy".to_string(), "https://177picyy.net".to_string()),
        ]);
        let sites = all_with_origins(&overrides).unwrap();
        let momon = sites.iter().find(|s| s.def.name == "momon:GA").unwrap();
        let picyy = sites.iter().find(|s| s.def.name == "177Picyy").unwrap();

        assert_eq!(momon.origin(), "https://momon-ga.example");
        assert_eq!(momon.address("/fanzine/mo1/"), "https://momon-ga.example/fanzine/mo1/");
        assert_eq!(momon.search_url("快楽天").unwrap(), "https://momon-ga.example/?s=%E5%BF%AB%E6%A5%BD%E5%A4%A9");
        assert!(momon.matches("https://momon-ga.example/fanzine/mo123/"));
        assert!(momon.matches("https://momon-ga.la/fanzine/mo123/"));
        assert!(momon.matches("https://momon-ga.com/fanzine/mo123/"));
        assert!(!momon.matches("https://other.example/fanzine/mo123/"));

        let html = r#"<a href="https://momon-ga.example/fanzine/mo3813165/"><img src="x" alt="Title" /></a>"#;
        assert_eq!(momon.extract("https://momon-ga.example/?s=x", html, 10), vec![link("/fanzine/mo3813165/", "Title")]);

        // scheme change (http -> https) and crawl URL rebasing across scheme mismatch
        assert_eq!(picyy.origin(), "https://177picyy.net");
        assert_eq!(picyy.rebase("https://www.177picyy.com/wp-json/wp/v2/posts?page={n}"), "https://177picyy.net/wp-json/wp/v2/posts?page={n}");
        assert!(picyy.matches("https://177picyy.net/html/123/"));
        assert!(picyy.matches("http://www.177picyy.com/html/123/"));
    }

    #[test]
    fn site_origins_rejects_unknown_sites_and_invalid_origins() {
        let unknown = BTreeMap::from([("NoSuchSite".to_string(), "https://example.com".to_string())]);
        assert!(validate_origins(&unknown).is_err());

        for bad in ["momon-ga.la", "ftp://momon-ga.la", "https://momon-ga.la/path", "https://momon-ga.la/?a=1", "https://user:pass@momon-ga.la"] {
            let map = BTreeMap::from([("momon:GA".to_string(), bad.to_string())]);
            assert!(validate_origins(&map).is_err(), "{bad} should be rejected");
        }
    }
}
