//! HTML to searchable fields. Raw HTML is never stored.

use std::collections::BTreeSet;

use encoding_rs::{Encoding, UTF_8};
use scraper::{ElementRef, Html, Node, Selector};
use url::Url;

pub const MAX_TEXT_CHARS: usize = 100_000;
const MAX_LINKS: usize = 300;

#[derive(Debug, Default)]
pub struct Page {
    pub title: String,
    pub description: String,
    pub text: String,
    pub links: Vec<Url>,
    /// Other hosts the page loads scripts, styles, images or frames from.
    pub external_assets: BTreeSet<String>,
    pub noindex: bool,
    pub nofollow: bool,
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

/// Iterative walk, so deeply nested hostile HTML cannot overflow the stack.
fn visible_text(root: ElementRef) -> String {
    let mut out = String::new();
    let mut stack: Vec<_> = vec![*root];
    while let Some(node) = stack.pop() {
        match node.value() {
            Node::Text(t) => {
                out.push_str(t);
                out.push(' ');
                if out.len() > MAX_TEXT_CHARS * 4 {
                    break;
                }
            }
            Node::Element(e)
                if matches!(
                    e.name(),
                    "script" | "style" | "noscript" | "template" | "nav" | "footer" | "svg"
                ) => {}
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
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !(k.starts_with("utm_") || k == "fbclid" || k == "gclid"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    url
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
            // Whole directives only: "max-image-preview:none" is not "none".
            for directive in content.to_ascii_lowercase().split(',').map(str::trim) {
                page.noindex |= matches!(directive, "noindex" | "none");
                page.nofollow |= matches!(directive, "nofollow" | "none");
            }
        }
    }
    if let Some(body) = doc.select(&selector("body")).next() {
        page.text = visible_text(body);
    }

    let base = doc
        .select(&selector("base[href]"))
        .next()
        .and_then(|b| base.join(b.value().attr("href")?).ok())
        .unwrap_or_else(|| base.clone());

    let mut seen = BTreeSet::new();
    for a in doc.select(&selector("a[href]")) {
        if page.nofollow || page.links.len() >= MAX_LINKS {
            break;
        }
        let Some(url) = a.value().attr("href").and_then(|h| base.join(h).ok()) else {
            continue;
        };
        let url = normalize_url(url);
        if matches!(url.scheme(), "http" | "https") && seen.insert(url.to_string()) {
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
    fn robots_directives_are_matched_whole() {
        let base = Url::parse("https://a.ir/").unwrap();
        let meta = |c: &str| extract(&base, &format!(r#"<meta name="robots" content="{c}">"#));
        assert!(!meta("index, max-image-preview:none").noindex);
        assert!(meta("NOINDEX, follow").noindex);
        assert!(meta("none").nofollow);
    }

    #[test]
    fn decodes_windows_1256() {
        let (bytes, _, _) = encoding_rs::WINDOWS_1256.encode("سلام");
        assert_eq!(decode(&bytes, Some("windows-1256")), "سلام");
    }
}
