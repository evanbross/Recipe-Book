//! Server-side fetches of URLs we don't control (an image link from an email, a page the
//! user pasted). Port of the `url_guard` + `_guarded_client` pair in the Python backend.
//!
//! A URL like that could point the server at loopback services (Caddy's admin API, MinIO,
//! Postgres), the LAN, or a cloud metadata address, either directly or through a redirect.
//! So every hop is checked before anything is sent: the scheme must be http(s), the host is
//! resolved here, and **every** address it resolves to must be public. The request is then
//! made to exactly those addresses (not a second DNS lookup), which closes the
//! DNS-rebinding window the Python version documents as open.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::header::{CONTENT_TYPE, LOCATION};
use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use url::Host;

/// The scraper's header in Python: some sites refuse an unknown client.
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                          Chrome/124.0.0.0 Safari/537.36";
/// Python's `timeout=15`, per request.
const HOP_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A ceiling on the whole fetch, redirects included, so a chain of slow hops can't hold a
/// request open for minutes.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(45);
/// httpx's default.
const MAX_REDIRECTS: usize = 20;
/// Python has no cap. One is needed here because the body is held in memory and an
/// untrusted server decides how much of it there is. Well above any real recipe photo.
const DEFAULT_MAX_BYTES: usize = 25 * 1024 * 1024;
/// What Python assumes when the server names no type.
const DEFAULT_CONTENT_TYPE: &str = "image/jpeg";

// ai: claude-sonnet-5-5 | 2026-12-18
/// Why a fetch failed. The messages are safe to show the signed-in user: they never name a
/// resolved address, so a request can't be used to probe what the server's network looks like.
#[derive(Debug, PartialEq, Eq)]
pub enum FetchError {
    /// The URL isn't http(s), has no host, or the host (or a redirect target) isn't public.
    NotAllowed,
    /// The name doesn't resolve.
    Unresolvable,
    /// The server answered with an error (or non-success) status.
    Status(u16),
    /// Connection refused, TLS failure, reset, or similar.
    Unreachable,
    TimedOut,
    TooLarge,
    /// A redirect with no usable `Location`, or too many of them.
    BadRedirect,
}

impl fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowed => formatter.write_str("that address is not allowed"),
            Self::Unresolvable => formatter.write_str("the host could not be found"),
            Self::Status(code) => write!(formatter, "the server answered HTTP {code}"),
            Self::Unreachable => formatter.write_str("the server could not be reached"),
            Self::TimedOut => formatter.write_str("the server took too long to answer"),
            Self::TooLarge => formatter.write_str("the file is too large"),
            Self::BadRedirect => formatter.write_str("the server redirected badly"),
        }
    }
}

impl std::error::Error for FetchError {}

/// What came back, with the type the server declared (lowercased, no parameters).
pub struct Fetched {
    pub bytes: Vec<u8>,
    pub content_type: String,
    /// The `charset` the server declared, if any.
    pub charset: Option<String>,
    /// The URL the body came from, after redirects (`response.url` in httpx).
    pub final_url: Url,
}

impl Fetched {
    // ai: claude-sonnet-5-5 | 2026-12-18
    /// The body as text, in the charset the server declared (UTF-8 if none, or an unknown
    /// one), with undecodable bytes replaced rather than failing, like httpx's `.text`.
    pub fn text(&self) -> String {
        let encoding =
            self.charset.as_deref().and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes())).unwrap_or(encoding_rs::UTF_8);
        encoding.decode(&self.bytes).0.into_owned()
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Cloning is free (it holds only settings); each fetch builds its own connection pinned to
/// the addresses it validated.
#[derive(Clone)]
pub struct PageFetcher {
    max_bytes: usize,
    /// Test-only opt-in, as narrow as it can be: these loopback ports (a stand-in server a
    /// test started) are reachable; every other non-public address is still refused.
    #[cfg(test)]
    loopback_ports: Vec<u16>,
}

impl PageFetcher {
    pub fn new() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            #[cfg(test)]
            loopback_ports: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn for_tests(loopback_ports: &[u16], max_bytes: usize) -> Self {
        Self { max_bytes, loopback_ports: loopback_ports.to_vec() }
    }

    /// GETs `url`, following redirects, and returns the body. Every hop is validated first.
    pub async fn fetch(&self, url: &str) -> Result<Fetched, FetchError> {
        let start = Url::parse(url).map_err(|_| FetchError::NotAllowed)?;
        match tokio::time::timeout(TOTAL_TIMEOUT, self.follow(start)).await {
            Ok(result) => result,
            Err(_) => Err(FetchError::TimedOut),
        }
    }

    async fn follow(&self, start: Url) -> Result<Fetched, FetchError> {
        let mut url = start;
        for _ in 0..=MAX_REDIRECTS {
            let addresses = self.public_addresses(&url).await?;
            let mut response = self.client_for(&url, &addresses)?.get(url.clone()).send().await.map_err(|error| {
                tracing::warn!("[fetch] request to {} failed: {error}", url.host_str().unwrap_or("?"));
                transport_error(&error)
            })?;

            let status = response.status();
            if status.is_redirection()
                && let Some(location) = response.headers().get(LOCATION)
            {
                let location = location.to_str().map_err(|_| FetchError::BadRedirect)?;
                url = url.join(location).map_err(|_| FetchError::BadRedirect)?;
                continue;
            }
            if !status.is_success() {
                return Err(FetchError::Status(status.as_u16()));
            }

            if response.content_length().is_some_and(|length| length > self.max_bytes as u64) {
                return Err(FetchError::TooLarge);
            }
            let declared = response.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()).unwrap_or_default();
            let content_type = declared.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
            let content_type = if content_type.is_empty() { DEFAULT_CONTENT_TYPE.to_owned() } else { content_type };
            let charset = declared.split(';').skip(1).find_map(|parameter| {
                let (name, value) = parameter.split_once('=')?;
                name.trim().eq_ignore_ascii_case("charset").then(|| value.trim().trim_matches('"').to_owned())
            });
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|error| transport_error(&error))? {
                if bytes.len() + chunk.len() > self.max_bytes {
                    return Err(FetchError::TooLarge);
                }
                bytes.extend_from_slice(&chunk);
            }
            return Ok(Fetched { bytes, content_type, charset, final_url: url });
        }
        Err(FetchError::BadRedirect)
    }

    /// The addresses `url` may be fetched from: empty is never returned. Refuses a URL that
    /// isn't http(s) or whose host has any non-public address (the client may connect to any
    /// of them, so one bad address is enough).
    async fn public_addresses(&self, url: &Url) -> Result<Vec<SocketAddr>, FetchError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(FetchError::NotAllowed);
        }
        let port = url.port_or_known_default().ok_or(FetchError::NotAllowed)?;
        let addresses: Vec<SocketAddr> = match url.host().ok_or(FetchError::NotAllowed)? {
            Host::Ipv4(ip) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
            Host::Ipv6(ip) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
            Host::Domain(name) => tokio::net::lookup_host((name, port)).await.map_err(|_| FetchError::Unresolvable)?.collect(),
        };
        if addresses.is_empty() {
            return Err(FetchError::Unresolvable);
        }
        if addresses.iter().any(|address| !self.permits(address)) {
            tracing::warn!("[fetch] refused {}: it is, or resolves to, a non-public address", url.host_str().unwrap_or("?"));
            return Err(FetchError::NotAllowed);
        }
        Ok(addresses)
    }

    fn permits(&self, address: &SocketAddr) -> bool {
        #[cfg(test)]
        if address.ip().is_loopback() && self.loopback_ports.contains(&address.port()) {
            return true;
        }
        is_public(address.ip())
    }

    /// A client that connects only to `addresses` for this URL's host, never re-resolving it.
    /// Redirects are off (the caller follows them, so each hop is validated) and so are the
    /// environment's proxies (a proxy would make its own connection, past this check).
    fn client_for(&self, url: &Url, addresses: &[SocketAddr]) -> Result<Client, FetchError> {
        let mut builder = Client::builder()
            .user_agent(USER_AGENT)
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(HOP_TIMEOUT);
        if let Some(Host::Domain(name)) = url.host() {
            builder = builder.resolve_to_addrs(name, addresses);
        }
        builder.build().map_err(|error| {
            tracing::error!("[fetch] could not build an HTTP client: {error}");
            FetchError::Unreachable
        })
    }
}

fn transport_error(error: &reqwest::Error) -> FetchError {
    if error.is_timeout() { FetchError::TimedOut } else { FetchError::Unreachable }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// True for an address that is on the public internet. Stricter than Python's
/// `ipaddress` checks in a few places that matter for SSRF (carrier-grade NAT, which
/// Tailscale uses; IPv6 forms that embed an IPv4 address).
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0 // "this network"
        || (a == 100 && (b & 0xc0) == 64) // 100.64.0.0/10, carrier-grade NAT
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24, protocol assignments
        || (a == 198 && (b & 0xfe) == 18) // 198.18.0.0/15, benchmarking
        || a >= 240) // reserved, and the broadcast address
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    // Forms that carry an IPv4 address are as public as that address.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4); // ::ffff:a.b.c.d
    }
    if s[..6] == [0; 6] {
        return is_public_v4(Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8)); // ::a.b.c.d, and ::/::1
    }
    if s[0] == 0x0064 && s[1] == 0xff9b {
        // 64:ff9b::/96, NAT64: the last 32 bits are the IPv4 address.
        return is_public_v4(Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8));
    }
    if s[0] == 0x2002 {
        // 2002::/16, 6to4: the next 32 bits are the IPv4 address.
        return is_public_v4(Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8));
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00 // fc00::/7, unique local
        || (s[0] & 0xffc0) == 0xfe80 // fe80::/10, link-local
        || (s[0] & 0xffc0) == 0xfec0 // fec0::/10, site-local (deprecated)
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)) // 100::/64, discard
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::{IntoResponse, Redirect};
    use axum::routing::get;

    use super::{FetchError, PageFetcher, is_public};
    use crate::test_support::serve;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn public_addresses_are_allowed_and_everything_internal_is_not() {
        for public in ["8.8.8.8", "93.184.216.34", "2606:4700:4700::1111", "2001:4860:4860::8888", "::ffff:8.8.8.8"] {
            assert!(is_public(ip(public)), "{public} should be public");
        }
        for internal in [
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "0.1.2.3",
            "100.64.0.1",
            "100.127.255.255",
            "192.0.0.1",
            "198.18.0.1",
            "198.19.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "100::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::1",
            "2002:a9fe:a9fe::",
        ] {
            assert!(!is_public(ip(internal)), "{internal} should be refused");
        }
        for edge in ["100.63.255.255", "100.128.0.1", "172.15.255.255", "172.32.0.1", "198.17.255.255", "198.20.0.1"] {
            assert!(is_public(ip(edge)), "{edge} is just outside a private range");
        }
    }

    /// `elsewhere_port`: where `/elsewhere` redirects to.
    fn site(hits: Arc<AtomicUsize>, elsewhere_port: u16) -> Router {
        let counted = move |reply: fn() -> axum::response::Response| {
            let hits = hits.clone();
            move || async move {
                hits.fetch_add(1, Ordering::SeqCst);
                reply()
            }
        };
        Router::new()
            .route("/img", get(counted(|| ([(header::CONTENT_TYPE, "Image/PNG; charset=binary")], b"png-bytes").into_response())))
            // A hand-built response: axum labels a bare byte body application/octet-stream.
            .route("/untyped", get(counted(|| axum::response::Response::new(axum::body::Body::from("x")))))
            .route("/hop", get(counted(|| Redirect::temporary("/img").into_response())))
            .route("/elsewhere", get(move || async move { Redirect::temporary(&format!("http://127.0.0.1:{elsewhere_port}/img")) }))
            .route("/forever", get(counted(|| Redirect::temporary("/forever").into_response())))
            .route("/no-location", get(counted(|| StatusCode::FOUND.into_response())))
            .route("/gone", get(counted(|| StatusCode::NOT_FOUND.into_response())))
            .route("/big", get(counted(|| vec![0u8; 5000].into_response())))
            .route(
                "/to-file",
                get(counted(|| {
                    let mut reply = StatusCode::FOUND.into_response();
                    reply.headers_mut().insert(header::LOCATION, HeaderValue::from_static("file:///etc/passwd"));
                    reply
                })),
            )
            .route("/to-metadata", get(counted(|| Redirect::temporary("http://169.254.169.254/latest/meta-data/").into_response())))
    }

    #[tokio::test]
    async fn fetches_a_body_and_normalises_the_declared_type() {
        let hits = Arc::new(AtomicUsize::new(0));
        let port = serve(site(hits.clone(), 0)).await;
        let fetcher = PageFetcher::for_tests(&[port], 1000);

        let fetched = fetcher.fetch(&format!("http://127.0.0.1:{port}/img")).await.unwrap();
        assert_eq!((fetched.bytes.as_slice(), fetched.content_type.as_str()), (&b"png-bytes"[..], "image/png"));

        let untyped = fetcher.fetch(&format!("http://127.0.0.1:{port}/untyped")).await.unwrap();
        assert_eq!(untyped.content_type, "image/jpeg", "Python's default when no type is sent");
    }

    #[tokio::test]
    async fn follows_a_redirect_and_stops_at_a_loop() {
        let hits = Arc::new(AtomicUsize::new(0));
        let port = serve(site(hits.clone(), 0)).await;
        let fetcher = PageFetcher::for_tests(&[port], 1000);

        let fetched = fetcher.fetch(&format!("http://127.0.0.1:{port}/hop")).await.unwrap();
        assert_eq!(fetched.bytes, b"png-bytes");

        for path in ["forever", "no-location"] {
            let error = fetcher.fetch(&format!("http://127.0.0.1:{port}/{path}")).await.err();
            assert!(matches!(error, Some(FetchError::BadRedirect | FetchError::Status(302))), "{path}: {error:?}");
        }
    }

    #[tokio::test]
    async fn reports_error_statuses_and_oversize_bodies() {
        let port = serve(site(Arc::default(), 0)).await;
        let fetcher = PageFetcher::for_tests(&[port], 1000);

        assert_eq!(fetcher.fetch(&format!("http://127.0.0.1:{port}/gone")).await.err(), Some(FetchError::Status(404)));
        assert_eq!(fetcher.fetch(&format!("http://127.0.0.1:{port}/big")).await.err(), Some(FetchError::TooLarge));
    }

    #[tokio::test]
    async fn refuses_internal_and_non_http_destinations_before_connecting() {
        let hits = Arc::new(AtomicUsize::new(0));
        let port = serve(site(hits.clone(), 0)).await;
        let strict = PageFetcher::new();

        for url in [
            format!("http://127.0.0.1:{port}/img"),
            format!("http://localhost:{port}/img"),
            format!("http://[::1]:{port}/img"),
            "http://169.254.169.254/latest/meta-data/".to_owned(),
            "http://10.0.0.5/".to_owned(),
            "file:///etc/passwd".to_owned(),
            "ftp://example.com/a.jpg".to_owned(),
            "not a url".to_owned(),
            "http://".to_owned(),
        ] {
            assert_eq!(strict.fetch(&url).await.err(), Some(FetchError::NotAllowed), "{url}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0, "no request reached the loopback server");
    }

    #[tokio::test]
    async fn every_redirect_hop_is_checked_again() {
        // Only the first server's port is permitted, so a redirect to anything else
        // internal must be refused even though the first hop was fine.
        let other_hits = Arc::new(AtomicUsize::new(0));
        let other = serve(site(other_hits.clone(), 0)).await;
        let port = serve(site(Arc::default(), other)).await;
        let fetcher = PageFetcher::for_tests(&[port], 1000);

        for path in ["elsewhere", "to-metadata", "to-file"] {
            let error = fetcher.fetch(&format!("http://127.0.0.1:{port}/{path}")).await.err();
            assert_eq!(error, Some(FetchError::NotAllowed), "{path}");
        }
        assert_eq!(other_hits.load(Ordering::SeqCst), 0, "the redirect target was never contacted");
    }
}
