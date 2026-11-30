//! HTML parsing and rewriting helpers (pure functions, unit-tested on real fixtures).

use regex::Regex;
use scraper::{Html, Selector};
use std::sync::OnceLock;
use url::Url;

pub const HOST: &str = "mcpservers.org";

/// One server card as shown on a listing page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// Path such as `/servers/github-mcp-server`.
    pub path: String,
    pub name: String,
    pub category: String,
    pub description: String,
    pub official: bool,
}

#[derive(Debug, Default)]
pub struct Listing {
    pub cards: Vec<Card>,
    /// Total number of servers announced by "Showing a-b of N servers".
    pub total: Option<usize>,
    /// Last number of the first range, i.e. page size (30 on the real site).
    pub page_size: Option<usize>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Detail {
    pub name: String,
    pub category: String,
    pub description: String,
}

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("valid selector")
}

fn text_of(el: scraper::ElementRef<'_>) -> String {
    el.text().collect::<Vec<_>>().join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn parse_listing(html: &str) -> Listing {
    static SHOWING: OnceLock<Regex> = OnceLock::new();
    let showing = SHOWING.get_or_init(|| {
        Regex::new(r"Showing\s+(\d[\d,]*)\s*-\s*(\d[\d,]*)\s+of\s+(\d[\d,]*)").unwrap()
    });
    let num = |s: &str| s.replace(',', "").parse::<usize>().ok();

    let doc = Html::parse_document(html);
    let mut out = Listing::default();
    let text = doc.root_element().text().collect::<Vec<_>>().join(" ");
    if let Some(c) = showing.captures(&text) {
        let from = num(&c[1]);
        let to = num(&c[2]);
        out.total = num(&c[3]);
        if let (Some(f), Some(t)) = (from, to) {
            out.page_size = Some(t + 1 - f);
        }
    }

    let a_sel = sel("a[href]");
    let title = sel("[data-slot=\"card-title\"]");
    let desc = sel("[data-slot=\"card-description\"]");
    let badge = sel("span");
    for a in doc.select(&a_sel) {
        let href = a.value().attr("href").unwrap_or("");
        let Some(path) = server_path(href) else { continue };
        let Some(t) = a.select(&title).next() else { continue };
        let name = text_of(t);
        // Category is the sibling element following the title inside the same wrapper.
        let category = t
            .parent()
            .and_then(scraper::ElementRef::wrap)
            .map(|p| {
                p.children()
                    .filter_map(scraper::ElementRef::wrap)
                    .filter(|c| c.id() != t.id())
                    .map(text_of)
                    .find(|s| !s.is_empty())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let description = a.select(&desc).next().map(text_of).unwrap_or_default();
        let official = a.select(&badge).any(|s| text_of(s).eq_ignore_ascii_case("official"));
        if out.cards.iter().any(|c| c.path == path) {
            continue;
        }
        out.cards.push(Card { path, name, category, description, official });
    }
    out
}

/// `/servers/...` path of a same-host URL, if the href points at a server page.
pub fn server_path(href: &str) -> Option<String> {
    let u = normalize(href, None)?;
    let p = u.path();
    if p.starts_with("/servers/") && p.len() > "/servers/".len() {
        Some(p.to_string())
    } else {
        None
    }
}

pub fn parse_detail(html: &str) -> Detail {
    let doc = Html::parse_document(html);
    let mut d = Detail::default();
    if let Some(h1) = doc.select(&sel("h1")).next() {
        d.name = text_of(h1);
    }
    if let Some(m) = doc.select(&sel("meta[name=\"description\"]")).next() {
        d.description = m.value().attr("content").unwrap_or("").trim().to_string();
    }
    // Category comes from the BreadcrumbList JSON-LD: Home > Servers > <Category> > <Name>.
    for s in doc.select(&sel("script[type=\"application/ld+json\"]")) {
        let raw: String = s.text().collect();
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
        if v.get("@type").and_then(|t| t.as_str()) != Some("BreadcrumbList") {
            continue;
        }
        if let Some(items) = v.get("itemListElement").and_then(|i| i.as_array()) {
            if items.len() >= 4 {
                if let Some(n) = items[2].get("name").and_then(|n| n.as_str()) {
                    d.category = n.to_string();
                }
            }
        }
    }
    d
}

/// Normalizes a URL for crawling: same host only, fragment dropped, only the `page` query kept
/// (except for `/api/logo`, whose whole query identifies the image).
pub fn normalize(raw: &str, base: Option<&Url>) -> Option<Url> {
    let raw = raw.trim();
    if raw.is_empty() || raw.starts_with("javascript:") || raw.starts_with("mailto:") || raw.starts_with("data:") {
        return None;
    }
    let mut u = match base {
        Some(b) => b.join(raw).ok()?,
        None => Url::parse(raw).ok()?,
    };
    if u.scheme() != "https" && u.scheme() != "http" {
        return None;
    }
    let host = u.host_str()?.to_ascii_lowercase();
    if host != HOST && host != format!("www.{HOST}") {
        return None;
    }
    let _ = u.set_scheme("https");
    let _ = u.set_host(Some(HOST));
    u.set_fragment(None);
    if u.path() == "/api/logo" {
        return Some(u);
    }
    let page = u.query_pairs().find(|(k, _)| k == "page").map(|(_, v)| v.into_owned());
    u.set_query(None);
    if let Some(p) = page {
        if p != "1" {
            u.query_pairs_mut().append_pair("page", &p);
        }
    }
    Some(u)
}

const LANG_PREFIXES: &[&str] = &["de", "es", "fr", "hi", "id", "ja", "ko", "pt-BR"];

/// Whether a page URL belongs in the offline copy.
/// "ru", "th", "zh-CN", "pt-BR" ... : the site's translated copies, which we do not mirror.
fn is_locale_segment(seg: &str) -> bool {
    let b = seg.as_bytes();
    match b.len() {
        2 => b.iter().all(|c| c.is_ascii_lowercase()),
        5 => b[2] == b'-' && b[..2].iter().all(|c| c.is_ascii_lowercase()) && b[3..].iter().all(|c| c.is_ascii_uppercase()),
        _ => false,
    }
}

pub fn page_allowed(u: &Url) -> bool {
    let p = u.path();
    if p.starts_with("/api/") || p.starts_with("/admin") || p.starts_with("/submit-success") || p.starts_with("/search") {
        return false;
    }
    if p.starts_with("/assets/") || p.starts_with("/sitemaps/") || p.starts_with("/.well-known") {
        return false;
    }
    if let Some(first) = p.trim_start_matches('/').split('/').next() {
        if LANG_PREFIXES.contains(&first) || is_locale_segment(first) {
            return false;
        }
    }
    // File-like paths (images, xml, txt) are assets, not pages.
    let last = p.rsplit('/').next().unwrap_or("");
    !(last.contains('.') && !last.ends_with(".html"))
}

/// Same-host assets worth storing (stylesheets, images, fonts).
pub fn asset_allowed(u: &Url) -> bool {
    let p = u.path();
    if p == "/api/logo" {
        return true;
    }
    if p.starts_with("/api/") {
        return false;
    }
    let ext = p.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "css" | "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "avif" | "ico" | "woff" | "woff2" | "ttf" | "otf"
    )
}

/// Stylesheet, image, icon and font URLs referenced by a page (scripts are intentionally skipped).
pub fn extract_assets(html: &str, base: &Url) -> Vec<Url> {
    let doc = Html::parse_document(html);
    let mut out: Vec<Url> = Vec::new();
    let push = |raw: &str, out: &mut Vec<Url>| {
        if let Some(u) = normalize(raw, Some(base)) {
            if asset_allowed(&u) && !out.contains(&u) {
                out.push(u);
            }
        }
    };
    for l in doc.select(&sel("link[href]")) {
        let rel = l.value().attr("rel").unwrap_or("").to_ascii_lowercase();
        if rel.contains("stylesheet") || rel.contains("icon") || (rel.contains("preload") && l.value().attr("as") == Some("image")) {
            push(l.value().attr("href").unwrap_or(""), &mut out);
        }
    }
    for i in doc.select(&sel("img[src]")) {
        push(i.value().attr("src").unwrap_or(""), &mut out);
    }
    for s in doc.select(&sel("source[srcset], img[srcset]")) {
        for part in s.value().attr("srcset").unwrap_or("").split(',') {
            if let Some(first) = part.split_whitespace().next() {
                push(first, &mut out);
            }
        }
    }
    out
}

/// Pages linked from a page, restricted to what the offline copy keeps.
pub fn extract_links(html: &str, base: &Url) -> Vec<Url> {
    let doc = Html::parse_document(html);
    let mut out: Vec<Url> = Vec::new();
    for a in doc.select(&sel("a[href]")) {
        if let Some(u) = normalize(a.value().attr("href").unwrap_or(""), Some(base)) {
            if page_allowed(&u) && !out.contains(&u) {
                out.push(u);
            }
        }
    }
    out
}

/// `url(...)` references inside a stylesheet, resolved against the stylesheet URL.
pub fn css_urls(css: &str, base: &Url) -> Vec<Url> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"url\(\s*['"]?([^'")]+?)['"]?\s*\)"#).unwrap());
    let mut out: Vec<Url> = Vec::new();
    for c in re.captures_iter(css) {
        if let Some(u) = normalize(&c[1], Some(base)) {
            if asset_allowed(&u) && !out.contains(&u) {
                out.push(u);
            }
        }
    }
    out
}

/// Removes every script and script preload so the page is static, and adds a "home" button
/// that leads back to the offline app's own start page.
pub fn make_static(html: &str) -> String {
    static SCRIPT: OnceLock<Regex> = OnceLock::new();
    static PRELOAD: OnceLock<Regex> = OnceLock::new();
    static NOSCRIPT: OnceLock<Regex> = OnceLock::new();
    let script = SCRIPT.get_or_init(|| Regex::new(r"(?is)<script\b.*?</script\s*>").unwrap());
    let preload = PRELOAD.get_or_init(|| {
        Regex::new(r#"(?is)<link\b[^>]*\brel\s*=\s*"(?:modulepreload|preload|prefetch)"[^>]*\bas\s*=\s*"script"[^>]*>|<link\b[^>]*\brel\s*=\s*"modulepreload"[^>]*>"#).unwrap()
    });
    let noscript = NOSCRIPT.get_or_init(|| Regex::new(r"(?is)<noscript\b.*?</noscript\s*>").unwrap());
    let s = script.replace_all(html, "");
    let s = preload.replace_all(&s, "");
    let s = noscript.replace_all(&s, "");
    const BAR: &str = "<a href=\"https://app.local/index.html\" style=\"position:fixed;bottom:14px;inset-inline-end:14px;z-index:2147483647;background:#111;color:#fff;padding:10px 16px;border-radius:999px;font:600 14px system-ui,sans-serif;text-decoration:none;box-shadow:0 2px 10px rgba(0,0,0,.35)\">\u{0627}\u{0644}\u{0631}\u{0626}\u{064a}\u{0633}\u{064a}\u{0629} \u{00b7} Home</a>";
    match s.rfind("</body>") {
        Some(i) => format!("{}{}{}", &s[..i], BAR, &s[i..]),
        None => format!("{s}{BAR}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = include_str!("../tests/fixtures/listing_official_p2.html");
    const DETAIL: &str = include_str!("../tests/fixtures/server_detail.html");

    #[test]
    fn listing_total_and_page_size() {
        let l = parse_listing(LISTING);
        assert_eq!(l.total, Some(1208));
        assert_eq!(l.page_size, Some(30));
        assert!(l.cards.len() >= 25, "got {}", l.cards.len());
    }

    #[test]
    fn listing_first_card_fields() {
        let l = parse_listing(LISTING);
        let c = &l.cards[0];
        assert_eq!(c.path, "/servers/agilehero-io-docs-mcp");
        assert_eq!(c.name, "AgileHero");
        assert_eq!(c.category, "Productivity");
        assert!(c.description.starts_with("Run an agile workspace"));
        assert!(c.official);
    }

    #[test]
    fn listing_has_no_external_sponsor_cards() {
        let l = parse_listing(LISTING);
        assert!(l.cards.iter().all(|c| c.path.starts_with("/servers/")));
    }

    #[test]
    fn detail_fields() {
        let d = parse_detail(DETAIL);
        assert_eq!(d.name, "SlotDrop");
        assert_eq!(d.category, "Other");
        assert!(d.description.starts_with("Read-only casino maths"));
    }

    #[test]
    fn static_page_has_no_scripts_but_keeps_css() {
        let out = make_static(DETAIL);
        assert!(!out.to_ascii_lowercase().contains("<script"));
        assert!(!out.contains("modulepreload"));
        assert!(out.contains("globals-B_z_HUG1.css"));
        assert!(out.contains("https://app.local/index.html"));
    }

    #[test]
    fn assets_are_css_and_images_only() {
        let base = Url::parse("https://mcpservers.org/servers/slotdropapp-com").unwrap();
        let a = extract_assets(DETAIL, &base);
        let s: Vec<String> = a.iter().map(|u| u.to_string()).collect();
        assert!(s.contains(&"https://mcpservers.org/assets/globals-B_z_HUG1.css".to_string()));
        assert!(s.contains(&"https://mcpservers.org/icon.png".to_string()));
        assert!(s.iter().all(|u| !u.ends_with(".js")));
    }

    #[test]
    fn links_skip_languages_search_and_api() {
        let base = Url::parse("https://mcpservers.org/").unwrap();
        let l = extract_links(LISTING, &base);
        assert!(l.iter().all(|u| !u.path().starts_with("/de/") && !u.path().starts_with("/api/")));
        assert!(l.iter().any(|u| u.path() == "/official"));
    }

    #[test]
    fn normalize_keeps_only_page_query() {
        let u = normalize("https://www.mcpservers.org/official?page=3&utm=x#top", None).unwrap();
        assert_eq!(u.as_str(), "https://mcpservers.org/official?page=3");
        let first = normalize("https://mcpservers.org/official?page=1", None).unwrap();
        assert_eq!(first.as_str(), "https://mcpservers.org/official");
        assert!(normalize("https://example.com/x", None).is_none());
        let logo = normalize("https://mcpservers.org/api/logo?url=https%3A%2F%2Fa.io&size=64", None).unwrap();
        assert!(logo.query().unwrap().contains("size=64"));
    }

    #[test]
    fn css_url_extraction() {
        let base = Url::parse("https://mcpservers.org/assets/globals.css").unwrap();
        let v = css_urls("@font-face{src:url(./geist.woff2) format('woff2')} .a{background:url(data:image/png;base64,xx)}", &base);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].as_str(), "https://mcpservers.org/assets/geist.woff2");
    }

    #[test]
    fn locale_prefixes_are_skipped() {
        for p in ["/zh-CN/", "/ru/all", "/th/official", "/vi/", "/pt-BR/x"] {
            let u = Url::parse(&format!("https://mcpservers.org{p}")).unwrap();
            assert!(!page_allowed(&u), "{p}");
        }
        for p in ["/", "/all", "/official", "/servers/foo", "/category/ai"] {
            let u = Url::parse(&format!("https://mcpservers.org{p}")).unwrap();
            assert!(page_allowed(&u), "{p}");
        }
    }
}
