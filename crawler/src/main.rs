//! mcpmirror — builds an offline copy of mcpservers.org.
//!
//! Output layout (all paths relative to `--out`):
//!   manifest.json  canonical URL -> { f: stored file, t: content type }
//!   index.json     compact server index used by the app's native search
//!   files/xx/<hash>.<ext>
//!
//! Pages are stored without scripts (the site is server-rendered, so the HTML is complete);
//! stylesheets, images and fonts are stored next to them. The Android app serves every
//! request from this store and blocks the network.

mod parse;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use parse::{Card, Detail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use url::Url;

#[derive(Clone, Copy, ValueEnum, PartialEq, Eq, Debug)]
enum Scope {
    /// Static pages, topics, skills, and the servers linked from them (small, fast).
    Core,
    /// Core + every page of the "official" list and its servers.
    Official,
    /// Everything: all listing pages and every server in the sitemaps.
    All,
}

#[derive(Clone, Copy, ValueEnum, PartialEq, Eq, Debug)]
enum Via {
    /// Plain HTTP requests from this machine.
    Direct,
    /// Pages (HTML and sitemaps) go through the Firecrawl API; the key is read from FIRECRAWL_API_KEY.
    /// Stylesheets, images and fonts are still fetched directly.
    Firecrawl,
}

#[derive(Parser, Debug)]
#[command(about = "Build an offline mirror of mcpservers.org")]
struct Args {
    /// How pages are fetched. Use `firecrawl` when the site blocks this machine's address (HTTP 403).
    #[arg(long, value_enum, default_value = "direct")]
    via: Via,
    #[arg(long, default_value = "site")]
    out: PathBuf,
    #[arg(long, value_enum, default_value = "core")]
    scope: Scope,
    /// Parallel requests (be polite: keep this low).
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Pause before every network request, per worker.
    #[arg(long, default_value_t = 120)]
    delay_ms: u64,
    /// Stop after this many fetches (for testing).
    #[arg(long)]
    limit: Option<usize>,
    /// Abort when this many fetches in a row fail (the site is blocking us).
    #[arg(long, default_value_t = 40)]
    max_consecutive_failures: usize,
    /// Send requests to this origin instead of https://mcpservers.org (local testing only).
    #[arg(long)]
    origin: Option<Url>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Entry {
    f: String,
    t: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct IndexEntry {
    p: String,
    n: String,
    c: String,
    d: String,
    o: bool,
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Page,
    Asset,
    Css,
    Sitemap,
}

#[derive(Clone, Debug)]
struct Job {
    url: Url,
    kind: Kind,
}

struct Ctx {
    client: reqwest::Client,
    out: PathBuf,
    origin: Option<Url>,
    delay: Duration,
    scope: Scope,
    known: HashMap<String, Entry>,
    /// Set only with `--via firecrawl`. Never printed or logged.
    firecrawl_key: Option<String>,
}

#[derive(Default)]
struct Fetched {
    entry: Option<Entry>,
    jobs: Vec<Job>,
    cards: Vec<Card>,
    detail: Option<Detail>,
    from_cache: bool,
}

fn key(u: &Url) -> String {
    u.as_str().to_string()
}

fn canon(path: &str) -> Url {
    Url::parse(&format!("https://{}{}", parse::HOST, path)).expect("valid path")
}

fn ext_for(url: &Url, content_type: &str) -> &'static str {
    let ct = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match ct.as_str() {
        "text/html" => "html",
        "text/css" => "css",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/svg+xml" => "svg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "font/woff2" => "woff2",
        "font/woff" => "woff",
        "font/ttf" => "ttf",
        "font/otf" => "otf",
        _ => match url.path().rsplit('.').next().unwrap_or("") {
            "css" => "css",
            "png" => "png",
            "svg" => "svg",
            "ico" => "ico",
            "woff2" => "woff2",
            "woff" => "woff",
            "ttf" => "ttf",
            "jpg" | "jpeg" => "jpg",
            "webp" => "webp",
            "gif" => "gif",
            _ => "bin",
        },
    }
}

fn target_for(ctx: &Ctx, url: &Url) -> Url {
    match &ctx.origin {
        Some(o) => {
            let mut t = o.clone();
            t.set_path(url.path());
            t.set_query(url.query());
            t
        }
        None => url.clone(),
    }
}

async fn get(ctx: &Ctx, url: &Url) -> Result<(Vec<u8>, String)> {
    let target = target_for(ctx, url);
    let mut last = String::new();
    for attempt in 0..4u32 {
        tokio::time::sleep(ctx.delay).await;
        match ctx.client.get(target.clone()).send().await {
            Ok(r) => {
                let st = r.status();
                if st.is_success() {
                    let ct = r
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let b = r.bytes().await.context("reading body")?;
                    return Ok((b.to_vec(), ct));
                }
                if st.is_client_error() && st.as_u16() != 429 {
                    bail!("HTTP {st}");
                }
                last = format!("HTTP {st}");
                if let Some(secs) = r
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    tokio::time::sleep(Duration::from_secs(secs.min(60))).await;
                }
            }
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
    }
    bail!("giving up: {last}")
}

const FIRECRAWL_SCRAPE: &str = "https://api.firecrawl.dev/v2/scrape";

#[derive(Deserialize)]
struct FcResponse {
    success: Option<bool>,
    error: Option<String>,
    data: Option<FcData>,
}

#[derive(Deserialize)]
struct FcData {
    #[serde(rename = "rawHtml")]
    raw_html: Option<String>,
    metadata: Option<FcMeta>,
}

#[derive(Deserialize)]
struct FcMeta {
    #[serde(rename = "statusCode")]
    status_code: Option<u16>,
}

fn firecrawl_body(url: &Url) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "url": url.as_str(),
        "formats": ["rawHtml"],
        "onlyMainContent": false,
        // `basic` keeps the cost predictable (no automatic upgrade to a pricier proxy).
        "proxy": "basic",
        // Accept a copy up to 7 days old; the site changes slowly.
        "maxAge": 604_800_000u64,
        "timeout": 60_000,
    }))
    .expect("static JSON")
}

/// Extracts the page HTML from a successful Firecrawl response body.
fn parse_firecrawl(body: &[u8]) -> Result<Vec<u8>> {
    let r: FcResponse = serde_json::from_slice(body).context("Firecrawl returned a non-JSON body")?;
    if r.success == Some(false) {
        bail!("Firecrawl error: {}", r.error.unwrap_or_default());
    }
    let data = r.data.context("Firecrawl response has no data")?;
    if let Some(code) = data.metadata.and_then(|m| m.status_code) {
        if code >= 400 {
            bail!("HTTP {code} (page status reported by Firecrawl)");
        }
    }
    match data.raw_html {
        Some(h) if !h.is_empty() => Ok(h.into_bytes()),
        _ => bail!("Firecrawl returned no rawHtml"),
    }
}

async fn get_firecrawl(ctx: &Ctx, key: &str, url: &Url) -> Result<(Vec<u8>, String)> {
    let body = firecrawl_body(url);
    let mut last = String::new();
    for attempt in 0..4u32 {
        tokio::time::sleep(ctx.delay).await;
        let sent = ctx
            .client
            .post(FIRECRAWL_SCRAPE)
            .bearer_auth(key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.clone())
            .send()
            .await;
        match sent {
            Ok(r) => {
                let st = r.status();
                let retry_after = r
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok());
                let bytes = r.bytes().await.context("reading Firecrawl response")?;
                if st.is_success() {
                    return parse_firecrawl(&bytes).map(|b| (b, "text/html; charset=utf-8".to_string()));
                }
                if st.as_u16() == 401 || st.as_u16() == 402 {
                    // Bad key or out of credits: retrying cannot help.
                    bail!("Firecrawl HTTP {st} (check FIRECRAWL_API_KEY and credits)");
                }
                if st.is_client_error() && st.as_u16() != 429 {
                    bail!("Firecrawl HTTP {st}");
                }
                last = format!("Firecrawl HTTP {st}");
                if let Some(secs) = retry_after {
                    tokio::time::sleep(Duration::from_secs(secs.min(60))).await;
                }
            }
            Err(e) => last = e.without_url().to_string(),
        }
        tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
    }
    bail!("giving up: {last}")
}

/// Pages and sitemaps use Firecrawl when it is enabled; everything else is fetched directly.
async fn fetch(ctx: &Ctx, url: &Url, page: bool) -> Result<(Vec<u8>, String)> {
    match (&ctx.firecrawl_key, page) {
        (Some(key), true) => get_firecrawl(ctx, key, url).await,
        _ => get(ctx, url).await,
    }
}

async fn store(ctx: &Ctx, url: &Url, bytes: &[u8], content_type: &str) -> Result<Entry> {
    let h = hex::encode(Sha256::digest(url.as_str().as_bytes()));
    let rel = format!("files/{}/{}.{}", &h[..2], &h[..40], ext_for(url, content_type));
    let path = ctx.out.join(&rel);
    tokio::fs::create_dir_all(path.parent().unwrap()).await?;
    tokio::fs::write(&path, bytes).await?;
    Ok(Entry { f: rel, t: content_type.to_string() })
}

async fn load_or_get(ctx: &Ctx, url: &Url, page: bool) -> Result<(Vec<u8>, String, bool)> {
    if let Some(e) = ctx.known.get(&key(url)) {
        if let Ok(b) = tokio::fs::read(ctx.out.join(&e.f)).await {
            return Ok((b, e.t.clone(), true));
        }
    }
    let (b, t) = fetch(ctx, url, page).await?;
    Ok((b, t, false))
}

fn pagination_wanted(scope: Scope, path: &str) -> bool {
    match scope {
        Scope::Core => false,
        Scope::Official => path == "/official",
        Scope::All => path == "/official" || path == "/all" || path.starts_with("/category/"),
    }
}

fn asset_job(u: Url) -> Job {
    let kind = if u.path().ends_with(".css") { Kind::Css } else { Kind::Asset };
    Job { url: u, kind }
}

async fn process(ctx: &Ctx, job: &Job) -> Result<Fetched> {
    let mut out = Fetched::default();
    match job.kind {
        Kind::Sitemap => {
            let (b, _) = fetch(ctx, &job.url, true).await?;
            let xml = String::from_utf8_lossy(&b);
            let re = regex::Regex::new(r"<loc>\s*([^<\s]+)\s*</loc>")?;
            for c in re.captures_iter(&xml) {
                let raw = c[1].replace("&amp;", "&");
                let Some(u) = parse::normalize(&raw, None) else { continue };
                if u.path().ends_with(".xml") {
                    let is_servers = u.path().starts_with("/sitemaps/servers/");
                    if !is_servers || ctx.scope == Scope::All {
                        out.jobs.push(Job { url: u, kind: Kind::Sitemap });
                    }
                } else if parse::page_allowed(&u) {
                    out.jobs.push(Job { url: u, kind: Kind::Page });
                }
            }
        }
        Kind::Css => {
            let (b, t, cached) = load_or_get(ctx, &job.url, false).await?;
            let css = String::from_utf8_lossy(&b);
            for u in parse::css_urls(&css, &job.url) {
                out.jobs.push(asset_job(u));
            }
            out.entry = Some(if cached { ctx.known[&key(&job.url)].clone() } else { store(ctx, &job.url, &b, &t).await? });
            out.from_cache = cached;
        }
        Kind::Asset => {
            let (b, t, cached) = load_or_get(ctx, &job.url, false).await?;
            out.entry = Some(if cached { ctx.known[&key(&job.url)].clone() } else { store(ctx, &job.url, &b, &t).await? });
            out.from_cache = cached;
        }
        Kind::Page => {
            let (b, _t, cached) = load_or_get(ctx, &job.url, true).await?;
            let html = String::from_utf8_lossy(&b).into_owned();
            let path = job.url.path().to_string();
            let is_detail = path.starts_with("/servers/");
            if is_detail && !cached {
                out.detail = Some(parse::parse_detail(&html));
            }
            let listing = parse::parse_listing(&html);
            let first_page = job.url.query().is_none();
            if let (true, Some(total), Some(size)) = (first_page, listing.total, listing.page_size) {
                if pagination_wanted(ctx.scope, &path) && size > 0 {
                    let pages = total.div_ceil(size);
                    for p in 2..=pages {
                        let mut u = job.url.clone();
                        u.query_pairs_mut().append_pair("page", &p.to_string());
                        out.jobs.push(Job { url: u, kind: Kind::Page });
                    }
                }
            }
            out.cards = listing.cards;
            for c in &out.cards {
                out.jobs.push(Job { url: canon(&c.path), kind: Kind::Page });
            }
            if !is_detail {
                for u in parse::extract_links(&html, &job.url) {
                    out.jobs.push(Job { url: u, kind: Kind::Page });
                }
            }
            for u in parse::extract_assets(&html, &job.url) {
                out.jobs.push(asset_job(u));
            }
            out.entry = Some(if cached {
                ctx.known[&key(&job.url)].clone()
            } else {
                let stat = parse::make_static(&html);
                store(ctx, &job.url, stat.as_bytes(), "text/html; charset=utf-8").await?
            });
            out.from_cache = cached;
        }
    }
    Ok(out)
}

fn merge_index(index: &mut HashMap<String, IndexEntry>, cards: &[Card]) {
    for c in cards {
        let e = index.entry(c.path.clone()).or_insert_with(|| IndexEntry { p: c.path.clone(), ..Default::default() });
        if !c.name.is_empty() {
            e.n = c.name.clone();
        }
        if !c.category.is_empty() {
            e.c = c.category.clone();
        }
        if !c.description.is_empty() {
            e.d = c.description.clone();
        }
        e.o |= c.official;
    }
}

fn merge_detail(index: &mut HashMap<String, IndexEntry>, path: &str, d: &Detail) {
    let e = index.entry(path.to_string()).or_insert_with(|| IndexEntry { p: path.to_string(), ..Default::default() });
    if e.n.is_empty() {
        e.n = d.name.clone();
    }
    if e.c.is_empty() {
        e.c = d.category.clone();
    }
    if e.d.is_empty() {
        e.d = d.description.clone();
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(p: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    std::fs::create_dir_all(&args.out)?;

    let known: BTreeMap<String, Entry> = read_json(&args.out.join("manifest.json")).unwrap_or_default();
    let prev_index: Vec<IndexEntry> = read_json(&args.out.join("index.json")).unwrap_or_default();
    let mut index: HashMap<String, IndexEntry> = prev_index.into_iter().map(|e| (e.p.clone(), e)).collect();
    let mut manifest: BTreeMap<String, Entry> = BTreeMap::new();

    let firecrawl_key = if args.via == Via::Firecrawl {
        let k = std::env::var("FIRECRAWL_API_KEY").unwrap_or_default();
        if k.trim().is_empty() {
            bail!("--via firecrawl needs the FIRECRAWL_API_KEY environment variable (a GitHub Actions secret)");
        }
        Some(k.trim().to_string())
    } else {
        None
    };

    let ctx = Arc::new(Ctx {
        client: reqwest::Client::builder()
            .user_agent("mcpservers-offline-mirror/0.1 (personal offline copy; polite crawler)")
            // Firecrawl renders the page before answering, so it needs more time than a plain GET.
            .timeout(Duration::from_secs(if firecrawl_key.is_some() { 90 } else { 30 }))
            .build()?,
        firecrawl_key,
        out: args.out.clone(),
        origin: args.origin.clone(),
        delay: Duration::from_millis(args.delay_ms),
        scope: args.scope,
        known: known.into_iter().collect(),
    });

    let mut frontier: VecDeque<Job> = VecDeque::new();
    let mut seen: HashSet<String> = HashSet::new();
    let enqueue = |frontier: &mut VecDeque<Job>, seen: &mut HashSet<String>, job: Job| {
        if seen.insert(format!("{:?}:{}", matches!(job.kind, Kind::Sitemap), key(&job.url))) {
            frontier.push_back(job);
        }
    };

    for p in ["/", "/official", "/all", "/topics", "/agent-skills", "/webmcp", "/remote-mcp-servers", "/clients", "/advertise", "/submit"] {
        enqueue(&mut frontier, &mut seen, Job { url: canon(p), kind: Kind::Page });
    }
    for s in ["static", "priority-servers", "skills", "remote-mcp-servers"] {
        enqueue(&mut frontier, &mut seen, Job { url: canon(&format!("/sitemaps/{s}.xml")), kind: Kind::Sitemap });
    }
    if args.scope == Scope::All {
        enqueue(&mut frontier, &mut seen, Job { url: canon("/sitemap.xml"), kind: Kind::Sitemap });
    }

    let mut set: JoinSet<(Job, Result<Fetched>)> = JoinSet::new();
    let (mut started, mut done, mut cached_hits) = (0usize, 0usize, 0usize);
    let mut failed: Vec<String> = Vec::new();
    let (mut consecutive_failures, mut aborted) = (0usize, false);

    loop {
        while set.len() < args.concurrency.max(1) {
            let Some(job) = frontier.pop_front() else { break };
            if args.limit.is_some_and(|l| started >= l) {
                frontier.clear();
                break;
            }
            started += 1;
            let ctx = ctx.clone();
            set.spawn(async move {
                let r = process(&ctx, &job).await;
                (job, r)
            });
        }
        let Some(joined) = set.join_next().await else { break };
        let (job, res) = joined?;
        done += 1;
        let res_ok = res.is_ok();
        // Only page/sitemap failures mean "the site is blocking us". A missing stylesheet or image
        // is recorded in failed.txt but must not abort a long, paid crawl.
        let is_page = matches!(job.kind, Kind::Page | Kind::Sitemap);
        match res {
            Ok(f) => {
                if let Some(e) = f.entry {
                    manifest.insert(key(&job.url), e);
                }
                if f.from_cache {
                    cached_hits += 1;
                }
                merge_index(&mut index, &f.cards);
                if let Some(d) = &f.detail {
                    merge_detail(&mut index, job.url.path(), d);
                }
                for j in f.jobs {
                    enqueue(&mut frontier, &mut seen, j);
                }
            }
            Err(e) => {
                if is_page {
                    consecutive_failures += 1;
                }
                if failed.len() < 25 {
                    eprintln!("FAIL {} -> {e:#}", job.url);
                }
                failed.push(format!("{}\t{e:#}", job.url));
            }
        }
        if res_ok && is_page {
            consecutive_failures = 0;
        }
        if consecutive_failures >= args.max_consecutive_failures {
            eprintln!("aborting: {consecutive_failures} consecutive failures (site is blocking or unreachable)");
            frontier.clear();
            set.abort_all();
            aborted = true;
            break;
        }
        if done % 200 == 0 {
            eprintln!("[{done}] queued={} stored={} failed={} cached={cached_hits}", frontier.len(), manifest.len(), failed.len());
        }
    }

    // Keep only index entries whose page was actually stored.
    let mut entries: Vec<IndexEntry> = index
        .into_values()
        .filter(|e| manifest.contains_key(&key(&canon(&e.p))))
        .collect();
    entries.sort_by(|a, b| a.n.to_lowercase().cmp(&b.n.to_lowercase()).then(a.p.cmp(&b.p)));

    std::fs::write(args.out.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    std::fs::write(args.out.join("index.json"), serde_json::to_vec(&entries)?)?;
    std::fs::write(args.out.join("failed.txt"), failed.join("\n"))?;

    let pages = manifest.keys().filter(|k| !k.contains("/assets/") && !k.contains("/api/logo")).count();
    eprintln!(
        "done: {} stored files ({} pages-ish), {} servers indexed, {} failed, scope={:?}",
        manifest.len(),
        pages,
        entries.len(),
        failed.len(),
        args.scope
    );
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    for f in &failed {
        let r = f.split('\t').nth(1).unwrap_or("?");
        *reasons.entry(r.chars().take(80).collect()).or_default() += 1;
    }
    for (r, n) in &reasons {
        eprintln!("failure reason x{n}: {r}");
    }
    if aborted {
        bail!("aborted after repeated failures; see the reasons above");
    }
    if manifest.is_empty() {
        bail!("nothing was stored; check network access");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firecrawl_ok_returns_raw_html() {
        let body = br#"{"success":true,"data":{"rawHtml":"<html>hi</html>","metadata":{"statusCode":200}}}"#;
        assert_eq!(parse_firecrawl(body).unwrap(), b"<html>hi</html>");
    }

    #[test]
    fn firecrawl_reports_blocked_page_status() {
        let body = br#"{"success":true,"data":{"rawHtml":"<html>denied</html>","metadata":{"statusCode":403}}}"#;
        let e = parse_firecrawl(body).unwrap_err().to_string();
        assert!(e.contains("403"), "{e}");
    }

    #[test]
    fn firecrawl_error_and_empty_bodies_fail() {
        assert!(parse_firecrawl(br#"{"success":false,"error":"nope"}"#).is_err());
        assert!(parse_firecrawl(br#"{"success":true,"data":{"metadata":{"statusCode":200}}}"#).is_err());
        assert!(parse_firecrawl(b"not json").is_err());
    }

    #[test]
    fn firecrawl_request_body_is_basic_proxy_raw_html() {
        let v: serde_json::Value = serde_json::from_slice(&firecrawl_body(&canon("/official"))).unwrap();
        assert_eq!(v["url"], "https://mcpservers.org/official");
        assert_eq!(v["formats"][0], "rawHtml");
        assert_eq!(v["proxy"], "basic");
    }
}
