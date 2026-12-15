//! HTTP fetching with SSRF protection and size/time limits.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{CONTENT_TYPE, LOCATION, RETRY_AFTER};
use tokio::sync::Semaphore;
use url::{Host, Url};

pub const USER_AGENT: &str = "PaidaBot/0.1 (+https://github.com/samanramezani1377-hub/Paida)";

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19)))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return public_v4(v4);
    }
    let s = ip.segments();
    // Only global unicast, minus 6to4, Teredo and documentation ranges.
    (s[0] & 0xe000) == 0x2000
        && s[0] != 0x2002
        && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8))
}

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

/// Rejects the address at connect time, so DNS rebinding cannot get through.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|a| is_public(a.ip()))
                .collect();
            if addrs.is_empty() {
                return Err("no public address for host".into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

#[derive(Clone)]
pub struct Fetcher {
    client: reqwest::Client,
    allow_private: bool,
    pub max_bytes: usize,
    /// Requests in flight at once. A pause between requests takes no place.
    limit: Arc<Semaphore>,
}

pub enum Response {
    Page {
        body: Vec<u8>,
        charset: Option<String>,
        content_type: String,
        /// Values of the `X-Robots-Tag` headers.
        robots: Vec<String>,
    },
    Redirect(Url),
    Status(u16),
    /// 429 or 503: the site asks to be left alone, for this many seconds if it
    /// says so.
    Throttled(Option<u64>),
}

impl Fetcher {
    /// `allow_private` is for local tests only.
    pub fn new(allow_private: bool) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if !allow_private {
            builder = builder.dns_resolver(Arc::new(PublicOnly));
        }
        Ok(Self {
            client: builder.build()?,
            allow_private,
            max_bytes: 2 * 1024 * 1024,
            limit: Arc::new(Semaphore::new(128)),
        })
    }

    /// At most `n` requests in flight, shared by every clone.
    pub fn limit_requests(mut self, n: usize) -> Self {
        self.limit = Arc::new(Semaphore::new(n.max(1)));
        self
    }

    pub fn check_url(&self, url: &Url) -> Result<()> {
        if !matches!(url.scheme(), "http" | "https") {
            bail!("unsupported scheme");
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!("credentials in URL");
        }
        if self.allow_private {
            return Ok(());
        }
        if !matches!(url.port_or_known_default(), Some(80 | 443)) {
            bail!("non-standard port");
        }
        // Literal IPs never reach the resolver, so check them here.
        let ip = match url.host().context("URL without host")? {
            Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
            Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
            Host::Domain(_) => None,
        };
        if ip.is_some_and(|ip| !is_public(ip)) {
            bail!("private address");
        }
        Ok(())
    }

    /// One request; redirects are returned to the caller to be vetted.
    pub async fn get(&self, url: &Url) -> Result<Response> {
        self.check_url(url)?;
        let _place = self.limit.acquire().await?;
        let res = self.client.get(url.clone()).send().await?;
        let status = res.status();
        if status.is_redirection()
            && let Some(loc) = res.headers().get(LOCATION)
        {
            let next = url.join(std::str::from_utf8(loc.as_bytes())?)?;
            return Ok(Response::Redirect(next));
        }
        if matches!(status.as_u16(), 429 | 503) {
            let wait = res
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse().ok());
            return Ok(Response::Throttled(wait));
        }
        if !status.is_success() {
            return Ok(Response::Status(status.as_u16()));
        }
        let content_type = res
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let charset = content_type
            .split("charset=")
            .nth(1)
            .map(|c| c.trim_matches([' ', '"', ';']).to_string());
        // Compressed sitemap files.
        let gzip_file = url.path().ends_with(".gz")
            && (content_type.contains("gzip") || content_type.contains("octet-stream"));
        if !(content_type.starts_with("text/") || content_type.contains("xml") || gzip_file) {
            bail!("unsupported content type: {content_type}");
        }
        let robots = res
            .headers()
            .get_all("x-robots-tag")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(str::to_string)
            .collect();
        let mut body = Vec::new();
        let mut stream = res.bytes_stream();
        while let Some(chunk) = stream.next().await {
            body.extend_from_slice(&chunk?);
            if body.len() > self.max_bytes {
                bail!("response larger than {} bytes", self.max_bytes);
            }
        }
        Ok(Response::Page {
            body,
            charset,
            content_type,
            robots,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_internal_targets() {
        let f = Fetcher::new(false).unwrap();
        for u in [
            "http://127.0.0.1/",
            "http://2130706433/",
            "http://10.0.0.1/",
            "http://169.254.169.254/latest",
            "http://[::1]/",
            "http://[::ffff:192.168.1.1]/",
            "http://example.com:22/",
            "file:///etc/passwd",
            "http://u:p@example.com/",
        ] {
            assert!(f.check_url(&Url::parse(u).unwrap()).is_err(), "{u}");
        }
        assert!(
            f.check_url(&Url::parse("https://example.com/a").unwrap())
                .is_ok()
        );
    }
}
