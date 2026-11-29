# MCP Servers Offline — خوادم MCP بدون إنترنت

Android app that bundles an offline copy of <https://mcpservers.org> and opens it without a network connection.
تطبيق أندرويد يحمل نسخة محلية من موقع mcpservers.org ويعمل دون إنترنت، بواجهة عربية وإنجليزية.

## How it works / كيف يعمل

1. **`crawler/`** (Rust) downloads the site: pages (stored without scripts — the site is server-rendered), CSS, images, fonts, and builds `index.json` for search.
   It respects `robots.txt` (no `/api/` except the logo endpoint, no `/search`), uses 4 parallel requests with a delay, and is resumable.
2. **`android/`** is a thin WebView shell. Every request is answered from the bundled files (`assets/site`); anything else is blocked. The app declares **no INTERNET permission**.
3. **`android/app/src/main/assets/app/index.html`** is the start page: bilingual (العربية / English, RTL), instant search, category filter, "official only".

## Scopes / النطاق

| scope | what is bundled |
|---|---|
| `core` | static pages, topics, skills, and the servers linked from them (small, minutes) |
| `official` | + every page of the *Official* list (~1,200 servers) |
| `all` | + every server in the sitemaps (9,800+ pages; long crawl, large APK) |

## Build / البناء

GitHub → **Actions → Build offline APK → Run workflow**, choose a scope. The APK is attached as a build artifact.
(The APK is signed with the debug key so it installs directly; it is for personal sideloading.)

Local crawl:

```bash
cd crawler
cargo test
cargo run --release -- --out ../android/app/src/main/assets/site --scope official
```

## Notes / ملاحظات

- Content belongs to mcpservers.org and the servers' authors; this is a personal offline copy. Ask the site owner before publishing the APK publicly.
- Descriptions are in English as on the site; the app interface is bilingual.
