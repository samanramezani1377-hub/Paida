//! Just enough sitemap parsing: the `<loc>` entries of a urlset or an index.

use std::borrow::Cow;
use std::io::Read;

use flate2::read::MultiGzDecoder;

/// Unpacks a `.gz` sitemap, keeping at most `limit` bytes so a small file
/// cannot fill the memory. Other bodies are returned as they are.
pub fn unpack(body: &[u8], limit: usize) -> Cow<'_, [u8]> {
    if !body.starts_with(&[0x1f, 0x8b]) {
        return Cow::Borrowed(body);
    }
    let mut out = Vec::new();
    // A damaged tail still leaves the entries read so far.
    let _ = MultiGzDecoder::new(body)
        .take(limit as u64)
        .read_to_end(&mut out);
    Cow::Owned(out)
}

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
    fn gzip_is_unpacked_up_to_the_limit() {
        use std::io::Write;

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(b"<urlset></urlset>").unwrap();
        let packed = gz.finish().unwrap();
        assert_eq!(&*unpack(&packed, 1000), b"<urlset></urlset>");
        assert_eq!(&*unpack(&packed, 7), b"<urlset");
        assert_eq!(&*unpack(b"plain", 2), b"plain");
    }

    #[test]
    fn index_is_recognised() {
        let s =
            parse("<sitemapindex><sitemap><loc>https://a.ir/1.xml</loc></sitemap></sitemapindex>");
        assert!(s.is_index);
    }
}
