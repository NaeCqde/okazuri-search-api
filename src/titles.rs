//! The title of a work from the address of its page (`GET /okazuri/title`): the address is matched with the pattern of the
//! site (the one of `okazuri_bot/src/websites.ts`), cleaned, the page is asked for, and the title is read from it the way the
//! bot reads it. Hitomi.La has no entry: its gallery file is read in `engine.rs`.

use regex::Regex;
use std::sync::OnceLock;

/// How the title of a site is found in its page: the expression has a group `title`, and a group `artist` that is put
/// after the title when the page has it.
const PATTERNS: &[(&str, &str)] = &[
    ("DLsite", r#"<meta property="og:title" content="(?<title>.+) \| DLsite"#),
    ("FANZA", r#"<meta property="og:title" content="(?<title>.+)(?:" />|\n">)"#),
    ("Anime-Sharing", r"<title>(?<title>.+) \| Anime-Sharing Community</title>"),
    ("IMHentai", r"<h1>(?<title>.+)</h1>"),
    (
        "momon:GA",
        r#"<h1>(?<title>.+)</h1>(?:(?:\n|\t|.)+作者</div>.+https?://[^/]+/cartoonist/[^ ]+ rel="tag">(?<artist>[^<]+)?</a>)?"#,
    ),
    (
        "Nya:Hentai",
        r#"<h1>(?<title>.+)</h1>(?:(?:\n|\t|.)+/circle/[^"]+" rel="tag">(?<circle>[^"]+)?</a>(?:\n|\t|.)+/artist/[^"]+" rel="tag">(?<artist>[^"]+)?</a>)?"#,
    ),
    ("同人の森", r"<title>(?<title>.+) \| 同人の森"),
    ("JComic", r#"<h1>(?<title>.+)</h1>(?:<a href="/author/(?<artist>[^"]+)?")?"#),
    ("R18Best", r#"<h1[^>]*>(?<title>.+)</h1>"#),
    ("HentaiOMG", r"<h1>(?<title>.+)</h1>"),
    ("HentaiCore", r"<h1>(?<title>.+)</h1>"),
    ("Sukebei", r"<title>(?<title>.+?) (?:::|\|) Sukebei"),
    ("NijiGazo", r"<title>(?<title>.+) \| NijiGazo"),
    ("RokuHentai", r#"<meta property="og:title" content="(?<title>.+) - Roku Hentai">"#),
    ("HentaiEnvy", r"<h1[^>]*>(?<title>.+)</h1>"),
    ("HentaiEra", r"<h1>(?<title>.+)</h1>"),
    ("MasDr", r"<h1>(?<title>.+)</h1>"),
    ("JMwu", r"<h1>(?<title>.+)</h1>"),
    ("NukiBooks", r"<h1>(?<title>.+)</h1>"),
    ("177Picyy", r#"<h1[^>]*>(?<title>.+)</h1>"#),
    ("BatoTo", r"<h1>(?<title>.+)</h1>"),
    ("Wnacg", r"<h[12]>(?<title>.+?)</h[12]>"),
    ("HentaiName", r"<h1>(?<title>.+)</h1>"),
    ("HentaiDesi", r"<h1>(?<title>.+)</h1>"),
    ("AsmHentai", r"<h1>(?<title>.+)</h1>"),
    ("HentaiPaw", r"<h1>(?<title>.+)</h1>"),
    ("EHentai", r"<h1>(?<title>.+)</h1>"),
];

fn compiled() -> &'static Vec<(&'static str, Regex)> {
    static COMPILED: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();

    COMPILED.get_or_init(|| {
        PATTERNS
            .iter()
            .map(|(name, pattern)| (*name, Regex::new(pattern).unwrap_or_else(|e| panic!("the title pattern of {name} is wrong: {e}"))))
            .collect()
    })
}

/// The title in the page of a site, with the artist after it when the page has one. `None` when the page has no title.
pub fn title_of_page(site: &str, page: &str) -> Option<String> {
    let (_, pattern) = compiled().iter().find(|(name, _)| *name == site)?;
    let found = pattern.captures(page)?;
    let title = found.name("title")?.as_str();
    let mut text = title.to_string();

    if let Some(artist) = found.name("artist") {
        text.push(' ');
        text.push_str(artist.as_str());
    }

    let text = text.trim();

    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_compiles_and_belongs_to_a_site() {
        let sites = crate::sites::all();

        for (name, _) in PATTERNS {
            assert!(sites.iter().any(|site| site.def.name == *name), "{name} is not a site");
        }
        assert_eq!(compiled().len(), PATTERNS.len());
    }

    #[test]
    fn the_title_is_read_the_way_the_bot_reads_it() {
        assert_eq!(
            title_of_page("DLsite", r#"<meta property="og:title" content="COMIC快楽天 2026年07月号 | DLsite" />"#).as_deref(),
            Some("COMIC快楽天 2026年07月号")
        );
        assert_eq!(title_of_page("Wnacg", "<h1>作品名</h1>").as_deref(), Some("作品名"));
        // the page of an album of Wnacg has its title in an h2, and the page of RokuHentai has none in an h1 (checked 2026-11-26)
        assert_eq!(title_of_page("Wnacg", "<h2>[胡桃もか] 崩れ去る日常[DL版]</h2>").as_deref(), Some("[胡桃もか] 崩れ去る日常[DL版]"));
        assert_eq!(
            title_of_page("RokuHentai", r#"<title>[Circle] Title - Roku Hentai</title><meta property="og:title" content="[Circle] Title - Roku Hentai">"#).as_deref(),
            Some("[Circle] Title")
        );
        assert_eq!(title_of_page("HentaiEnvy", r#"<h1 id="gallery-title">[Circle] Title</h1>"#).as_deref(), Some("[Circle] Title"));
        assert_eq!(title_of_page("Sukebei", "<title>[Circle] file (touhou).zip :: Sukebei</title>").as_deref(), Some("[Circle] file (touhou).zip"));
        assert_eq!(title_of_page("JComic", r#"<h1>作品名</h1><a href="/author/作者""#).as_deref(), Some("作品名 作者"));
        assert_eq!(title_of_page("Sukebei", "<title>名前 | Sukebei | Nyaa</title>").as_deref(), Some("名前"));
        // a page of momon:GA with no author block still has its title
        assert_eq!(title_of_page("momon:GA", "<h1>[Circle] 作品名</h1>\n<div id=\"post-meta\"></div><h1>パロディ</h1>").as_deref(), Some("[Circle] 作品名"));
        // a page of momon:GA with an author block works on any domain (momon-ga.com, momon-ga.la, ...)
        assert_eq!(
            title_of_page("momon:GA", r#"<h1>作品名</h1><div>作者</div><a href="https://momon-ga.la/cartoonist/foo/" rel="tag">作者A</a>"#).as_deref(),
            Some("作品名 作者A")
        );
        assert_eq!(title_of_page("R18Best", r#"<h1 class="entry-title">作品名</h1>"#).as_deref(), Some("作品名"));
        assert_eq!(title_of_page("177Picyy", r#"<h1 class="entry-title">[中文] 作品名[183P]</h1>"#).as_deref(), Some("[中文] 作品名[183P]"));
        assert_eq!(title_of_page("Wnacg", "<p>no title</p>"), None);
        assert_eq!(title_of_page("Unknown", "<h1>x</h1>"), None);
    }
}
