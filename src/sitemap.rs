//! Just enough sitemap parsing: the `<loc>` entries of a urlset or an index.

pub struct Sitemap {
    /// True when the entries are further sitemaps rather than pages.
    pub is_index: bool,
    pub locations: Vec<String>,
}

pub fn parse(xml: &str) -> Sitemap {
    let locations = xml
        .split("<loc>")
        .skip(1)
        .filter_map(|part| part.split_once("</loc>"))
        .map(|(raw, _)| {
            let raw = raw.trim();
            raw.strip_prefix("<![CDATA[")
                .and_then(|s| s.strip_suffix("]]>"))
                .unwrap_or(raw)
                .trim()
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&")
        })
        .collect();
    Sitemap {
        is_index: xml.contains("<sitemapindex"),
        locations,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urlset_with_entities_and_cdata() {
        let s = parse(
            "<urlset><url><loc> https://a.ir/?x=1&amp;y=2 </loc></url>\
             <url><loc><![CDATA[https://a.ir/ب]]></loc></url></urlset>",
        );
        assert!(!s.is_index);
        assert_eq!(s.locations, ["https://a.ir/?x=1&y=2", "https://a.ir/ب"]);
    }

    #[test]
    fn index_is_recognised() {
        let s =
            parse("<sitemapindex><sitemap><loc>https://a.ir/1.xml</loc></sitemap></sitemapindex>");
        assert!(s.is_index);
    }
}
