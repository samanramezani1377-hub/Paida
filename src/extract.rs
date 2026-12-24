//! HTML to searchable fields. Raw HTML is never stored.

use std::collections::BTreeSet;

use encoding_rs::{Encoding, UTF_8};
use scraper::{ElementRef, Html, Node, Selector};
use url::Url;

use crate::fresh;
use crate::normalize::for_query;
use crate::store::now;

pub const MAX_TEXT_CHARS: usize = 100_000;
const MAX_LINKS: usize = 300;
const MAX_ANCHOR_CHARS: usize = 100;
/// A marked main area shorter than this is not trusted to be the content.
const MIN_MAIN_CHARS: usize = 200;
/// Link texts that say nothing about the target.
const GENERIC_ANCHORS: [&str; 12] = [
    "اینجا",
    "کلیک کنید",
    "ادامه مطلب",
    "ادامه",
    "بیشتر",
    "مشاهده",
    "مشاهده بیشتر",
    "منبع",
    "لینک",
    "سایت",
    "صفحه اصلی",
    "click here",
];

#[derive(Debug, Default)]
pub struct Page {
    pub title: String,
    pub description: String,
    pub text: String,
    pub links: Vec<Url>,
    /// Links to other hosts outside menus, footers and sidebars.
    pub ext_links: usize,
    /// Links to other hosts with the words used for them.
    pub anchors: Vec<(Url, String)>,
    /// Publication or last change date, in days since the Unix epoch.
    pub published: Option<i64>,
    pub is_news: bool,
    pub js_rendered: bool,
    /// Other hosts the page loads scripts, styles, images or frames from.
    pub external_assets: BTreeSet<String>,
    pub noindex: bool,
    pub nofollow: bool,
    /// The address the page names as its own, when it can be trusted.
    pub canonical: Option<Url>,
}

impl Page {
    fn apply_directives(&mut self, list: &str) {
        // Whole directives only: "max-image-preview:none" is not "none".
        for directive in list.to_ascii_lowercase().split(',').map(str::trim) {
            self.noindex |= matches!(directive, "noindex" | "none");
            self.nofollow |= matches!(directive, "nofollow" | "none");
        }
    }

    /// An `X-Robots-Tag` value, which may be addressed to one crawler.
    pub fn apply_robots_header(&mut self, value: &str) {
        let mut list = value.trim();
        if let Some((name, rest)) = list.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let directive_with_value =
                name.contains(',') || name.starts_with("max-") || name == "unavailable_after";
            if !directive_with_value {
                if name != "paidabot" {
                    return;
                }
                list = rest;
            }
        }
        self.apply_directives(list);
        if self.nofollow {
            self.links.clear();
            self.ext_links = 0;
            self.anchors.clear();
        }
    }
}

/// Older Persian sites still use windows-1256.
pub fn decode(body: &[u8], charset: Option<&str>) -> String {
    let head = String::from_utf8_lossy(&body[..body.len().min(2048)]).to_ascii_lowercase();
    let meta = head.split("charset=").nth(1).map(|s| {
        s.trim_start_matches(['"', '\''])
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect::<String>()
    });
    let encoding = charset
        .map(str::to_string)
        .or(meta)
        .and_then(|c| Encoding::for_label(c.as_bytes()))
        .unwrap_or(UTF_8);
    encoding.decode(body).0.into_owned()
}

fn selector(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Menus, sidebars, ads and other non-editorial page chrome.
fn is_boilerplate(node: ego_tree::NodeRef<Node>) -> bool {
    let Some(e) = node.value().as_element() else {
        return false;
    };
    match e.name() {
        "script" | "style" | "noscript" | "template" | "nav" | "footer" | "aside" | "svg"
        | "select" | "button" => return true,
        // The header of an article holds its heading; the page header does not.
        "header" => {
            return !node.ancestors().any(|a| {
                a.value()
                    .as_element()
                    .is_some_and(|e| matches!(e.name(), "article" | "main"))
            });
        }
        // Wrappers around the whole page carry all sorts of class names.
        "html" | "body" | "main" | "article" => return false,
        _ => {}
    }
    if matches!(
        e.attr("role"),
        Some("navigation" | "banner" | "complementary" | "contentinfo")
    ) {
        return true;
    }
    // Whole names only: "has-sidebar" wraps the content too.
    e.attr("class")
        .into_iter()
        .chain(e.attr("id"))
        .flat_map(str::split_whitespace)
        .map(|name| name.to_ascii_lowercase())
        .any(|name| {
            matches!(
                name.as_str(),
                "sidebar"
                    | "widget-area"
                    | "breadcrumb"
                    | "breadcrumbs"
                    | "site-header"
                    | "site-footer"
                    | "site-navigation"
                    | "primary-navigation"
                    | "secondary-navigation"
                    | "mobile-navigation"
                    | "mobile-menu"
                    | "desktop-menu"
                    | "cookie-banner"
                    | "cookie-notice"
                    | "cookie-consent"
                    | "advertisement"
                    | "advertising"
                    | "ad-container"
                    | "ad-wrapper"
                    | "adsbygoogle"
                    | "social-share"
                    | "share-buttons"
                    | "related-posts"
                    | "related-content"
                    | "recommended-posts"
                    | "newsletter"
                    | "newsletter-box"
                    | "popup"
                    | "modal"
                    | "sticky-header"
            )
        })
}

/// The text of the marked main area if there is a usable one, else of the body
/// without its repeated parts.
fn main_text(doc: &Html) -> String {
    for css in ["[itemprop=articleBody]", "main", "[role=main]", "article"] {
        let selector = selector(css);
        let mut found = doc.select(&selector);
        // Several matches are a listing, not one main area.
        if let (Some(area), None) = (found.next(), found.next()) {
            let text = visible_text(area);
            if text.chars().count() >= MIN_MAIN_CHARS {
                return text;
            }
        }
    }
    doc.select(&selector("body"))
        .next()
        .map(visible_text)
        .unwrap_or_default()
}

/// The words of a link, or else its title or the description of its image.
fn anchor_text(a: ElementRef) -> Option<String> {
    let mut text = squash(&a.text().collect::<Vec<_>>().join(" "));
    if text.is_empty() {
        let image = selector("img[alt]");
        let alt = a.select(&image).next().and_then(|i| i.value().attr("alt"));
        text = squash(a.value().attr("title").or(alt).unwrap_or(""));
    }
    let words = for_query(&text).join(" ");
    let useless = words.chars().count() < 2
        || text.chars().count() > MAX_ANCHOR_CHARS
        || text.contains("://")
        || text.contains("www.")
        || GENERIC_ANCHORS
            .iter()
            .any(|g| for_query(g).join(" ") == words);
    (!useless).then_some(text)
}

/// The first quoted value that follows `"key":` in a JSON-LD block.
fn json_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let (_, rest) = json.split_once(&format!("\"{key}\""))?;
    let rest = rest.trim_start().strip_prefix(':')?;
    rest.trim_start().strip_prefix('"')?.split('"').next()
}

/// The latest publication or change date the page states about itself.
fn published_day(doc: &Html) -> Option<i64> {
    let mut days = Vec::new();
    let metas = selector(
        "meta[property='article:published_time'], meta[property='article:modified_time'], \
         meta[property='og:updated_time'], [itemprop=datePublished], [itemprop=dateModified]",
    );
    for el in doc.select(&metas) {
        let value = el
            .value()
            .attr("content")
            .or_else(|| el.value().attr("datetime"));
        days.extend(value.and_then(fresh::parse_date));
    }
    for script in doc.select(&selector("script[type='application/ld+json']")) {
        let json: String = script.text().collect();
        for key in ["datePublished", "dateModified"] {
            days.extend(json_value(&json, key).and_then(fresh::parse_date));
        }
    }
    // A date in the future is a mistake or an event, not a publication.
    let tomorrow = now() / 86_400 + 1;
    days.into_iter().filter(|d| *d <= tomorrow).max()
}

/// Iterative walk, so deeply nested hostile HTML cannot overflow the stack.
fn visible_text(root: ElementRef) -> String {
    let mut out = String::new();
    let mut stack: Vec<_> = vec![*root];
    while let Some(node) = stack.pop() {
        // The chosen root itself is always read.
        if node.id() != root.id() && is_boilerplate(node) {
            continue;
        }
        match node.value() {
            Node::Text(t) => {
                out.push_str(t);
                out.push(' ');
                if out.len() > MAX_TEXT_CHARS * 4 {
                    break;
                }
            }
            _ => {
                let children: Vec<_> = node.children().collect();
                stack.extend(children.into_iter().rev());
            }
        }
    }
    squash(&out).chars().take(MAX_TEXT_CHARS).collect()
}

pub fn normalize_url(mut url: Url) -> Url {
    url.set_fragment(None);
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let noisy = |key: &str| {
        let key = key.to_ascii_lowercase();
        key.starts_with("utm_")
            || matches!(
                key.as_str(),
                "fbclid"
                    | "gclid"
                    | "yclid"
                    | "mc_cid"
                    | "mc_eid"
                    | "ref_src"
                    | "sessionid"
                    | "session_id"
                    | "sid"
                    | "phpsessid"
                    | "orderby"
                    | "sort"
                    | "sort_by"
                    | "filter"
                    | "facet"
                    | "facets"
                    | "min_price"
                    | "max_price"
                    | "view"
            )
            || key.starts_with("filter_")
            || key.starts_with("attribute_")
            || key.starts_with("facet_")
    };
    let kept: Vec<(String, String)> = if pairs.len() > 12 {
        Vec::new()
    } else {
        pairs.into_iter().filter(|(k, _)| !noisy(k)).collect()
    };
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    url
}

fn is_news_json(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(items) => items.iter().any(is_news_json),
        serde_json::Value::Object(map) => {
            let is_article = map.get("@type").is_some_and(|kind| {
                let matches_news = |s: &str| {
                    matches!(
                        s,
                        "NewsArticle"
                            | "ReportageNewsArticle"
                            | "AnalysisNewsArticle"
                            | "LiveBlogPosting"
                    )
                };
                kind.as_str().is_some_and(matches_news)
                    || kind.as_array().is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item.as_str().is_some_and(matches_news))
                    })
            });
            is_article || map.get("@graph").is_some_and(is_news_json)
        }
        _ => false,
    }
}

pub fn extract(base: &Url, html: &str) -> Page {
    let doc = Html::parse_document(html);
    let mut page = Page::default();

    if let Some(t) = doc.select(&selector("title")).next() {
        page.title = squash(&t.text().collect::<String>());
    }
    for meta in doc.select(&selector("meta[name][content]")) {
        let name = meta.value().attr("name").unwrap_or("").to_ascii_lowercase();
        let content = meta.value().attr("content").unwrap_or("");
        if name == "description" {
            page.description = squash(content).chars().take(500).collect();
        } else if name == "robots" || name == "paidabot" {
            page.apply_directives(content);
        }
    }
    page.text = main_text(&doc);
    page.published = published_day(&doc);
    page.is_news = doc
        .select(&selector("script[type='application/ld+json']"))
        .any(|script| {
            let raw = script.text().collect::<String>();
            serde_json::from_str::<serde_json::Value>(&raw).is_ok_and(|value| is_news_json(&value))
        });

    let script_count = doc
        .select(&selector("script[src], script[type='module']"))
        .count();
    let app_mount = doc
        .select(&selector(
            "#app, #root, #__next, #__nuxt, [data-reactroot], [ng-version]",
        ))
        .next()
        .is_some();
    page.js_rendered =
        page.text.chars().count() < 80 && script_count > 0 && (app_mount || script_count >= 3);

    let base = doc
        .select(&selector("base[href]"))
        .next()
        .and_then(|b| base.join(b.value().attr("href")?).ok())
        .unwrap_or_else(|| base.clone());

    page.canonical = doc
        .select(&selector("link[rel=canonical][href]"))
        .next()
        .and_then(|l| base.join(l.value().attr("href")?).ok())
        .map(normalize_url)
        // Pointing every page at the home page is a common site mistake.
        .filter(|c| c.path() != "/" || c.query().is_some() || base.path() == "/");

    let mut seen = BTreeSet::new();
    for a in doc.select(&selector("a[href]")) {
        if page.nofollow || page.links.len() >= MAX_LINKS {
            break;
        }
        let Some(url) = a.value().attr("href").and_then(|h| base.join(h).ok()) else {
            continue;
        };
        let url = normalize_url(url);
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        // Paid and user-posted links say nothing trustworthy about the target.
        let vouched = !a.value().attr("rel").is_some_and(|rel| {
            rel.split_whitespace().any(|r| {
                ["nofollow", "sponsored", "ugc"]
                    .iter()
                    .any(|v| r.eq_ignore_ascii_case(v))
            })
        });
        if vouched
            && url.host_str() != base.host_str()
            && page.anchors.len() < MAX_LINKS
            && let Some(text) = anchor_text(a)
        {
            page.anchors.push((url.clone(), text));
        }
        if seen.insert(url.to_string()) {
            if url.host_str() != base.host_str() && !a.ancestors().any(is_boilerplate) {
                page.ext_links += 1;
            }
            page.links.push(url);
        }
    }

    let assets = selector("script[src], img[src], iframe[src], link[rel=stylesheet][href]");
    for el in doc.select(&assets) {
        let src = el.value().attr("src").or_else(|| el.value().attr("href"));
        if let Some(host) = src
            .and_then(|s| base.join(s).ok())
            .and_then(|u| u.host_str().map(str::to_string))
            && Some(host.as_str()) != base.host_str()
        {
            page.external_assets.insert(host);
        }
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tracking_and_faceted_query_parameters() {
        let url =
            Url::parse("https://shop.ir/item/1?utm_source=x&filter_color=red&size=xl&gclid=y")
                .unwrap();
        assert_eq!(
            normalize_url(url).as_str(),
            "https://shop.ir/item/1?size=xl"
        );
        let url = Url::parse(
            "https://shop.ir/item/1?a=1&b=2&c=3&d=4&e=5&f=6&g=7&h=8&i=9&j=10&k=11&l=12&m=13",
        )
        .unwrap();
        assert_eq!(normalize_url(url).as_str(), "https://shop.ir/item/1");
    }

    #[test]
    fn extracts_fields_and_skips_scripts() {
        let base = Url::parse("https://a.ir/x/").unwrap();
        let p = extract(
            &base,
            r#"<title> تشک  طبی </title><meta name="description" content="خرید">
            <body><nav>منو</nav><p>متن اصلی</p><script>bad()</script>
            <a href="y?utm_source=z#top">y</a><a href="mailto:a@b.ir">m</a>
            <script src="https://cdn.example.com/a.js"></script></body>"#,
        );
        assert_eq!(p.title, "تشک طبی");
        assert_eq!(p.text, "متن اصلی y m");
        assert_eq!(p.links.len(), 1);
        assert_eq!(p.links[0].as_str(), "https://a.ir/x/y");
        assert!(p.external_assets.contains("cdn.example.com"));
    }

    #[test]
    fn main_content_leaves_out_menus_and_sidebars() {
        let base = Url::parse("https://a.ir/").unwrap();
        let p = extract(
            &base,
            r#"<body class="has-sidebar"><header>سربرگ</header><aside>کنار</aside>
            <div class="sidebar">ستون</div><div role="navigation">منو</div><p>متن</p></body>"#,
        );
        assert_eq!(p.text, "متن");
        let long = "کلمه ".repeat(60);
        let p = extract(
            &base,
            &format!("<body><div>تبلیغ</div><main><header>عنوان</header>{long}</main></body>"),
        );
        assert!(p.text.starts_with("عنوان"));
        assert!(!p.text.contains("تبلیغ"));
    }

    #[test]
    fn wrappers_with_widget_or_sidebar_in_their_names_keep_their_text() {
        let base = Url::parse("https://a.ir/").unwrap();
        let p = extract(
            &base,
            r#"<body><div class="no-sidebar"><div class="elementor-widget elementor-widget-text-editor">
            <div class="elementor-widget-container"><p>متن اصلی</p></div></div></div>
            <div class="has-sidebar"><p>ادامه</p></div><div class="widget-area">کنار</div></body>"#,
        );
        assert_eq!(p.text, "متن اصلی ادامه");
    }

    #[test]
    fn identifies_schema_org_news_articles_but_not_generic_articles() {
        let base = Url::parse("https://news.example.ir/story/1").unwrap();
        let news = extract(
            &base,
            r#"<script type="application/ld+json">{"@context":"https://schema.org","@type":"NewsArticle","headline":"خبر امروز"}</script><title>خبر امروز</title><p>متن خبر</p>"#,
        );
        assert!(news.is_news);
        let article = extract(
            &base,
            r#"<script type="application/ld+json">{"@context":"https://schema.org","@type":"Article","headline":"مقاله آموزشی"}</script><title>مقاله آموزشی</title><p>متن مقاله</p>"#,
        );
        assert!(!article.is_news);
    }

    #[test]
    fn detects_javascript_application_shell_without_claiming_to_render_it() {
        let base = Url::parse("https://a.ir/").unwrap();
        let shell = extract(
            &base,
            r#"<title>Video</title><div id="app"></div>
            <script src="/runtime.js"></script><script src="/app.js"></script>"#,
        );
        assert!(shell.js_rendered);
        let ordinary = extract(&base, "<title>خبر</title><p>متن کوتاه</p>");
        assert!(!ordinary.js_rendered);
    }

    #[test]
    fn anchors_and_publication_date() {
        let base = Url::parse("https://a.ir/").unwrap();
        let p = extract(
            &base,
            r#"<meta property="article:published_time" content="2024-01-02T10:00:00Z">
            <script type="application/ld+json">{"dateModified": "2024-01-05"}</script>
            <a href="https://b.ir/">فروشگاه کتاب</a><a href="https://c.ir/">اینجا</a>
            <a href="https://d.ir/" rel="sponsored">تبلیغ کتاب</a><a href="/x">داخلی</a>"#,
        );
        assert_eq!(p.anchors.len(), 1);
        assert_eq!(p.anchors[0].1, "فروشگاه کتاب");
        assert_eq!(p.links.len(), 4);
        assert_eq!(p.published, fresh::parse_date("2024-01-05"));
    }

    #[test]
    fn robots_directives_are_matched_whole() {
        let base = Url::parse("https://a.ir/").unwrap();
        let meta = |c: &str| extract(&base, &format!(r#"<meta name="robots" content="{c}">"#));
        assert!(!meta("index, max-image-preview:none").noindex);
        assert!(meta("NOINDEX, follow").noindex);
        assert!(meta("none").nofollow);
    }

    #[test]
    fn robots_header_and_canonical() {
        let base = Url::parse("https://a.ir/x?ref=1").unwrap();
        let page = |header: &str| {
            let mut p = extract(
                &base,
                r#"<link rel="canonical" href="/x"><a href="/y">y</a>"#,
            );
            p.apply_robots_header(header);
            p
        };
        assert_eq!(page("all").canonical.unwrap().as_str(), "https://a.ir/x");
        assert!(page("noindex").noindex);
        assert!(page("PaidaBot: noindex").noindex);
        assert!(!page("googlebot: noindex").noindex);
        assert!(!page("max-snippet: -1").noindex);
        assert!(page("nofollow").links.is_empty());
        let home = extract(&base, r#"<link rel="canonical" href="/">"#);
        assert!(home.canonical.is_none());
    }

    #[test]
    fn decodes_windows_1256() {
        let (bytes, _, _) = encoding_rs::WINDOWS_1256.encode("سلام");
        assert_eq!(decode(&bytes, Some("windows-1256")), "سلام");
    }
}
