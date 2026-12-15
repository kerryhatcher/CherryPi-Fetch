//! Renders JavaScript-heavy pages in Servo and returns the visible text.
//!
//! ```no_run
//! # async fn demo() -> Result<(), cherrypi_fetch::RenderError> {
//! cherrypi_fetch::configure(cherrypi_fetch::RendererConfig::default())?; // optional
//! let url = url::Url::parse("https://example.com/").unwrap();
//! let result = cherrypi_fetch::render_page(url, cherrypi_fetch::RENDER_TIMEOUT).await;
//! cherrypi_fetch::shutdown_renderer(); // before the process exits, on every path
//! let page = result?;
//! println!("{}\n{}", page.title, page.text);
//! # Ok(()) }
//! ```
//!
//! Servo can run only once per process, and its `WebView` is `!Send` (it
//! holds `Rc`), so one OS thread owns the `Servo` instance and renders pages
//! one at a time. It starts on the first [`render_page`] call, which sends a
//! job over a channel and waits with a deadline. Settings are therefore
//! process-wide: [`configure`] them before the first render. Every render
//! starts with no cookies, storage or cache from earlier renders.
//!
//! Two things keep a misbehaving page from hanging a render:
//!
//! - The page's own same-origin GET requests from scripts (XHR and fetch) are
//!   made by this module with [`REQUEST_TIMEOUT`], using the page's cookies,
//!   and handed back to Servo. Servo has no response timeout, so a synchronous
//!   XHR to a server that never answers would otherwise block the page's
//!   script thread for good.
//! - If the page's scripts stop answering anyway, the render returns the last
//!   text it captured and says that the page is incomplete.

// `__test-hooks` turns the private-address check off for chosen origins. It is
// for this crate's own tests (cfg(test)) and debug builds only, so refuse to
// compile it into a release build, including one that a downstream crate pulls in.
#[cfg(all(feature = "__test-hooks", not(any(test, debug_assertions))))]
compile_error!("the `__test-hooks` feature disables the SSRF address check; it is only for this crate's own tests");

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use content_security_policy::Destination;
use dpi::PhysicalSize;
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, ACCEPT_ENCODING, CONNECTION, COOKIE, REFERER, SET_COOKIE,
    UPGRADE, USER_AGENT as UA_HEADER,
};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::CertificateDer;
use servo::{
    CookieSource, EventLoopWaker, JSValue, LoadStatus, Opts, Preferences, RenderingContext, Servo,
    ServoBuilder, ServoDelegate, SoftwareRenderingContext, StorageType, UserContentManager,
    UserScript, WebResourceLoad, WebResourceResponse, WebView, WebViewBuilder, WebViewDelegate,
};

mod guard_proxy;

/// User-Agent sent when [`configure`] is not called. It claims Windows on
/// purpose: some sites hang requests from desktop Linux user agents.
pub const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:160.0) Gecko/20100101 Firefox/160.0";

/// Process-wide renderer settings. See [`configure`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RendererConfig {
    /// User-Agent for the page and every request it makes.
    pub user_agent: String,
    /// Allow the page and its resources to reach loopback, private and other
    /// non-public addresses. Off by default; turn it on only for local
    /// testing.
    pub allow_private_networks: bool,
    /// A PEM file of extra trusted root certificates, added to the operating
    /// system's roots for every TLS connection, for a TLS-inspecting proxy.
    /// [`configure`] reads and checks it. `None` trusts the system roots only.
    pub ca_bundle: Option<PathBuf>,
    /// Allow plain `http:` URLs, for the input URL, redirects and every
    /// request the page makes. Off by default: only `https:` is fetched.
    pub allow_http: bool,
}

impl Default for RendererConfig {
    fn default() -> Self {
        Self {
            user_agent: DEFAULT_USER_AGENT.to_string(),
            allow_private_networks: false,
            ca_bundle: None,
            allow_http: false,
        }
    }
}

/// Why a render, or the renderer's configuration, failed.
///
/// New variants can be added in a minor release, so match with a wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RenderError {
    /// The User-Agent cannot be sent as an HTTP header value.
    #[error("invalid user agent: it must be non-empty and valid in an HTTP header")]
    InvalidUserAgent,
    /// The renderer already has different settings. They are fixed once set,
    /// or once the first render starts.
    #[error("the renderer is already configured with different settings")]
    AlreadyConfigured,
    /// The CA bundle cannot be used. The message names the file and the reason.
    #[error("invalid CA bundle: {0}")]
    InvalidCaBundle(String),
    /// The timeout is zero or longer than [`MAX_TIMEOUT`].
    #[error("invalid timeout: it must be between 1 second and {} seconds", MAX_TIMEOUT.as_secs())]
    InvalidTimeout,
    /// The page could not be rendered: startup failed, the page produced no
    /// text in time, or the render thread stopped answering.
    #[error("{0}")]
    Failed(String),
    /// The main document's TLS certificate was not accepted. `host` is the
    /// host that presented it and `reason` is a short rustls-derived reason such
    /// as `UnknownIssuer`, `Expired`, `NotValidForName` or `BadSignature`.
    ///
    /// Behind a TLS-inspecting proxy this usually means the proxy's CA is not
    /// trusted; see `RendererConfig::ca_bundle` (#32). Certificate failures of
    /// subresources are not reported this way.
    #[error("certificate error for {host}: {reason}")]
    Certificate {
        /// The host whose certificate failed.
        host: String,
        /// A short reason, such as `UnknownIssuer`.
        reason: String,
    },
}

static CONFIG: OnceLock<RendererConfig> = OnceLock::new();

/// The certificates of the configured CA bundle, read and checked once by
/// [`configure`]. Unset when there is no bundle.
static CA_CERTS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();

/// Set the renderer's settings for this process. Call it before the first
/// render; without it, [`RendererConfig::default`] is used. Calling it again
/// with the same settings is fine. Different settings, or any settings after a
/// render has already used the defaults, give [`RenderError::AlreadyConfigured`].
pub fn configure(config: RendererConfig) -> Result<(), RenderError> {
    if config.user_agent.trim().is_empty() || HeaderValue::from_str(&config.user_agent).is_err() {
        return Err(RenderError::InvalidUserAgent);
    }
    let mut ca_certs = match &config.ca_bundle {
        Some(path) => Some(load_ca_bundle(path)?),
        None => None,
    };
    let current = CONFIG.get_or_init(|| {
        // Only the call that fixes the settings keeps the certificates.
        if let Some(certs) = ca_certs.take() {
            let _ = CA_CERTS.set(certs);
        }
        config.clone()
    });
    if *current == config {
        Ok(())
    } else {
        Err(RenderError::AlreadyConfigured)
    }
}

/// Read the CA bundle at `path` and check every certificate in it. The first
/// problem is an error: Servo silently drops a bundle it cannot read, so this
/// is the only place a bad file is reported, and a certificate that does not
/// parse is never skipped.
fn load_ca_bundle(path: &Path) -> Result<Vec<CertificateDer<'static>>, RenderError> {
    let invalid =
        |reason: String| RenderError::InvalidCaBundle(format!("{}: {reason}", path.display()));
    let bytes = std::fs::read(path).map_err(|e| invalid(format!("cannot read the file: {e}")))?;
    let mut certs = Vec::new();
    for item in CertificateDer::pem_slice_iter(&bytes) {
        let cert = item.map_err(|e| invalid(format!("not valid PEM: {e}")))?;
        let number = certs.len() + 1;
        webpki::anchor_from_trusted_cert(&cert)
            .map_err(|e| invalid(format!("certificate {number} does not parse: {e}")))?;
        certs.push(cert.into_owned());
    }
    if certs.is_empty() {
        return Err(invalid("no certificates found in the file".to_string()));
    }
    Ok(certs)
}

/// The TLS settings for a client that trusts `extra_roots` besides the
/// operating system's roots. This is the construction Servo uses for its own
/// connections (`Verifier::new_with_extra_roots` with the aws-lc-rs provider),
/// so both clients accept the same certificates.
fn tls_config_with_roots(
    extra_roots: &[CertificateDer<'static>],
) -> Result<rustls::ClientConfig, String> {
    #[cfg(test)]
    TLS_CONFIG_BUILDS.fetch_add(1, Ordering::SeqCst);
    let (provider, verifier) = verifier_with_roots(extra_roots)?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("could not build the TLS settings: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    // reqwest does not set these for settings it did not build.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

/// How many times [`tls_config_with_roots`] has run, for the test that checks
/// the proxied requests share one.
#[cfg(test)]
static TLS_CONFIG_BUILDS: AtomicU64 = AtomicU64::new(0);

/// The certificate verifier behind [`tls_config_with_roots`], with its crypto
/// provider: the platform's verifier, plus `extra_roots`.
fn verifier_with_roots(
    extra_roots: &[CertificateDer<'static>],
) -> Result<
    (
        Arc<rustls::crypto::CryptoProvider>,
        Arc<dyn rustls::client::danger::ServerCertVerifier>,
    ),
    String,
> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls_platform_verifier::Verifier::new_with_extra_roots(
        extra_roots.iter().cloned(),
        provider.clone(),
    )
    .map_err(|e| format!("could not build the certificate verifier: {e}"))?;
    Ok((provider, Arc::new(verifier)))
}

/// The TLS settings for the proxied requests, built once and shared by every
/// client: the platform's verifier plus the CA bundle when one is configured,
/// the same trust as Servo's own connections. Building them per request made
/// each one load the system roots, which on macOS reads the keychain; a flood
/// of fetches then starved the runtime (#100).
fn proxy_tls_config() -> Result<rustls::ClientConfig, String> {
    static PROXY_TLS: OnceLock<Result<rustls::ClientConfig, String>> = OnceLock::new();
    PROXY_TLS
        .get_or_init(|| {
            let extra = CA_CERTS.get().map_or(&[][..], Vec::as_slice);
            tls_config_with_roots(extra)
        })
        .clone()
}

/// The settings in effect, fixing the defaults if none were configured.
fn config() -> &'static RendererConfig {
    CONFIG.get_or_init(RendererConfig::default)
}

fn user_agent() -> &'static str {
    &config().user_agent
}

fn allow_private_networks() -> bool {
    config().allow_private_networks
}

fn allow_http() -> bool {
    config().allow_http
}

/// Whether `ip` is a public destination. Loopback, private, link-local,
/// unspecified, broadcast, shared (CGNAT), documentation, benchmarking and
/// multicast addresses are not public, and an IPv4-mapped IPv6 address is
/// checked as its IPv4 address.
fn is_public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public_ipv4(v4),
            None => is_public_ipv6(v6),
        },
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(o[0] == 0 // 0.0.0.0/8 "this network"
        || o[0] == 10 // 10.0.0.0/8
        || o[0] == 127 // 127.0.0.0/8 loopback
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT
        || (o[0] == 169 && o[1] == 254) // 169.254.0.0/16 link-local
        || (o[0] == 172 && (o[1] & 0xf0) == 16) // 172.16.0.0/12
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 192 && o[1] == 0 && o[2] == 2) // 192.0.2.0/24 TEST-NET-1
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 192.88.99.0/24
        || (o[0] == 192 && o[1] == 168) // 192.168.0.0/16
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // 198.51.100.0/24
        || (o[0] == 203 && o[1] == 0 && o[2] == 113) // 203.0.113.0/24
        || o[0] >= 224) // 224.0.0.0/4 multicast and 240.0.0.0/4 reserved
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    let s = ip.segments();
    // Unique local fc00::/7.
    if (s[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // Link-local fe80::/10.
    if (s[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // Deprecated site-local fec0::/10.
    if (s[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    // Teredo 2001::/32, documentation 2001:db8::/32, benchmarking
    // 2001:2::/48 and ORCHID 2001:10::/28 and 2001:20::/28.
    if s[0] == 0x2001
        && (s[1] == 0x0000
            || s[1] == 0x0db8
            || s[1] == 0x0002
            || (s[1] & 0xfff0) == 0x0010
            || (s[1] & 0xfff0) == 0x0020)
    {
        return false;
    }
    // 6to4 2002::/16 embeds an IPv4 address.
    if s[0] == 0x2002 {
        return is_public_ipv4(embedded_ipv4(s[1], s[2]));
    }
    // NAT64 64:ff9b::/96 embeds an IPv4 address; 64:ff9b:1::/48 is local-use.
    if s[0] == 0x0064 && s[1] == 0xff9b {
        if s[2] == 0x0001 {
            return false;
        }
        if s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
            return is_public_ipv4(embedded_ipv4(s[6], s[7]));
        }
    }
    // SIIT ::ffff:0:0/96 embeds an IPv4 address, like the mapped form.
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0xffff && s[5] == 0 {
        return is_public_ipv4(embedded_ipv4(s[6], s[7]));
    }
    // Documentation 3fff::/20 and SRv6 5f00::/16.
    if s[0] == 0x3fff && (s[1] & 0xf000) == 0 {
        return false;
    }
    if s[0] == 0x5f00 {
        return false;
    }
    // IPv4-compatible ::/96.
    if s[0..6].iter().all(|&x| x == 0) {
        return false;
    }
    // Discard 100::/64.
    if s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0 {
        return false;
    }
    true
}

/// The IPv4 address stored in two IPv6 groups.
fn embedded_ipv4(high: u16, low: u16) -> Ipv4Addr {
    Ipv4Addr::new((high >> 8) as u8, high as u8, (low >> 8) as u8, low as u8)
}

/// Parse a host as an IP literal, including a bracketed IPv6 literal.
fn parse_ip_literal(host: &str) -> Option<IpAddr> {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    host.parse::<IpAddr>().ok()
}

/// Resolve a host to every address it has. An IP literal is returned as-is.
async fn resolve_addresses(host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
    if let Some(ip) = parse_ip_literal(host) {
        return Ok(vec![ip]);
    }
    #[cfg(test)]
    if let Some(ips) = test_resolver_lookup(host) {
        return Ok(ips);
    }
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("could not resolve {host}: {e}"))?;
    let ips: Vec<IpAddr> = addrs.map(|addr| addr.ip()).collect();
    if ips.is_empty() {
        Err(format!("{host} did not resolve to an address"))
    } else {
        Ok(ips)
    }
}

/// Schemes that carry their own content and make no network request.
fn is_opaque_scheme(scheme: &str) -> bool {
    matches!(scheme, "data" | "blob" | "about")
}

/// Refuse a URL whose scheme is not https or a source of local content, so
/// `file:` and friends are never fetched. Plain `http:` is refused too unless
/// `allow_http` is set. This is the one place the scheme policy lives: the
/// input URL, every redirect hop, proxied script requests, subresources and
/// WebSockets (which Servo rewrites from `ws:` to `http:`) all pass through it.
fn check_scheme(url: &url::Url, allow_http: bool) -> Result<(), String> {
    match url.scheme() {
        "https" => Ok(()),
        "http" if allow_http => Ok(()),
        "http" => Err(format!(
            "refusing {url}: only https is allowed (use --allow-http)"
        )),
        scheme if is_opaque_scheme(scheme) => Ok(()),
        scheme => Err(format!("refusing a {scheme}: URL: only https is allowed")),
    }
}

/// Ports that browsers never connect to on the web, from the Fetch standard's
/// bad-port list. Servo applies the same list to the requests it makes (see
/// `should_request_be_blocked_due_to_a_bad_port` in servo-net 0.8.0,
/// `fetch/methods.rs`, which is a copy of this table), but it does not apply it
/// to the requests this crate makes itself, so the check is repeated here.
const BAD_PORTS: [u16; 83] = [
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
    102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427,
    465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990,
    993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667,
    6668, 6669, 6679, 6697, 10080,
];

fn is_bad_port(port: u16) -> bool {
    BAD_PORTS.binary_search(&port).is_ok()
}

/// Decide whether `host:port` may be connected to, and return the addresses
/// the connection may use. This is the one place the address policy lives: the
/// early checks and the checking proxy both call it. The proxy connects only to
/// the addresses returned here, so a later DNS answer cannot change the target.
/// With `allow_private`, only the bad-port refusal applies, as in Servo.
pub(crate) async fn check_host(
    host: &str,
    port: u16,
    allow_private: bool,
) -> Result<Vec<IpAddr>, String> {
    if is_bad_port(port) {
        return Err(format!(
            "port {port} is a bad port, which browsers never connect to"
        ));
    }
    let ips = resolve_addresses(host, port).await?;
    if allow_private {
        return Ok(ips);
    }
    // A unit test can treat a host's first answers as public, as a
    // DNS-rebinding server's first answers would be.
    #[cfg(test)]
    if test_lookup_is_public(host) {
        return Ok(ips);
    }
    // A test can mark a host and port as public, so a redirect away from a
    // loopback origin can be exercised without a real public address.
    #[cfg(feature = "__test-hooks")]
    if test_public_origin(host, port) {
        return Ok(ips);
    }
    if let Some(ip) = ips.iter().find(|ip| !is_public_address(**ip)) {
        return Err(format!(
            "refusing to fetch a non-public address for {host}: {ip} is loopback, private or \
             otherwise not a public destination"
        ));
    }
    Ok(ips)
}

/// Refuse a URL whose host is not public, and return the addresses it
/// resolved to. The caller checks the scheme first. A URL with no host, such as a `data:` URL, resolves to nothing.
async fn check_destination(url: &url::Url) -> Result<Vec<IpAddr>, String> {
    check_destination_with(url, false).await
}

async fn check_destination_with(
    url: &url::Url,
    allow_private: bool,
) -> Result<Vec<IpAddr>, String> {
    let Some(host) = url.host_str() else {
        return Ok(Vec::new());
    };
    let port = url.port_or_known_default().unwrap_or(0);
    check_host(host, port, allow_private).await
}

/// Remove `user:pass@` from a URL, so credentials are never sent to a host.
pub fn strip_userinfo(mut url: url::Url) -> url::Url {
    if !url.username().is_empty() {
        let _ = url.set_username("");
    }
    if url.password().is_some() {
        let _ = url.set_password(None);
    }
    url
}

/// A test-only DNS override. Tests set the addresses a host resolves to
/// without touching real DNS.
#[cfg(test)]
static TEST_RESOLVER: Mutex<Option<TestDns>> = Mutex::new(None);

/// Answers per host, in lookup order (the last answer repeats), and how many
/// lookups each host has had.
#[cfg(test)]
#[derive(Default)]
struct TestDns {
    answers: HashMap<String, Vec<Vec<IpAddr>>>,
    lookups: HashMap<String, usize>,
    /// How many of a host's first lookups the address check treats as public.
    public_lookups: HashMap<String, usize>,
}

/// Make `host` resolve to each of `answers` in turn. Tests use their own host
/// names, because the resolver is shared by the tests of one binary.
#[cfg(test)]
pub(crate) fn set_test_dns(host: &str, answers: Vec<Vec<IpAddr>>) {
    let mut guard = TEST_RESOLVER.lock().unwrap();
    guard
        .get_or_insert_with(TestDns::default)
        .answers
        .insert(host.to_string(), answers);
}

/// Treat the first `lookups` answers for `host` as public in the address
/// check, whatever they are, so a test can serve a "public" first hop from
/// loopback and have a later answer for the same host refused.
#[cfg(test)]
pub(crate) fn set_test_dns_public_lookups(host: &str, lookups: usize) {
    let mut guard = TEST_RESOLVER.lock().unwrap();
    guard
        .get_or_insert_with(TestDns::default)
        .public_lookups
        .insert(host.to_string(), lookups);
}

/// Whether the latest lookup of `host` is one of those
/// [`set_test_dns_public_lookups`] marked as public.
#[cfg(test)]
fn test_lookup_is_public(host: &str) -> bool {
    TEST_RESOLVER
        .lock()
        .ok()
        .and_then(|guard| {
            let dns = guard.as_ref()?;
            let done = *dns.lookups.get(host)?;
            let public = *dns.public_lookups.get(host)?;
            Some(done > 0 && done <= public)
        })
        .unwrap_or(false)
}

/// How many times `host` has been looked up through the test resolver.
#[cfg(test)]
pub(crate) fn test_lookup_count(host: &str) -> usize {
    TEST_RESOLVER
        .lock()
        .ok()
        .and_then(|guard| {
            guard
                .as_ref()
                .and_then(|dns| dns.lookups.get(host).copied())
        })
        .unwrap_or(0)
}

/// Host and port pairs an integration test has marked as public. See
/// [`set_test_public_origins`].
#[cfg(feature = "__test-hooks")]
static TEST_PUBLIC_ORIGINS: Mutex<Vec<(String, u16)>> = Mutex::new(Vec::new());

/// Mark host and port pairs as public for the address check, so an integration
/// test can point a redirect at loopback from a "public" origin. Each pair
/// matches one host string exactly as the URL spells it (for example
/// `"127.0.0.1"`) and one port, so marking a port does not mark other hosts on
/// it.
///
/// **Warning:** this switches off the private-address (SSRF) check for the
/// origins it names. It exists only behind the `__test-hooks` feature, which
/// this crate's own tests enable. Do not enable that feature in any other
/// build; a release build refuses to compile with it.
#[cfg(feature = "__test-hooks")]
#[doc(hidden)]
pub fn set_test_public_origins(origins: &[(&str, u16)]) {
    if let Ok(mut guard) = TEST_PUBLIC_ORIGINS.lock() {
        *guard = origins
            .iter()
            .map(|(host, port)| ((*host).to_string(), *port))
            .collect();
    }
}

#[cfg(feature = "__test-hooks")]
fn test_public_origin(host: &str, port: u16) -> bool {
    TEST_PUBLIC_ORIGINS
        .lock()
        .map(|guard| guard.iter().any(|(h, p)| h == host && *p == port))
        .unwrap_or(false)
}

#[cfg(test)]
fn test_resolver_lookup(host: &str) -> Option<Vec<IpAddr>> {
    let mut guard = TEST_RESOLVER.lock().ok()?;
    let dns = guard.as_mut()?;
    let lookup = dns.lookups.entry(host.to_string()).or_insert(0);
    let index = *lookup;
    *lookup += 1;
    let answers = dns.answers.get(host)?;
    answers.get(index).or(answers.last()).cloned()
}

/// How many connections Servo has tunnelled through the checking proxy. A test
/// hook: it shows that a request really went through the check.
#[cfg(feature = "__test-hooks")]
#[doc(hidden)]
pub fn proxied_tunnel_count() -> u64 {
    guard_proxy::tunnels_opened()
}

/// Time allowed for one page to load and settle.
pub const RENDER_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest timeout [`render_page`] accepts.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(600);
/// Time allowed for one request made by the page's scripts.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

const VIEWPORT_WIDTH: u32 = 1280;
const VIEWPORT_HEIGHT: u32 = 1024;
/// How often the page's text is sampled while waiting for it to settle.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(200);
/// Consecutive unchanged samples needed before the page counts as settled.
const STABLE_SAMPLES: u32 = 3;
/// Minimum time after load completes before the page can count as settled.
const MIN_SETTLE: Duration = Duration::from_secs(1);
/// The page counts as settled only after its network has been quiet this long.
/// Pages often keep content hidden until their requests come back, and a
/// framework can take a moment between loading its scripts and requesting data.
const NETWORK_QUIET: Duration = Duration::from_millis(1500);
/// A text sample unanswered for this long means the page's scripts are stuck.
const STALL_AFTER: Duration = Duration::from_secs(3);
/// How far past the deadline the one Markdown conversion may still run, when the
/// page only settles at the deadline. Kept under [`REPLY_SLACK`] so the caller
/// still gets a reply.
const MARKDOWN_GRACE: Duration = Duration::from_secs(5);
/// Grace period beyond the job's timeout for the render thread to reply.
const REPLY_SLACK: Duration = Duration::from_secs(10);
/// Largest response body accepted for a request made on the page's behalf.
const MAX_PROXY_BODY: usize = 5 * 1024 * 1024;
/// Most loads a page may have waiting on this module at once: being checked,
/// or requested on its behalf. Further loads fail as network errors until some
/// finish.
const MAX_OUTSTANDING_LOADS: usize = 256;
/// Largest number of redirects followed for one request.
const MAX_REDIRECTS: usize = 10;
/// Response headers that describe the connection rather than the content.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "transfer-encoding",
    "upgrade",
    "te",
    "trailer",
    "content-length",
    // reqwest decodes the body, so the header no longer describes it.
    "content-encoding",
];

/// Remove the hop-by-hop headers from a response, along with every header the
/// response's `Connection` header names (RFC 9110, section 7.6.1). The names are
/// read first, because removing `Connection` itself would lose them.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<String> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|token| token.trim().to_ascii_lowercase())
        .filter(|token| !token.is_empty())
        .collect();
    for name in HOP_BY_HOP
        .iter()
        .copied()
        .chain(named.iter().map(String::as_str))
    {
        headers.remove(name);
    }
}

/// Script run in the page to read its title and visible text. `innerText`
/// follows layout, so hidden elements such as collapsed menus and dropdowns
/// are left out, along with script and style source. If `innerText` is not
/// available, it falls back to the text of a copy of the body with script,
/// style, and template content removed.
///
/// The fallback and the error-page check each run inside their own `try`,
/// including the lookup of the prototype methods they use. Page script can
/// make any of those lookups throw. A failed fallback gives empty text, and the
/// title survives either way.
///
/// Pending requests come from the tracker's own top-level counter, which sums
/// only the frames the tracker installed itself (see `request_tracker.js`). Page
/// script cannot add a frame to that sum by defining the key on its own window.
const SNAPSHOT_SCRIPT: &str = "(function () {\
    var pending = 0, completed = 0;\
    try { var install = window[Symbol.for('cherrypi.fetch.installTracker')]; if (install) install(); } catch (_) {}\
    try { var finished = window[Symbol.for('cherrypi.fetch.completedRequests')]; if (finished) completed = finished(); } catch (_) {}\
    try { var waiting = window[Symbol.for('cherrypi.fetch.pendingRequests')]; if (waiting) pending = waiting(); } catch (_) {}\
    var body = null, title = '';\
    try { body = document.body; } catch (_) {}\
    try { title = document.title; } catch (_) {}\
    if (!body) { return {title: title, text: '', error_page: '', pending_requests: String(pending), completed_requests: String(completed)}; }\
    var text;\
    try { text = body.innerText; } catch (_) {}\
    if (typeof text !== 'string') {\
        try {\
            var copy = Node.prototype.cloneNode.call(body, true);\
            var remove = Node.prototype.removeChild;\
            var excluded = Element.prototype.querySelectorAll.call(copy, 'script, style, noscript, template');\
            for (var i = 0; i < excluded.length; i++) {\
                if (excluded[i].parentNode) { remove.call(excluded[i].parentNode, excluded[i]); }\
            }\
            text = copy.textContent;\
        } catch (_) { text = ''; }\
        if (typeof text !== 'string') { text = ''; }\
    }\
    var error = false, certificate = false;\
    try {\
        var query = Element.prototype.querySelector;\
        var startsWith = String.prototype.startsWith;\
        var paragraph = query.call(body, 'p');\
        certificate = !!(title === 'Certificate error' && query.call(body, '#leave') && query.call(body, '#allow') && query.call(body, '#bytes'));\
        error = (title === 'Error loading page' && paragraph && startsWith.call(paragraph.textContent, 'Could not load the requested page:')) ||\
            (title === 'Certificate error' && query.call(body, '#leave') && query.call(body, '#allow') && query.call(body, '#bytes')) ||\
            (paragraph && paragraph.textContent === 'Servo crashed!' && query.call(body, 'button') && query.call(body, 'pre plaintext'));\
    } catch (_) { error = false; }\
    /*__MARKDOWN__*/return {title: title, text: text, error_page: error ? 'yes' : '', certificate_error: certificate ? 'yes' : '', pending_requests: String(pending), completed_requests: String(completed)};\
})()";

/// Marks where Markdown mode splices in its converter. It is a comment, so the
/// text script runs unchanged.
const MARKDOWN_PLACEHOLDER: &str = "/*__MARKDOWN__*/";

/// The page-side script for each output format.
struct SnapshotScripts {
    text: String,
    markdown: String,
}

/// Both scripts, built once per process rather than on every sample. A missing
/// or doubled placeholder would silently change the output format, so the build
/// refuses it. The unit test calls this too, so the check runs in the tests.
static SNAPSHOT_SCRIPTS: std::sync::LazyLock<SnapshotScripts> = std::sync::LazyLock::new(|| {
    assert_eq!(
        SNAPSHOT_SCRIPT.matches(MARKDOWN_PLACEHOLDER).count(),
        1,
        "SNAPSHOT_SCRIPT must contain the Markdown placeholder exactly once"
    );
    let converter = format!(
        "    if (!error) {{ try {{ var markdown = ({}) (body); if (typeof markdown === 'string') text = markdown; }} catch (_) {{}} }} ",
        include_str!("markdown.js")
    );
    SnapshotScripts {
        text: SNAPSHOT_SCRIPT.replace(MARKDOWN_PLACEHOLDER, ""),
        markdown: SNAPSHOT_SCRIPT.replace(MARKDOWN_PLACEHOLDER, &converter),
    }
});

fn snapshot_scripts() -> &'static SnapshotScripts {
    &SNAPSHOT_SCRIPTS
}

/// Run the Markdown conversion once on the page as it now stands. The wait spins
/// the event loop so the reply can arrive. Returns the converted text, or `None`
/// if the script failed or did not reply by `until`. Must run on the render
/// thread, with no snapshot borrow held.
fn convert_markdown(servo: &Servo, webview: &WebView, until: Instant) -> Option<String> {
    let reply: Rc<RefCell<Option<Option<String>>>> = Rc::new(RefCell::new(None));
    let shared = reply.clone();
    webview.evaluate_javascript(&snapshot_scripts().markdown, move |result| {
        *shared.borrow_mut() = Some(match result {
            Ok(JSValue::Object(fields)) => Some(string_field(&fields, "text")),
            _ => None,
        });
    });
    loop {
        let outcome = reply.borrow_mut().take();
        if let Some(text) = outcome {
            return text;
        }
        if Instant::now() >= until {
            return None;
        }
        servo.spin_event_loop();
        thread::sleep(Duration::from_millis(10));
    }
}

/// Output representation of the rendered page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    #[default]
    Text,
    Markdown,
}

/// A rendered page: its title and the visible text, one line per block.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedPage {
    pub title: String,
    pub text: String,
    /// Set when the page did not settle before the timeout, saying why. The
    /// text is then the last snapshot taken and may be missing content.
    pub incomplete: Option<String>,
}

/// Why a render failed, as the render thread reports it.
enum Failure {
    Message(String),
    /// Servo showed its certificate error page for the main document. The reason
    /// is the first line of that page.
    Certificate {
        reason: String,
    },
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure::Message(message)
    }
}

struct Job {
    format: OutputFormat,
    url: url::Url,
    timeout: Duration,
    /// Runtime for the HTTP requests made on the page's behalf.
    runtime: tokio::runtime::Handle,
    cancelled: Arc<AtomicBool>,
    started: Option<tokio::sync::oneshot::Sender<Instant>>,
    reply: tokio::sync::oneshot::Sender<Result<RenderedPage, Failure>>,
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// The running render thread. Dropping its job sender ends the thread, and
/// joining it lets Servo shut down before the process exits.
struct RenderThread {
    jobs: mpsc::Sender<Job>,
    handle: JoinHandle<()>,
}

/// Where the renderer is in its once-per-process life.
enum Lifecycle {
    NotStarted,
    Running(RenderThread),
    /// [`shutdown_renderer`] was called. Servo cannot start again.
    ShutDown,
    /// The render thread ended without [`shutdown_renderer`], which means it
    /// panicked. Servo cannot start again in this process, so the message says
    /// to restart.
    Failed(String),
}

/// What a render reports once the render thread has died.
const RENDERER_STOPPED: &str =
    "the Servo render thread stopped unexpectedly; restart cherrypi-fetch to render again";

/// What a render reports once the render thread has missed a render's hard
/// deadline. It is presumed stuck, and Servo cannot start again in this process.
const RENDERER_WEDGED: &str =
    "the Servo render thread is stuck and did not finish a render in time; \
     restart cherrypi-fetch to render again";

static RENDERER: Mutex<Lifecycle> = Mutex::new(Lifecycle::NotStarted);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// When the job the render thread is working on must have replied by: its
/// start, its timeout and [`REPLY_SLACK`]. `None` while the thread is idle.
/// A caller waiting for its own job to start uses this to tell a busy render
/// thread from a stuck one.
static BUSY_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// A render thread that missed a deadline, kept so [`shutdown_renderer`] can
/// still join it if it comes back.
static WEDGED_THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// How long [`shutdown_renderer`] waits for a stuck render thread to finish.
const WEDGED_SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// How often a caller waiting for its job to start checks for a stuck thread.
const WATCHDOG_POLL: Duration = Duration::from_millis(100);

/// Record the hard deadline of the job the render thread is working on, or
/// `None` once it has replied.
fn set_busy_until(until: Option<Instant>) {
    if let Ok(mut guard) = BUSY_UNTIL.lock() {
        *guard = until;
    }
}

/// Whether the render thread is working on a job past that job's hard
/// deadline.
fn render_thread_overdue() -> bool {
    BUSY_UNTIL
        .lock()
        .ok()
        .and_then(|guard| *guard)
        .is_some_and(|until| Instant::now() >= until)
}

/// Record that the render thread missed a render's hard deadline. Later renders
/// fail at once instead of queueing behind it, and `renderer_is_failed` reports
/// it, so a caller such as the MCP server can restart. Closing the job queue
/// lets the thread end, and drop Servo, if it ever comes back.
fn mark_renderer_wedged() {
    let Ok(mut guard) = RENDERER.lock() else {
        return;
    };
    let message = match &*guard {
        // A thread that ended has died, not stalled.
        Lifecycle::Running(thread) if thread.handle.is_finished() => RENDERER_STOPPED,
        Lifecycle::Running(_) => RENDERER_WEDGED,
        _ => return,
    };
    let previous = std::mem::replace(&mut *guard, Lifecycle::Failed(message.to_string()));
    drop(guard);
    tracing::error!("the render thread missed a render's deadline and is presumed stuck");
    if let Lifecycle::Running(RenderThread { jobs, handle }) = previous {
        drop(jobs);
        if let Ok(mut wedged) = WEDGED_THREAD.lock() {
            *wedged = Some(handle);
        }
    }
}

/// The failure a waiting caller reports, if the renderer has failed or the
/// render thread is stuck on an earlier job.
fn renderer_failure() -> Option<String> {
    if render_thread_overdue() {
        mark_renderer_wedged();
    }
    match RENDERER.lock() {
        Ok(guard) => match &*guard {
            Lifecycle::Failed(message) => Some(message.clone()),
            _ => None,
        },
        Err(_) => None,
    }
}

/// Whether the render thread has died, so no later render can succeed in this
/// process. A caller such as the MCP server can use this to stop and be restarted.
pub fn renderer_is_failed() -> bool {
    match RENDERER.lock() {
        Ok(guard) => match &*guard {
            Lifecycle::Failed(_) => true,
            Lifecycle::Running(thread) => thread.handle.is_finished(),
            Lifecycle::NotStarted | Lifecycle::ShutDown => false,
        },
        Err(_) => false,
    }
}

/// Record that the render thread died during a render. Only a running renderer
/// changes: one that was shut down stays shut down.
fn mark_renderer_failed() {
    if let Ok(mut guard) = RENDERER.lock() {
        if matches!(&*guard, Lifecycle::Running(_)) {
            *guard = Lifecycle::Failed(RENDERER_STOPPED.to_string());
        }
    }
}

/// Render `url` in Servo and return its title and text. The page is loaded
/// fresh every call. Errors cover startup failures, a page that never produced
/// any text, a main document that did not load (connection refused, DNS
/// failure, a bad port, TLS), and a render thread that does not answer. A page that loads but
/// does not settle in time is returned with [`RenderedPage::incomplete`] set.
///
/// Must be called from within a Tokio runtime, which also carries the HTTP
/// requests the page's scripts make.
pub async fn render_page(url: url::Url, timeout: Duration) -> Result<RenderedPage, RenderError> {
    render_page_with_format(url, timeout, OutputFormat::Text).await
}

/// Render a page as visible text or Markdown.
pub async fn render_page_with_format(
    url: url::Url,
    timeout: Duration,
    format: OutputFormat,
) -> Result<RenderedPage, RenderError> {
    if timeout.is_zero() || timeout > MAX_TIMEOUT {
        return Err(RenderError::InvalidTimeout);
    }
    // Address checking consumes part of the budget, but queue time does not.
    let deadline = Instant::now() + timeout;
    let url = strip_userinfo(url);
    if let Err(e) = check_scheme(&url, allow_http()) {
        return Err(RenderError::Failed(e));
    }
    if !allow_private_networks() {
        match tokio::time::timeout(time_left(deadline), check_destination(&url)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(RenderError::Failed(e)),
            Err(_) => {
                return Err(RenderError::Failed(format!(
                    "timed out checking the address of {}",
                    url.host_str().unwrap_or("the URL")
                )));
            }
        }
    }
    let remaining = time_left(deadline);
    let host = url.host_str().unwrap_or_default().to_string();
    let to_error = move |failure: Failure| match failure {
        Failure::Message(message) => RenderError::Failed(message),
        Failure::Certificate { reason } => RenderError::Certificate { host, reason },
    };
    let jobs = renderer().map_err(RenderError::Failed)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_guard = CancelOnDrop(cancelled.clone());
    let (started, start) = tokio::sync::oneshot::channel();
    let (reply, result) = tokio::sync::oneshot::channel();
    jobs.send(Job {
        format,
        url,
        timeout: remaining,
        runtime: tokio::runtime::Handle::current(),
        cancelled,
        started: Some(started),
        reply,
    })
    .map_err(|_| {
        mark_renderer_failed();
        RenderError::Failed(RENDERER_STOPPED.to_string())
    })?;
    // Do not retain a sender while waiting: shutdown must be able to close the queue.
    drop(jobs);
    // Queue time does not count against the budget, but the wait is not
    // unbounded: if the render thread is still on an earlier job past that
    // job's hard deadline, it is stuck, and this job would never start (#92).
    let mut start = start;
    let started = loop {
        tokio::select! {
            started = &mut start => break started,
            () = tokio::time::sleep(WATCHDOG_POLL) => {
                if let Some(message) = renderer_failure() {
                    return Err(RenderError::Failed(message));
                }
            }
        }
    };
    let started_at = match started {
        Ok(started_at) => started_at,
        Err(_) => {
            return match result.await {
                Ok(outcome) => outcome.map_err(to_error),
                Err(_) => {
                    mark_renderer_failed();
                    Err(RenderError::Failed(RENDERER_STOPPED.to_string()))
                }
            };
        }
    };
    tokio::time::timeout_at(
        tokio::time::Instant::from_std(started_at + remaining + REPLY_SLACK),
        result,
    )
    .await
    .map_err(|_| {
        // The render thread missed this render's hard deadline, so it is stuck,
        // and every job queued behind it would wait for good.
        mark_renderer_wedged();
        RenderError::Failed(RENDERER_WEDGED.to_string())
    })?
    .map_err(|_| {
        // The reply was dropped unanswered, so the render thread died mid-render.
        mark_renderer_failed();
        RenderError::Failed(RENDERER_STOPPED.to_string())
    })?
    .map_err(to_error)
}

/// The time left before `deadline`, which may be zero.
fn time_left(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// A human-readable budget: milliseconds under a second, whole seconds above.
fn budget_label(timeout: Duration) -> String {
    if timeout.as_secs() >= 1 {
        format!("{} seconds", timeout.as_secs())
    } else {
        format!("{} ms", timeout.as_millis())
    }
}

/// Start the render thread on first use and return a sender for its jobs.
fn renderer() -> Result<mpsc::Sender<Job>, String> {
    let mut guard = RENDERER
        .lock()
        .map_err(|_| "render state poisoned".to_string())?;
    if let Lifecycle::Running(thread) = &*guard {
        if !thread.handle.is_finished() {
            return Ok(thread.jobs.clone());
        }
        // The thread ended without shutdown_renderer, so it panicked.
        *guard = Lifecycle::Failed(RENDERER_STOPPED.to_string());
    }
    match &*guard {
        Lifecycle::Failed(message) => return Err(message.clone()),
        Lifecycle::ShutDown => return Err("the renderer has been shut down".to_string()),
        Lifecycle::NotStarted | Lifecycle::Running(_) => {}
    }
    let (jobs, rx) = mpsc::channel::<Job>();
    let handle = thread::Builder::new()
        .name("servo-render".into())
        .spawn(move || render_thread(rx))
        .map_err(|e| format!("failed to start Servo render thread: {e}"))?;
    let sender = jobs.clone();
    *guard = Lifecycle::Running(RenderThread { jobs, handle });
    Ok(sender)
}

/// Stop the render thread and shut Servo down. Call this before the process
/// exits: skipping it can crash during process teardown. Safe to call when
/// rendering was never started, and calling it twice is harmless. Servo runs
/// once per process, so later renders fail instead of starting it again.
pub fn shutdown_renderer() {
    // Mark the renderer shut down before waiting, so no render can start a
    // second Servo while this one stops.
    let previous = match RENDERER.lock() {
        Ok(mut guard) => {
            SHUTTING_DOWN.store(true, Ordering::Release);
            std::mem::replace(&mut *guard, Lifecycle::ShutDown)
        }
        Err(_) => return,
    };
    if let Lifecycle::Running(RenderThread { jobs, handle }) = previous {
        // Closing the channel makes the render thread leave its loop and drop Servo.
        drop(jobs);
        let _ = handle.join();
    }
    // A thread that missed a deadline may still finish. Wait a little for it,
    // but never for good: it may be stuck in Servo.
    let wedged = WEDGED_THREAD.lock().ok().and_then(|mut guard| guard.take());
    if let Some(handle) = wedged {
        let until = Instant::now() + WEDGED_SHUTDOWN_WAIT;
        while !handle.is_finished() && Instant::now() < until {
            thread::sleep(Duration::from_millis(50));
        }
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            tracing::warn!("the stuck render thread did not finish before shutdown");
        }
    }
}

/// Owns the Servo instance and rendering context, and renders jobs in order.
fn render_thread(jobs: mpsc::Receiver<Job>) {
    // Servo's network stack needs a process-wide TLS crypto provider. Another
    // component may already have installed one, so a failure here is ignored.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    // The checking proxy runs on its own runtime, which lives as long as this
    // thread. It is declared first, so it is dropped after Servo.
    let proxy_runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            let message = format!("failed to start the address-check proxy: {e}");
            for job in jobs {
                let _ = job.reply.send(Err(message.clone().into()));
            }
            return;
        }
    };
    let proxy_settings = |refuse_all: bool| guard_proxy::Settings {
        allow_private: allow_private_networks(),
        refuse_all,
        head_timeout: Duration::from_secs(10),
        check_timeout: REQUEST_TIMEOUT,
        connect_timeout: REQUEST_TIMEOUT,
        idle_timeout: Duration::from_secs(60),
    };
    let proxy = match proxy_runtime.block_on(guard_proxy::start(proxy_settings(false))) {
        Ok(proxy) => proxy,
        Err(e) => {
            let message = format!("failed to start the address-check proxy: {e}");
            for job in jobs {
                let _ = job.reply.send(Err(message.clone().into()));
            }
            return;
        }
    };
    // With http off, Servo's http proxy preference points at a second endpoint
    // that refuses every CONNECT, so an http connection that slips past the
    // scheme check still fails. https goes through the checking proxy above.
    let http_proxy = if allow_http() {
        None
    } else {
        match proxy_runtime.block_on(guard_proxy::start(proxy_settings(true))) {
            Ok(proxy) => Some(proxy),
            Err(e) => {
                let message = format!("failed to start the http-refusing proxy: {e}");
                for job in jobs {
                    let _ = job.reply.send(Err(message.clone().into()));
                }
                return;
            }
        }
    };

    // Servo sends every http and https connection through the proxy, which
    // checks each destination when it connects. These three preferences replace
    // the environment's proxy settings, which `Preferences::default()` would
    // otherwise copy in, so a proxy variable cannot take a request out of the
    // check.
    let prefs = Preferences {
        user_agent: user_agent().to_string(),
        network_http_proxy_uri: http_proxy.as_ref().unwrap_or(&proxy).url(),
        network_https_proxy_uri: proxy.url(),
        network_http_no_proxy: String::new(),
        ..Default::default()
    };
    // Servo adds the bundle to the operating system's roots. It drops a file it
    // cannot read without a word, which is why `configure` checked it.
    let opts = Opts {
        certificate_path: config()
            .ca_bundle
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let servo = ServoBuilder::default()
        .opts(opts)
        .preferences(prefs)
        .event_loop_waker(Box::new(NoopWaker))
        .build();
    // Loads with no live webview go to this delegate. That covers a request
    // from a render that has already returned, and `navigator.sendBeacon` from
    // a live page, because beacons are built without a webview id. Beacons are
    // therefore always cancelled, which fails closed. Service-worker script
    // fetches would also land here, but service workers are off by default.
    // Dropping a load would let Servo fetch it unchecked, so cancel it.
    servo.set_delegate(Rc::new(CancelUnhandledLoads));

    let context =
        match SoftwareRenderingContext::new(PhysicalSize::new(VIEWPORT_WIDTH, VIEWPORT_HEIGHT)) {
            Ok(context) => Rc::new(context),
            Err(e) => {
                let message = format!("failed to create Servo rendering context: {e:?}");
                for job in jobs {
                    let _ = job.reply.send(Err(message.clone().into()));
                }
                return;
            }
        };
    let _ = context.make_current();

    for mut job in jobs {
        if SHUTTING_DOWN.load(Ordering::Acquire) {
            break;
        }
        if job.cancelled.load(Ordering::Acquire) {
            continue;
        }
        let started_at = Instant::now();
        // Published before the caller learns the job started, so a caller
        // queued behind this job can tell when this thread is stuck.
        set_busy_until(Some(started_at + job.timeout + REPLY_SLACK));
        if let Some(started) = job.started.take() {
            let _ = started.send(started_at);
        }
        #[cfg(feature = "__test-hooks")]
        if TEST_PANIC_NEXT_RENDER.swap(false, Ordering::SeqCst) {
            panic!("test-induced render thread panic");
        }
        #[cfg(feature = "__test-hooks")]
        if let Some(stall) = TEST_STALL_NEXT_RENDER
            .lock()
            .ok()
            .and_then(|mut s| s.take())
        {
            thread::sleep(stall);
        }
        let result = render_one(&servo, &context, &job, started_at);
        set_busy_until(None);
        let _ = job.reply.send(result);
    }
}

/// Cancels every load that is not tied to a live webview: a request from a
/// finished render, and any `navigator.sendBeacon` call.
struct CancelUnhandledLoads;

impl ServoDelegate for CancelUnhandledLoads {
    fn load_web_resource(&self, load: WebResourceLoad) {
        cancel_load(load);
        #[cfg(feature = "__test-hooks")]
        TEST_UNHANDLED_CANCELS.fetch_add(1, Ordering::SeqCst);
    }
}

/// Loads the servo-level delegate has cancelled, that is, loads with no live
/// webview.
#[cfg(feature = "__test-hooks")]
static TEST_UNHANDLED_CANCELS: AtomicU64 = AtomicU64::new(0);

/// How many loads with no live webview the servo-level delegate has cancelled,
/// so a test can show that one reached it. A test hook behind the non-default
/// `__test-hooks` feature.
#[cfg(feature = "__test-hooks")]
#[doc(hidden)]
pub fn test_unhandled_load_cancels() -> u64 {
    TEST_UNHANDLED_CANCELS.load(Ordering::SeqCst)
}

/// Servo calls `wake` from its own threads. This thread spins the event loop
/// on a fixed cadence, so it does not need to be woken.
struct NoopWaker;

impl EventLoopWaker for NoopWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(NoopWaker)
    }

    fn wake(&self) {}
}

/// What the page script last reported, and how often it has reported.
#[derive(Default)]
struct Snapshot {
    /// Which document the snapshot belongs to. Replies from an earlier
    /// document's evaluation are ignored.
    generation: u32,
    title: String,
    text: String,
    /// A script evaluation is in flight.
    pending: bool,
    /// Successful samples received so far.
    samples: u32,
    /// The top-level DOM matches one of Servo’s error templates.
    error_page: bool,
    /// The error page is Servo's "Certificate error" page.
    certificate_error: bool,
    pending_requests: usize,
    completed_requests: usize,
}

/// Receives the page's resource requests. Every load is held until the render
/// loop has checked its destination; then it is proxied, blocked or dropped
/// (which lets Servo make it as usual).
#[derive(Default)]
struct PageDelegate {
    held: RefCell<Vec<WebResourceLoad>>,
    /// When the page last started any request.
    last_request: Cell<Option<Instant>>,
}

impl WebViewDelegate for PageDelegate {
    fn load_web_resource(&self, _webview: WebView, load: WebResourceLoad) {
        self.last_request.set(Some(Instant::now()));
        self.held.borrow_mut().push(load);
    }
}

/// Whether a request is made here instead of by Servo: a GET from a script
/// (XHR or fetch, which have no destination) to the page's own origin. The
/// request body is not available to the embedder, so other methods are left
/// to Servo, and cross-origin requests are left to Servo's CORS handling.
fn should_proxy(
    destination: Destination,
    method: &str,
    url: &url::Url,
    referrer: Option<&url::Url>,
) -> bool {
    destination == Destination::None
        && method == "GET"
        && matches!(url.scheme(), "http" | "https")
        && referrer.is_some_and(|r| r.origin() == url.origin())
}

/// Whether a load is a WebSocket opening handshake. Servo's WebSocket loader
/// sets `Upgrade: websocket` on the request before it fetches it.
fn is_websocket_handshake(headers: &HeaderMap) -> bool {
    headers
        .get(UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
}

/// Whether a request asks for an event stream, as `EventSource` does with
/// `Accept: text/event-stream`. The media type is compared case-insensitively,
/// ignoring any parameters.
fn is_event_stream(headers: &HeaderMap) -> bool {
    headers.get_all(ACCEPT).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').any(|range| {
                range
                    .split(';')
                    .next()
                    .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
            })
        })
    })
}

/// A response fetched on the page's behalf.
struct ProxiedResponse {
    url: url::Url,
    status: reqwest::StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

type ProxyResult = Result<ProxiedResponse, String>;

/// A request from a redirect chain to the render thread, which alone can read
/// and write Servo's cookie jar. The chain is async and runs on the runtime, so
/// it asks for cookies over this channel and receives only plain strings.
enum CookieRequest {
    /// The `Cookie` header for a request to `url`, if the jar has any cookies
    /// for it.
    Read {
        url: url::Url,
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    /// The `Set-Cookie` headers a response from `url` carried.
    Store {
        url: url::Url,
        set_cookies: Vec<String>,
    },
}

/// The chain's end of the cookie channel.
#[derive(Clone)]
struct CookieLink(mpsc::Sender<CookieRequest>);

impl CookieLink {
    /// The jar's `Cookie` header for `url`. Requests are answered in order, so
    /// the answer reflects every `store` sent before it.
    async fn header_for(&self, url: &url::Url) -> Result<Option<String>, String> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.0
            .send(CookieRequest::Read {
                url: url.clone(),
                reply,
            })
            .map_err(|_| "the render thread stopped".to_string())?;
        answer
            .await
            .map_err(|_| "the render thread did not answer".to_string())
    }

    /// Store the `Set-Cookie` headers of a response from `url`, so the next hop
    /// is sent them.
    fn store(&self, url: &url::Url, set_cookies: Vec<String>) {
        if !set_cookies.is_empty() {
            let _ = self.0.send(CookieRequest::Store {
                url: url.clone(),
                set_cookies,
            });
        }
    }
}

/// Requests made on the page's behalf that have not been answered yet.
struct Proxy {
    runtime: tokio::runtime::Handle,
    allow_private: bool,
    next_id: u64,
    /// Loads whose destination is being resolved and checked.
    checking: HashMap<u64, WebResourceLoad>,
    /// Loads whose request we make ourselves.
    in_flight: HashMap<u64, WebResourceLoad>,
    /// The spawned fetch task for each in-flight request.
    tasks: HashMap<u64, tokio::task::JoinHandle<()>>,
    /// When a request last started or finished.
    last_activity: Option<Instant>,
    check_tx: mpsc::Sender<(u64, Result<Vec<IpAddr>, String>)>,
    check_rx: mpsc::Receiver<(u64, Result<Vec<IpAddr>, String>)>,
    done_tx: mpsc::Sender<(u64, ProxyResult)>,
    done_rx: mpsc::Receiver<(u64, ProxyResult)>,
    /// The redirect chains' end of the cookie channel.
    cookies: CookieLink,
    /// Answers the redirect chains' cookie requests on the render thread.
    cookie_rx: mpsc::Receiver<CookieRequest>,
}

impl Proxy {
    fn new(runtime: tokio::runtime::Handle, allow_private: bool) -> Self {
        let (done_tx, done_rx) = mpsc::channel();
        let (check_tx, check_rx) = mpsc::channel();
        let (cookie_tx, cookie_rx) = mpsc::channel();
        Self {
            runtime,
            allow_private,
            next_id: 0,
            checking: HashMap::new(),
            in_flight: HashMap::new(),
            tasks: HashMap::new(),
            last_activity: None,
            check_tx,
            check_rx,
            done_tx,
            done_rx,
            cookies: CookieLink(cookie_tx),
            cookie_rx,
        }
    }

    /// Loads still waiting here: being checked, or requested on the page's
    /// behalf.
    fn outstanding(&self) -> usize {
        self.checking.len() + self.in_flight.len()
    }

    /// No check or request is outstanding, and none has started or finished
    /// for `quiet`.
    fn is_idle(&self, now: Instant, quiet: Duration) -> bool {
        self.checking.is_empty()
            && self.in_flight.is_empty()
            && self
                .last_activity
                .is_none_or(|t| now.duration_since(t) >= quiet)
    }

    /// Check a load's destination, then proxy it or hand it back to Servo.
    fn submit(&mut self, load: WebResourceLoad) {
        let url = load.request.url.clone().into_url();
        // Only http(s), data, blob and about are ever allowed; anything else
        // is refused before Servo can fetch it.
        if let Err(e) = check_scheme(&url, allow_http()) {
            tracing::debug!(host = %url.host_str().unwrap_or_default(), error = %e, "blocked a non-http scheme");
            cancel_load(load);
            return;
        }
        // A URL with credentials is refused before Servo sees it. Servo's own
        // fetch of a top-level redirect to such a URL can fail to finish within
        // the render budget, and the page must not carry the
        // credentials to a host that named them in a redirect.
        if !url.username().is_empty() || url.password().is_some() {
            tracing::debug!(host = %url.host_str().unwrap_or_default(), "refused a URL with credentials");
            cancel_load(load);
            return;
        }
        if self.allow_private {
            self.dispatch(load);
            return;
        }
        // Servo connects a WebSocket itself, without the proxy, and resolves
        // the host again after the check. Refusing the handshake here is the
        // only way to keep a rebinding server from pointing the socket at a
        // private address, so pages that use WebSockets lose them in default
        // mode.
        if is_websocket_handshake(&load.request.headers) {
            tracing::debug!(host = %url.host_str().unwrap_or_default(), "refused a WebSocket in default mode");
            cancel_load(load);
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.checking.insert(id, load);
        self.last_activity = Some(Instant::now());
        let host = url.host_str().unwrap_or_default().to_string();
        let tx = self.check_tx.clone();
        let handle = self.runtime.spawn(async move {
            let result = match tokio::time::timeout(REQUEST_TIMEOUT, check_destination(&url)).await
            {
                Ok(result) => result,
                Err(_) => Err(format!("timed out checking {host}")),
            };
            let _ = tx.send((id, result));
        });
        self.tasks.insert(id, handle);
    }

    /// Pass the redirect chains' cookie requests on to Servo's jar. Only this
    /// thread may touch the jar. Nothing here waits for Servo: a read is
    /// answered from a callback that a later `spin_event_loop` runs, so a page
    /// that floods Servo's resource thread cannot hold the render loop past its
    /// deadline (#92).
    fn serve_cookies(&mut self, servo: &Servo) {
        while let Ok(request) = self.cookie_rx.try_recv() {
            match request {
                CookieRequest::Read { url, reply } => {
                    request_cookie_header(servo, &url, reply);
                }
                CookieRequest::Store { url, set_cookies } => {
                    store_set_cookies(servo, &url, &set_cookies);
                }
            }
        }
    }

    /// Hand finished checks back. A refused load becomes a network error in
    /// the page; an allowed one is proxied or left to Servo.
    fn deliver_checks(&mut self) {
        while let Ok((id, result)) = self.check_rx.try_recv() {
            let Some(load) = self.checking.remove(&id) else {
                continue;
            };
            self.tasks.remove(&id);
            self.last_activity = Some(Instant::now());
            match result {
                Ok(_) => self.dispatch(load),
                Err(e) => {
                    tracing::debug!(host = %load.request.url.as_url().host_str().unwrap_or_default(), error = %e, "blocked a non-public request");
                    cancel_load(load);
                }
            }
        }
    }

    /// Make the request here when it is a same-origin script GET, otherwise
    /// drop the load and let Servo make it.
    fn dispatch(&mut self, load: WebResourceLoad) {
        let request = &load.request;
        // An event stream never ends, and the proxy reads a whole body before it
        // returns, so the stream would be cut off. Servo streams it itself.
        let proxied = should_proxy(
            request.destination,
            request.method.as_str(),
            request.url.as_url(),
            request.referrer_url.as_ref().map(|u| u.as_url()),
        ) && !is_event_stream(&request.headers);
        if proxied {
            self.start(load);
        } else {
            release(load);
        }
    }

    /// Proxy a same-origin script GET. Its redirects are followed by
    /// [`fetch_redirect_chain`], never by reqwest, and it stays in its origin.
    fn start(&mut self, load: WebResourceLoad) {
        let request = &load.request;
        let url = strip_userinfo(request.url.clone().into_url());
        let mut headers = request.headers.clone();
        if let Some(referrer) = request.referrer_url.as_ref().map(|u| u.as_url()) {
            if let Ok(value) = HeaderValue::from_str(referrer.as_str()) {
                headers.insert(REFERER, value);
            }
        }
        if let Ok(value) = HeaderValue::from_str(user_agent()) {
            headers.insert(UA_HEADER, value);
        }
        let chain = Chain {
            headers,
            cookies: self.cookies.clone(),
            script_origin: url.origin(),
            check_addresses: !self.allow_private,
            allow_http: allow_http(),
        };
        self.spawn_chain(load, url, chain);
    }

    /// Run the redirect chain for `load` on the runtime, and deliver its final
    /// response, or its failure, back to the render loop.
    fn spawn_chain(&mut self, load: WebResourceLoad, url: url::Url, chain: Chain) {
        let id = self.next_id;
        self.next_id += 1;
        self.in_flight.insert(id, load);
        self.last_activity = Some(Instant::now());
        let done = self.done_tx.clone();
        // Counts this task being dropped before it finished, which is what
        // `abort()` does; a detached handle lets the task run to the end. It is
        // made out here and moved in, so it is dropped even if the task is
        // aborted before its first poll.
        #[cfg(feature = "__test-hooks")]
        let aborted = TaskAbortProbe(true);
        let handle = self.runtime.spawn(async move {
            #[cfg(feature = "__test-hooks")]
            let mut aborted = aborted;
            let result = tokio::time::timeout(REQUEST_TIMEOUT, fetch_redirect_chain(url, chain))
                .await
                .unwrap_or_else(|_| {
                    Err(format!(
                        "no response within {} seconds",
                        REQUEST_TIMEOUT.as_secs()
                    ))
                });
            #[cfg(feature = "__test-hooks")]
            {
                aborted.0 = false;
            }
            let _ = done.send((id, result));
        });
        self.tasks.insert(id, handle);
    }

    /// Cancel every load that is still waiting, so none is dropped and
    /// released to Servo without a decision.
    fn cancel_all(&mut self) {
        for (_, load) in self.checking.drain() {
            cancel_load(load);
        }
        for (_, load) in self.in_flight.drain() {
            cancel_load(load);
        }
        for (_, handle) in self.tasks.drain() {
            handle.abort();
        }
    }

    /// Hand finished requests back to Servo. A failed request becomes a
    /// network error in the page.
    fn deliver_finished(&mut self, servo: &Servo) {
        while let Ok((id, result)) = self.done_rx.try_recv() {
            let Some(load) = self.in_flight.remove(&id) else {
                continue;
            };
            self.tasks.remove(&id);
            self.last_activity = Some(Instant::now());
            match result {
                Ok(response) => {
                    store_set_cookies(servo, &response.url, &set_cookie_values(&response.headers));
                    let mut headers = response.headers;
                    strip_hop_by_hop(&mut headers);
                    let reason = response
                        .status
                        .canonical_reason()
                        .unwrap_or("")
                        .as_bytes()
                        .to_vec();
                    let mut intercepted = load.intercept(
                        WebResourceResponse::new(response.url)
                            .headers(headers)
                            .status_code(response.status)
                            .status_message(reason),
                    );
                    if !response.body.is_empty() {
                        intercepted.send_body_data(response.body);
                    }
                    intercepted.finish();
                }
                Err(e) => {
                    tracing::debug!(host = %load.request.url.as_url().host_str().unwrap_or_default(), error = %e, "page request failed");
                    cancel_load(load);
                }
            }
        }
    }
}

/// What one proxied request needs to follow its redirects.
struct Chain {
    headers: HeaderMap,
    cookies: CookieLink,
    /// The origin the script request must stay in. A redirect that leaves it is
    /// refused: Servo's CORS check does not run on a response it did not fetch.
    /// See https://github.com/kerryhatcher/CherryPi-Fetch/issues/19.
    script_origin: url::Origin,
    /// Whether each hop's address is checked. Off only with
    /// `allow_private_networks`, for local testing.
    check_addresses: bool,
    /// Whether an `http:` hop may be requested. Every hop is checked, so one
    /// that redirects from https to http is refused unless this is set.
    allow_http: bool,
}

/// Follow `url`'s redirects ourselves, whatever the request, and return the
/// final response. reqwest never follows a redirect here. Every hop is checked
/// before it is requested and pinned to the addresses it was checked at. Each
/// hop is sent the jar's cookies for its own URL, and each hop's `Set-Cookie` is
/// stored for the hops after it. The first hop is requested the same way, so the
/// same rules apply to it.
async fn fetch_redirect_chain(url: url::Url, chain: Chain) -> ProxyResult {
    let mut url = url;
    for _ in 0..MAX_REDIRECTS {
        if url.origin() != chain.script_origin {
            return Err("a script request was redirected to another origin".to_string());
        }
        check_scheme(&url, chain.allow_http)?;
        let addrs = if chain.check_addresses {
            check_destination(&url).await?
        } else {
            Vec::new()
        };
        let client = pinned_client(&url, &addrs)?;
        // The jar's cookies for this URL replace whatever the page sent, so a
        // cookie for one host never goes to another.
        let mut hop_headers = chain.headers.clone();
        hop_headers.remove(COOKIE);
        if let Some(cookie) = chain.cookies.header_for(&url).await? {
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                hop_headers.insert(COOKIE, value);
            }
        }
        let response = fetch(client, url.clone(), hop_headers).await?;
        let Some(location) = redirect_location(&response) else {
            return Ok(response);
        };
        chain
            .cookies
            .store(&url, set_cookie_values(&response.headers));
        // The next iteration checks the target's scheme and origin before
        // anything is requested from it.
        url = strip_userinfo(url.join(location).map_err(|e| e.to_string())?);
    }
    Err(format!("more than {MAX_REDIRECTS} redirects"))
}

/// Build the client for one proxied request. It never follows a redirect: the
/// chain does. Connections are pinned to `addrs`, the addresses the check
/// resolved, so a second DNS answer cannot move a connection to a private host.
/// Empty `addrs` leaves resolution to reqwest, which happens only with
/// `allow_private_networks`.
fn pinned_client(url: &url::Url, addrs: &[IpAddr]) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent())
        .timeout(REQUEST_TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    builder = builder.use_preconfigured_tls(proxy_tls_config()?);
    if let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) {
        let sockets: Vec<std::net::SocketAddr> = addrs
            .iter()
            .map(|ip| std::net::SocketAddr::new(*ip, port))
            .collect();
        if !sockets.is_empty() {
            builder = builder.resolve_to_addrs(host, &sockets);
        }
    }
    builder
        .build()
        .map_err(|e| format!("could not build the proxy client: {e}"))
}

/// Hand a load back to Servo, which makes the request itself. Dropping a load
/// does the same thing, so this is the one place a load is allowed through. Every
/// connection that results goes through the checking proxy, which checks the
/// destination when it connects. Counted for the debug log.
fn release(load: WebResourceLoad) {
    let released = RELEASED_LOADS.fetch_add(1, Ordering::Relaxed) + 1;
    tracing::trace!(released, "handed a load back to Servo");
    drop(load);
}

/// Loads handed back to Servo since the process started.
static RELEASED_LOADS: AtomicU64 = AtomicU64::new(0);

/// Cancel a load that was not allowed to proceed. Dropping one instead would
/// let Servo fetch it without a check.
fn cancel_load(load: WebResourceLoad) {
    let url = load.request.url.clone().into_url();
    load.intercept(WebResourceResponse::new(url)).cancel();
    // Counted after the cancel, so a test sees cancels that happened.
    #[cfg(feature = "__test-hooks")]
    TEST_LOAD_CANCELS.fetch_add(1, Ordering::SeqCst);
}

/// The `Location` of a response that redirects. Only 301, 302, 303, 307 and 308
/// with a `Location` are redirects. Any other response, such as a 300 or a 304,
/// is the final response.
fn redirect_location(response: &ProxiedResponse) -> Option<&str> {
    if !matches!(response.status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    response
        .headers
        .get(reqwest::header::LOCATION)?
        .to_str()
        .ok()
}

/// Request `url` with GET. The page's own `Accept-Encoding` is dropped: reqwest
/// advertises the encodings it decodes and the body is delivered decoded.
async fn fetch(client: reqwest::Client, url: url::Url, mut headers: HeaderMap) -> ProxyResult {
    headers.remove(ACCEPT_ENCODING);
    let mut response = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let url = response.url().clone();
    let status = response.status();
    let headers = response.headers().clone();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > MAX_PROXY_BODY {
            return Err(format!("response body exceeds {MAX_PROXY_BODY} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(ProxiedResponse {
        url,
        status,
        headers,
        body,
    })
}

/// The `Set-Cookie` header values of a response, as text.
fn set_cookie_values(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_string))
        .collect()
}

/// Store `set_cookies`, received from `url`, in Servo's jar. Servo stores only
/// the responses it fetched itself, so the cookies of a proxied response are
/// stored here. Must run on the render thread.
///
/// The store is sent without waiting for it: Servo's synchronous form blocks
/// until its resource thread answers, which a flooding page can delay without
/// bound (#92). Every cookie operation goes to that one thread over one
/// channel, in order, so a read or a request sent after this store still sees
/// the stored cookie.
fn store_set_cookies(servo: &Servo, url: &url::Url, set_cookies: &[String]) {
    for text in set_cookies {
        if let Ok(cookie) = cookie::Cookie::parse(text.clone()) {
            servo.site_data_manager().set_cookie_for_url(
                url.clone(),
                cookie.into_owned(),
                Some(Box::new(|| {})),
            );
        }
    }
}

/// Ask Servo's jar for the `Cookie` header of a request to `url`, and send it,
/// or `None` if the jar has no cookies for it, to `reply`. The answer arrives
/// in a later `spin_event_loop`, so this never blocks. Must run on the render
/// thread.
fn request_cookie_header(
    servo: &Servo,
    url: &url::Url,
    reply: tokio::sync::oneshot::Sender<Option<String>>,
) {
    servo.site_data_manager().cookies_for_url_async(
        url.clone(),
        CookieSource::HTTP,
        move |cookies| {
            let _ = reply.send(cookie_header(&cookies));
        },
    );
}

/// The `Cookie` header for `cookies`, or `None` if there are none.
fn cookie_header(cookies: &[cookie::Cookie<'static>]) -> Option<String> {
    if cookies.is_empty() {
        return None;
    }
    let pairs: Vec<String> = cookies
        .iter()
        .map(|c| format!("{}={}", c.name(), c.value()))
        .collect();
    Some(pairs.join("; "))
}

/// Forget everything earlier renders left behind: cookies, web storage and
/// cached responses. Each render then behaves like a first visit, so a site
/// whose bot protection flagged one visit does not block every later one.
///
/// Only web storage is listed here, because listing cookies would wait on
/// Servo's resource thread. The cookies are cleared without waiting: the clear
/// is queued on that thread ahead of every request of the next page, so the
/// page never sees an earlier render's cookies. Clearing the cache still waits,
/// because Servo has no form of it that does not; the render watchdog covers
/// it (#92).
fn reset_site_state(servo: &Servo) {
    let storage = StorageType::Local | StorageType::Session;
    let sites = servo.site_data_manager().site_data(storage);
    let names: Vec<String> = sites.iter().map(|site| site.name()).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    servo.site_data_manager().clear_site_data(&names, storage);
    servo
        .site_data_manager()
        .clear_cookies(Some(Box::new(|| {})));
    servo.network_manager().clear_cache();
}

fn render_one(
    servo: &Servo,
    context: &Rc<SoftwareRenderingContext>,
    job: &Job,
    started_at: Instant,
) -> Result<RenderedPage, Failure> {
    reset_site_state(servo);
    let rendering: Rc<dyn RenderingContext> = context.clone();
    let delegate = Rc::new(PageDelegate::default());
    let user_content = Rc::new(UserContentManager::new(servo));
    user_content.add_script(Rc::new(UserScript::from(include_str!(
        "request_tracker.js"
    ))));
    let webview: WebView = WebViewBuilder::new(servo, rendering)
        .user_content_manager(user_content)
        .url(job.url.clone())
        .delegate(delegate.clone())
        .build();
    let mut proxy = Proxy::new(job.runtime.clone(), allow_private_networks());

    let snapshot = Rc::new(RefCell::new(Snapshot::default()));
    let deadline = started_at + job.timeout;
    let mut loaded_at: Option<Instant> = None;
    let mut last_sample: Option<Instant> = None;
    let mut seen_samples = 0;
    let mut seen_completed = 0;
    let mut last_tracked_activity: Option<Instant> = None;
    let mut stable = 0;
    let mut last_text: Option<String> = None;
    let mut settled;
    #[cfg(feature = "__test-hooks")]
    let mut forced_failure = false;

    let mut cancelled = false;
    loop {
        if job.cancelled.load(Ordering::Acquire) {
            cancelled = true;
            settled = false;
            break;
        }
        // Servo's callbacks run inside spin_event_loop, so no RefCell borrow is
        // held across this call.
        servo.spin_event_loop();
        let now = Instant::now();

        let held: Vec<WebResourceLoad> = delegate.held.borrow_mut().drain(..).collect();
        for load in held {
            if proxy.outstanding() >= MAX_OUTSTANDING_LOADS {
                // Every load Servo is still waiting on costs its resource thread
                // work on each new request, so a page that floods requests is
                // refused past the cap instead of slowing every render (#92).
                tracing::debug!(
                    host = %load.request.url.as_url().host_str().unwrap_or_default(),
                    limit = MAX_OUTSTANDING_LOADS,
                    "refused a load over the outstanding-load cap"
                );
                cancel_load(load);
                continue;
            }
            proxy.submit(load);
        }
        proxy.serve_cookies(servo);
        proxy.deliver_checks();
        proxy.deliver_finished(servo);

        #[cfg(feature = "__test-hooks")]
        if !proxy.in_flight.is_empty()
            && !proxy.tasks.is_empty()
            && TEST_FAIL_WITH_PENDING.swap(false, Ordering::SeqCst)
        {
            forced_failure = true;
            settled = false;
            break;
        }

        let status = webview.load_status();
        if status == LoadStatus::Complete {
            loaded_at.get_or_insert(now);
        } else if loaded_at.is_some() {
            // A new document started loading after the last one finished, for
            // example when a bot check reloads the page. Wait for it instead.
            // Its text, and any evaluation still running in it, belong to
            // the old document, so start over.
            loaded_at = None;
            stable = 0;
            last_text = None;
            last_sample = None;
            seen_samples = 0;
            seen_completed = 0;
            last_tracked_activity = None;
            let generation = snapshot.borrow().generation.wrapping_add(1);
            *snapshot.borrow_mut() = Snapshot {
                generation,
                ..Snapshot::default()
            };
        }

        // Sample as soon as the document exists, so a page that never finishes
        // loading still yields its text. Only a loaded page can settle.
        if status != LoadStatus::Started {
            let due = last_sample.is_none_or(|t| now.duration_since(t) >= SAMPLE_INTERVAL);
            if due && !snapshot.borrow().pending {
                last_sample = Some(now);
                snapshot.borrow_mut().pending = true;
                let generation = snapshot.borrow().generation;
                let shared = snapshot.clone();
                // Every sample uses the cheap innerText script, in both formats.
                // The Markdown conversion runs once, after the loop.
                webview.evaluate_javascript(&snapshot_scripts().text, move |result| {
                    let mut snap = shared.borrow_mut();
                    if snap.generation != generation {
                        return;
                    }
                    snap.pending = false;
                    if let Ok(JSValue::Object(fields)) = result {
                        snap.title = string_field(&fields, "title");
                        snap.text = string_field(&fields, "text");
                        snap.error_page = string_field(&fields, "error_page") == "yes";
                        snap.certificate_error =
                            string_field(&fields, "certificate_error") == "yes";
                        snap.pending_requests = string_field(&fields, "pending_requests")
                            .parse()
                            .unwrap_or(0);
                        snap.completed_requests = string_field(&fields, "completed_requests")
                            .parse()
                            .unwrap_or(0);
                        snap.samples += 1;
                    }
                });
            }

            // Count a sample only once it has arrived, and only compare texts
            // from distinct samples.
            let snap = snapshot.borrow();
            if snap.samples > seen_samples {
                seen_samples = snap.samples;
                if snap.pending_requests > 0 || snap.completed_requests > seen_completed {
                    last_tracked_activity = Some(now);
                }
                seen_completed = snap.completed_requests;
                // Compare the sanitized text: a page that is only control
                // characters has no text to settle on.
                let sample = sanitize_control(&snap.text);
                if last_text.as_deref() == Some(sample.as_str()) {
                    stable += 1;
                } else {
                    stable = 0;
                    last_text = Some(sample);
                }
            }
        }

        if snapshot.borrow().pending_requests > 0 {
            last_tracked_activity = Some(now);
        }
        let network_quiet = snapshot.borrow().pending_requests == 0
            && last_tracked_activity.is_none_or(|t| now.duration_since(t) >= NETWORK_QUIET)
            && proxy.is_idle(now, NETWORK_QUIET)
            && delegate
                .last_request
                .get()
                .is_none_or(|t| now.duration_since(t) >= NETWORK_QUIET);
        // An empty page is not settled: a bot check may be about to reload it.
        let has_text = last_text.as_deref().is_some_and(|t| !t.trim().is_empty());
        settled = stable >= STABLE_SAMPLES
            && has_text
            && network_quiet
            && loaded_at.is_some_and(|loaded| now.duration_since(loaded) >= MIN_SETTLE);
        if settled || now >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Convert to Markdown once, from the page as it stands when sampling stops.
    // This runs before the snapshot is borrowed: the conversion's wait spins the
    // event loop, and a sample still in flight writes to the snapshot.
    let markdown_body = if job.format == OutputFormat::Markdown
        && !cancelled
        && snapshot.borrow().samples > 0
        && !snapshot.borrow().error_page
    {
        convert_markdown(servo, &webview, deadline + MARKDOWN_GRACE)
    } else {
        None
    };

    let result = (|| {
        if cancelled {
            return Err("render cancelled".to_string().into());
        }
        #[cfg(feature = "__test-hooks")]
        if forced_failure {
            return Err("test failure with pending work".to_string().into());
        }
        let snap = snapshot.borrow();
        // A page that imitates a Servo error template is classified as failed.
        if snap.error_page {
            // Servo's error page is showing, so the main document did not load. The
            // first line of its text is Servo's reason, such as "Could not load the
            // requested page: client error (Connect)". The rest of the page (a TLS
            // error page also carries the certificate) is left out.
            let text = normalize_text(&sanitize_control(&snap.text));
            let reason: String = text
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect();
            if snap.certificate_error {
                // Servo drops the TLS error's source chain, so today the reason is
                // generic ("client error (Connect)"). The text is passed through
                // as Servo gives it; a fix in the Servo fork (#34) improves the
                // text without changing the API.
                return Err(Failure::Certificate {
                    reason: if reason.is_empty() {
                        "the certificate was not accepted".to_string()
                    } else {
                        reason
                    },
                });
            }
            return Err(if reason.is_empty() {
                "the page could not be loaded".to_string()
            } else {
                reason
            }
            .into());
        }
        let stalled = snap.pending
            && last_sample.is_some_and(|sent| Instant::now().duration_since(sent) >= STALL_AFTER);
        let secs = budget_label(job.timeout);
        if snap.samples == 0 {
            return Err(if stalled {
                format!(
                    "page scripts stopped responding before any text could be read (waited {secs})"
                )
            } else {
                format!("page did not finish loading within {secs}")
            }
            .into());
        }
        let text = if job.format == OutputFormat::Markdown {
            // No conversion means its script never replied in time, or the eval
            // itself failed: the page's scripts are not responding.
            let Some(converted) = markdown_body.as_deref() else {
                return Err(format!(
                    "page scripts stopped responding while converting it to Markdown (waited {secs})"
                )
                .into());
            };
            normalize_markdown(&sanitize_control(&converted.replace("\r\n", "\n")))
        } else {
            normalize_text(&sanitize_control(&snap.text))
        };
        let incomplete = if settled {
            None
        } else if text.is_empty() {
            Some(format!(
            "the page showed no readable text after {secs}. The site may be blocking \
             automated browsers, or the page may need a login. Fetching it again is unlikely to help."
        ))
        } else if stalled {
            Some(
                "the page's scripts stopped responding, probably waiting on a request that never \
             finished. This text was captured before that and may be missing content."
                    .to_string(),
            )
        } else if loaded_at.is_none() {
            Some(format!(
                "the page was still loading after {secs}. Some content may be missing."
            ))
        } else if snap.pending_requests > 0 || !proxy.in_flight.is_empty() {
            Some(format!(
            "the page was still waiting on its own requests after {secs}. Some content may be missing."
        ))
        } else {
            Some(format!(
                "the page was still changing after {secs}. Some content may be missing."
            ))
        };
        let title = sanitize_control(&snap.title)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        Ok(RenderedPage {
            title,
            text,
            incomplete,
        })
    })();
    cancel_pending(&mut proxy, &delegate);
    // A panic here would unwind the render thread and take Servo down with it,
    // so report the leftover state and keep the thread alive.
    let clean = delegate.held.borrow().is_empty()
        && proxy.checking.is_empty()
        && proxy.in_flight.is_empty()
        && proxy.tasks.is_empty();
    debug_assert!(clean, "render cleanup left pending loads or tasks");
    if !clean {
        tracing::error!("render cleanup left pending loads or tasks");
    }
    result
}

#[cfg(feature = "__test-hooks")]
static TEST_FAIL_WITH_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(feature = "__test-hooks")]
static TEST_PANIC_NEXT_RENDER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Makes the next render's render thread panic, after the render has started.
/// A test hook behind the non-default `__test-hooks` feature.
#[cfg(feature = "__test-hooks")]
pub fn test_panic_next_render() {
    TEST_PANIC_NEXT_RENDER.store(true, Ordering::SeqCst);
}

#[cfg(feature = "__test-hooks")]
static TEST_STALL_NEXT_RENDER: Mutex<Option<Duration>> = Mutex::new(None);

/// Makes the next render's render thread block for `stall` after the render
/// has started, as a thread stuck in a call into Servo would. A test hook
/// behind the non-default `__test-hooks` feature.
#[cfg(feature = "__test-hooks")]
#[doc(hidden)]
pub fn test_stall_next_render(stall: Duration) {
    if let Ok(mut guard) = TEST_STALL_NEXT_RENDER.lock() {
        *guard = Some(stall);
    }
}
#[cfg(feature = "__test-hooks")]
static TEST_LOAD_CANCELS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "__test-hooks")]
static TEST_TASK_ABORTS: AtomicU64 = AtomicU64::new(0);

/// Counts a proxy task dropped before it finished, that is, aborted.
#[cfg(feature = "__test-hooks")]
struct TaskAbortProbe(bool);

#[cfg(feature = "__test-hooks")]
impl Drop for TaskAbortProbe {
    fn drop(&mut self) {
        if self.0 {
            TEST_TASK_ABORTS.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Arm a failure once a proxied load and its task are both pending.
#[cfg(feature = "__test-hooks")]
#[doc(hidden)]
pub fn test_fail_with_pending() {
    TEST_FAIL_WITH_PENDING.store(true, Ordering::SeqCst);
}

/// Counts of load cancellations and of proxy tasks dropped unfinished (aborted).
#[cfg(feature = "__test-hooks")]
#[doc(hidden)]
pub fn test_pending_cleanup_counts() -> (u64, u64) {
    (
        TEST_LOAD_CANCELS.load(Ordering::SeqCst),
        TEST_TASK_ABORTS.load(Ordering::SeqCst),
    )
}

#[cfg(feature = "__test-hooks")]
static CLEANUP_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Count completed per-render cleanups for regression tests.
#[cfg(feature = "__test-hooks")]
#[doc(hidden)]
pub fn test_cleanup_count() -> u64 {
    CLEANUP_COUNT.load(std::sync::atomic::Ordering::SeqCst)
}

/// Cancel every load that is still waiting, in the proxy and in the delegate,
/// so none is dropped and released to Servo without a decision.
fn cancel_pending(proxy: &mut Proxy, delegate: &PageDelegate) {
    proxy.cancel_all();
    let held: Vec<WebResourceLoad> = delegate.held.borrow_mut().drain(..).collect();
    for load in held {
        cancel_load(load);
    }
    #[cfg(feature = "__test-hooks")]
    CLEANUP_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Limit blank lines outside fenced code while preserving fenced content.
fn normalize_markdown(text: &str) -> String {
    let mut result = Vec::new();
    let mut fence: Option<(String, usize)> = None;
    let mut blanks = 0;
    for line in text.lines() {
        if let Some((prefix, count)) = &fence {
            if let Some(rest) = line.strip_prefix(prefix.as_str()) {
                let ticks = rest.bytes().take_while(|b| *b == b'`').count();
                if ticks >= *count && rest[ticks..].trim().is_empty() {
                    fence = None;
                }
            }
            result.push(line.to_string());
            continue;
        }
        let prefix_len = line
            .bytes()
            .take_while(|b| matches!(b, b' ' | b'>' | b'\t'))
            .count();
        let mut rest = &line[prefix_len..];
        let mut prefix = line[..prefix_len].to_string();
        // A fence can start on the same line as a list marker; its closing
        // fence uses the marker's width as indentation.
        let marker_len =
            if rest.starts_with("- ") || rest.starts_with("+ ") || rest.starts_with("* ") {
                2
            } else {
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                if digits > 0
                    && (rest[digits..].starts_with(". ") || rest[digits..].starts_with(") "))
                {
                    digits + 2
                } else {
                    0
                }
            };
        if marker_len > 0 {
            prefix.push_str(&" ".repeat(marker_len));
            rest = &rest[marker_len..];
        }
        let ticks = rest.bytes().take_while(|b| *b == b'`').count();
        if ticks >= 3 && !rest[ticks..].contains('`') {
            fence = Some((prefix, ticks));
        }
        let line = line.trim_end();
        if line.is_empty() {
            blanks += 1;
            if blanks > 2 {
                continue;
            }
        } else {
            blanks = 0;
        }
        result.push(line.to_string());
    }
    // Remove surrounding empty lines without trimming code content.
    while result.first().is_some_and(|line| line.is_empty()) {
        result.remove(0);
    }
    while fence.is_none() && result.last().is_some_and(|line| line.is_empty()) {
        result.pop();
    }
    result.join("\n")
}

fn normalize_text(text: &str) -> String {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remove C0 and C1 control characters other than newline and tab, and the
/// bidi overrides and isolates, so a page cannot inject terminal escapes or
/// reorder terminal output. Vertical tab, form feed and NEL become spaces so
/// they still separate words; carriage return is removed.
fn sanitize_control(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' | '\t' => Some(c),
            // Keep word separators, so a page's layout does not glue words.
            '\u{0b}' | '\u{0c}' | '\u{85}' => Some(' '),
            // Bidi overrides and isolates can reorder a caller's output.
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => None,
            _ if c.is_control() => None,
            _ => Some(c),
        })
        .collect()
}

fn string_field(fields: &HashMap<String, JSValue>, key: &str) -> String {
    match fields.get(key) {
        Some(JSValue::String(value)) => value.clone(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    /// The visible text is written by a script after load, so the raw HTML
    /// only contains "loading". A hidden element must not show up.
    const SPA: &str = "<html><head><title>SPA Test</title></head><body>\
        <div id=\"app\">loading</div>\
        <div style=\"display:none\">hidden-dropdown-marker</div>\
        <script>setTimeout(function(){document.getElementById('app').textContent='rendered-by-javascript-marker ua:'+navigator.userAgent;},300);</script>\
        </body></html>";

    /// Makes a synchronous XHR to an endpoint that never answers, then one
    /// that echoes the request's cookies and sets a new one.
    const SYNC_XHR: &str = "<html><head><title>Sync XHR</title></head><body>\
        <div id=\"out\">before</div>\
        <script>\
        document.cookie = 'page=1';\
        var out = [];\
        try { var x = new XMLHttpRequest(); x.open('GET', '/hang', false); x.send(); out.push('hang-answered'); }\
        catch (e) { out.push('hang-failed'); }\
        var y = new XMLHttpRequest(); y.open('GET', '/cookies', false); y.send();\
        out.push('server-saw:' + y.responseText);\
        out.push('page-sees:' + document.cookie);\
        document.getElementById('out').textContent = out.join(' ');\
        </script></body></html>";

    /// Reports the cookies and storage left by an earlier visit, then leaves
    /// some of its own for the next visit to find.
    const STATE: &str = "<html><head><title>State</title></head><body>\
        <div id=\"out\">before</div>\
        <script>\
        document.getElementById('out').textContent = 'cookie:[' + document.cookie + '] stored:[' \
            + localStorage.getItem('left') + '] session:[' + sessionStorage.getItem('left') + ']';\
        document.cookie = 'left=1; Max-Age=3600';\
        localStorage.setItem('left', '1');\
        sessionStorage.setItem('left', '1');\
        </script></body></html>";

    /// A page whose title and text carry terminal escapes: ESC, the C1 CSI
    /// (U+009B) and an OSC.
    const ESCAPES: &str = "<html><head><title>Escapes</title></head><body>\
        <div id='out'>before</div>\
        <script>\
        var esc = String.fromCharCode(27), bel = String.fromCharCode(7), csi = String.fromCharCode(155);\
        document.title = 'esc' + esc + '[31mred' + esc + '[0m';\
        document.getElementById('out').textContent = 'a' + esc + '[2Jb' + esc + ']0;title' + bel + 'c' + csi + '31md';\
        </script></body></html>";

    /// A page whose only text is an escape character.
    const ONLY_ESCAPE: &str = "<html><head><title>Only esc</title></head><body>\
        <div id='out'>x</div>\
        <script>document.getElementById('out').textContent = String.fromCharCode(27);</script>\
        </body></html>";

    /// A page whose same-origin XHR is redirected to another origin (another
    /// port on loopback). This test runs with private networks allowed, so the
    /// address check is off; the refusal here is the origin check.
    const REDIRECT: &str = "<html><head><title>Redirect</title></head><body>\
        <div id=\"out\">before</div>\
        <script>\
        var x = new XMLHttpRequest();\
        x.open('GET', '/redirect', true);\
        x.onload = function () { document.getElementById('out').textContent = 'redirect-followed'; };\
        x.onerror = function () { document.getElementById('out').textContent = 'redirect-blocked'; };\
        x.send();\
        </script></body></html>";

    /// Serve `page` at `/`. `/hang` never answers, and `/cookies` echoes the
    /// request's Cookie header and sets `server=2`.
    fn serve(page: &'static str) -> url::Url {
        serve_with_hits(page).0
    }

    fn serve_with_hits(
        page: &'static str,
    ) -> (url::Url, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let (hits, received) = tokio::sync::mpsc::unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let hits = hits.clone();
                thread::spawn(move || handle(stream, page, hits));
            }
        });
        (
            url::Url::parse(&format!("http://{addr}/")).unwrap(),
            received,
        )
    }

    fn handle(mut stream: TcpStream, page: &str, hits: tokio::sync::mpsc::UnboundedSender<String>) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        let _ = reader.read_line(&mut request_line);
        let mut cookies = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("cookie") {
                    cookies = value.trim().to_string();
                }
            }
        }
        let path = request_line.split_whitespace().nth(1).unwrap_or("/");
        let _ = hits.send(path.to_string());
        let (status, content_type, extra, body) = match path {
            "/hang" => {
                thread::sleep(Duration::from_secs(600));
                return;
            }
            "/cookies" => (
                "200 OK",
                "text/plain",
                "Set-Cookie: server=2; Path=/\r\n",
                cookies,
            ),
            // Redirects to another origin (another port), which the proxy must
            // refuse. The address check is off in this test, so only the origin
            // check can refuse it. The per-hop address check has no test of its
            // own yet.
            "/redirect" => (
                "302 Found",
                "text/plain",
                "Location: http://127.0.0.1:1/\r\n",
                String::new(),
            ),
            _ => ("200 OK", "text/html; charset=utf-8", "", page.to_string()),
        };
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra}\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    }

    /// Every proxied request builds its own client, so the TLS settings must be
    /// built once and shared. Building them per request made macOS read the
    /// keychain for each one, and a flood of fetches starved the runtime (#100).
    #[test]
    fn proxy_clients_share_one_tls_config() {
        // pinned_client reads the process-wide config, so set the shared one
        // first, as every test that may run first does.
        assert_eq!(configure(unit_test_config()), Ok(()));
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let url = url::Url::parse("https://example.test/").unwrap();
        for _ in 0..5 {
            pinned_client(&url, &[]).unwrap();
        }
        assert_eq!(TLS_CONFIG_BUILDS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn markdown_fences_preserve_content_and_match_prefix_and_length() {
        let input = "\n> ````lang\n> first  \n> ```\n> \n> last  \n> ````\n\n    ```\n    x  \n    \n    y\n    ```\n";
        assert_eq!(normalize_markdown(input), input.trim_matches('\n'));
    }

    #[test]
    fn markdown_inline_backticks_do_not_open_a_fence() {
        assert_eq!(
            normalize_markdown("```a `` b```  \n\n\n\nnext  \n"),
            "```a `` b```\n\n\nnext"
        );
    }

    // Servo can be started only once per process, so all render scenarios run
    // in one test.
    #[test]
    fn markdown_mode_splices_the_converter_into_one_script() {
        let scripts = snapshot_scripts();
        assert!(
            scripts
                .markdown
                .contains(include_str!("markdown.js").trim()),
            "the Markdown script must carry the converter"
        );
        assert!(
            !scripts.text.contains("var markdown"),
            "text mode must not carry the converter"
        );
        assert!(!scripts.markdown.contains(MARKDOWN_PLACEHOLDER));
        assert!(!scripts.text.contains(MARKDOWN_PLACEHOLDER));
        // Built once: both calls hand back the same allocation.
        assert!(std::ptr::eq(scripts, snapshot_scripts()));
    }

    /// The renderer configuration for this binary's tests. The configuration is
    /// process-wide and fixed by its first use, and a proxied request reads it
    /// too, so every test that may run first sets this same one.
    fn unit_test_config() -> RendererConfig {
        RendererConfig {
            user_agent: "cherrypi-fetch-test/1.0".into(),
            // The local test servers listen on 127.0.0.1.
            allow_private_networks: true,
            ca_bundle: None,
            allow_http: true,
        }
    }

    /// A large page in Markdown mode must not be reported as stalled. Sampling
    /// runs the cheap text script, and the Markdown conversion runs once at the
    /// end, so a slow conversion never leaves a sample unanswered.
    #[tokio::test(flavor = "multi_thread")]
    async fn large_markdown_page_is_not_reported_as_stalled() {
        assert_eq!(configure(unit_test_config()), Ok(()));
        let mut html = String::from("<html><head><title>Large page</title></head><body><main>");
        for i in 0..20_000 {
            html.push_str(&format!(
                "<div class='row'><p>item {i} <a href='/x/{i}'>link {i}</a> <em>tag</em></p></div>"
            ));
        }
        html.push_str("<p>end-marker</p></main></body></html>");
        let page = render_page_with_format(
            serve(Box::leak(html.into_boxed_str())),
            Duration::from_secs(60),
            OutputFormat::Markdown,
        )
        .await
        .expect("large markdown render");
        assert!(
            page.text.contains("end-marker"),
            "the page's content is missing: {:?}",
            page.text.chars().take(200).collect::<String>()
        );
        let reason = page.incomplete.unwrap_or_default();
        assert!(
            !reason.contains("stopped responding"),
            "large page reported as stalled: {reason}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn renders_pages() {
        // Environment proxies are ignored (see tests/proxy_env.rs), so the
        // environment does not need changing here.
        let config = unit_test_config();
        assert_eq!(
            configure(RendererConfig {
                user_agent: "bad\nagent".into(),
                allow_private_networks: true,
                ca_bundle: None,
                allow_http: true,
            }),
            Err(RenderError::InvalidUserAgent)
        );
        assert_eq!(configure(config.clone()), Ok(()));
        assert_eq!(configure(config), Ok(()), "same settings again are fine");
        assert_eq!(
            configure(RendererConfig::default()),
            Err(RenderError::AlreadyConfigured)
        );

        let page = render_page(serve(SPA), Duration::from_secs(60))
            .await
            .expect("render should succeed");
        assert_eq!(page.title, "SPA Test");
        assert_eq!(page.incomplete, None);
        assert!(
            page.text.contains("rendered-by-javascript-marker"),
            "text was: {:?}",
            page.text
        );
        assert!(
            page.text.contains("ua:cherrypi-fetch-test/1.0"),
            "configured user agent not used: {:?}",
            page.text
        );
        assert!(
            !page.text.contains("setTimeout"),
            "script source leaked: {:?}",
            page.text
        );
        assert!(
            !page.text.contains("hidden-dropdown-marker"),
            "hidden text leaked: {:?}",
            page.text
        );

        let markdown = render_page_with_format(
            serve("<html><head><base href='https://example.com/base/'></head><body><main><h1>Heading</h1><p>Some <strong>bold</strong> <em>italic</em> <del>gone</del> <code>a`b</code></p><p>one<strong> two </strong>three</p><p>see <a href='../page'> here </a> now</p><p># hash *star* &lt;tag&gt; a_b</p><a href='../page'>link</a><a href='javascript:alert(1)'>unsafe</a><img alt='photo' src='https://user:pass@example.com/a'><ul><li>outer<ul><li>inner</li></ul></li></ul><blockquote>quote</blockquote><table><tr><th>A</th><th>B</th></tr><tr><td>x|y</td><td>z</td></tr></table><pre><code class='language-rust'>  a\n```\n</code></pre><div style='display:none'>secret</div><script>var hiddenScript = 1</script></main></body></html>"),
            Duration::from_secs(60), OutputFormat::Markdown,
        ).await.expect("markdown render");
        for expected in [
            "# Heading",
            "**bold**",
            "*italic*",
            "~~gone~~",
            "one **two** three",
            "see [here](https://example.com/page) now",
            r"\# hash \*star\* \<tag\> a\_b",
            "``a`b``",
            "[link](https://example.com/page)",
            "![photo](https://example.com/a)",
            "- outer",
            "  - inner",
            "> quote",
            "x\\|y",
            "````rust",
            "  a",
        ] {
            assert!(
                markdown.text.contains(expected),
                "missing {expected:?}: {:?}",
                markdown.text
            );
        }
        for unwanted in ["javascript:", "user:pass", "secret", "hiddenScript"] {
            assert!(
                !markdown.text.contains(unwanted),
                "unexpected {unwanted}: {:?}",
                markdown.text
            );
        }

        let edge = render_page_with_format(
            serve(r#"<body><ol start="9"><li><p>first</p><p>continued</p><ul><li>nested<ol><li>deep</li></ol></li></ul></li><li>ten<pre><code>a

b
```
c</code></pre></li></ol><blockquote><pre>q

r
```
s</pre></blockquote><div style="visibility:hidden">hidden<span style="visibility:visible">shown</span></div><pre>one<span style="display:none">secret</span><span hidden>secret</span><span style="visibility:hidden">secret<span style="visibility:visible">visible</span></span>two</pre><pre style="visibility:hidden">secret<span style="visibility:visible">  raw
  space</span></pre><table style="visibility:hidden"><tbody><tr><td><span style="visibility:visible">visible cell</span></td></tr></tbody></table><code>a  b</code><a href="https://user:pass@example.com/a">a [b] \ c</a><img alt="a [b] \ c" src="https://example.com/i"><img alt="bad" src="data:image/png;base64,abc"><table><tbody style="display:none"><tr><td>hiddenrow</td></tr></tbody><tbody><tr><td>shownrow</td></tr></tbody></table><p>hard<br>break</p><ol start="0"><li>zero</li><li>one</li></ol><div id="hostile">bad<span>later-sibling</span></div><script>Object.defineProperty(document.querySelector('#hostile').firstChild, 'nodeValue', {get: function () { throw Error('hostile'); }});</script></body>"#),
            Duration::from_secs(60), OutputFormat::Markdown,
        ).await.expect("edge render");
        for expected in [
            "9. first\n\n\n   continued",
            "   - nested",
            "     1. deep",
            "10. ten",
            "    ````\n    a\n    \n    b\n    ```\n    c\n    ````",
            "> ````\n> q\n> \n> r\n> ```\n> s\n> ````",
            "shown",
            "onevisibletwo",
            "```\n  raw\n  space\n```",
            "| visible cell |\n| --- |",
            "`a  b`",
            r"[a \[b\] \\ c](https://example.com/a)",
            r"![a \[b\] \\ c](https://example.com/i)",
            "shownrow",
            // <br> keeps an explicit hard break: backslash plus newline, so
            // trimming trailing whitespace cannot turn it into a soft wrap.
            "hard\\\nbreak",
            // <ol start="0"> numbers from zero; a missing or bad start is one.
            "0. zero\n1. one",
            "later-sibling",
        ] {
            assert!(
                edge.text.contains(expected),
                "missing {expected:?}: {:?}",
                edge.text
            );
        }
        // The hostile node's `bad` is dropped, so it never runs into the
        // following sibling.
        for unwanted in [
            "hiddenrow",
            "secret",
            "data:image",
            "user:pass",
            "badlater-sibling",
        ] {
            assert!(
                !edge.text.contains(unwanted),
                "unexpected {unwanted:?}: {:?}",
                edge.text
            );
        }
        for body in [
            "<body hidden>secret</body>",
            "<body style='display:none'>secret</body>",
        ] {
            let hidden = render_page_with_format(
                serve(body),
                Duration::from_secs(60),
                OutputFormat::Markdown,
            )
            .await
            .expect("hidden body");
            assert!(hidden.text.is_empty(), "{:?}", hidden.text);
        }
        let fallback = render_page_with_format(
            serve("<body>plain fallback<script>Object.defineProperty(document.body, 'childNodes', {get: function () { throw Error('hostile'); }});</script></body>"),
            Duration::from_secs(60), OutputFormat::Markdown,
        ).await.expect("fallback render");
        assert!(
            fallback.text.contains("plain fallback"),
            "{:?}",
            fallback.text
        );
        let error = render_page_with_format(
            serve("<title>Error loading page</title><p>Could not load the requested page: specific reason</p>"),
            Duration::from_secs(60), OutputFormat::Markdown,
        ).await.expect_err("error page must fail");
        assert!(
            error
                .to_string()
                .contains("Could not load the requested page: specific reason"),
            "{error}"
        );

        let started = Instant::now();
        let page = render_page(serve(SYNC_XHR), Duration::from_secs(60))
            .await
            .expect("render should succeed");
        assert!(
            started.elapsed() < REQUEST_TIMEOUT + Duration::from_secs(15),
            "render took {:?}",
            started.elapsed()
        );
        assert_eq!(page.incomplete, None, "text was: {:?}", page.text);
        assert!(
            page.text.contains("hang-failed"),
            "text was: {:?}",
            page.text
        );
        assert!(
            page.text.contains("server-saw:page=1"),
            "text was: {:?}",
            page.text
        );
        assert!(page.text.contains("server=2"), "text was: {:?}", page.text);

        // Each render starts clean: a site that flags one visit (as bot
        // protection does) must not poison the next.
        let state = serve(STATE);
        for visit in 1..=2 {
            let page = render_page(state.clone(), Duration::from_secs(60))
                .await
                .expect("render should succeed");
            assert!(
                page.text.contains("cookie:[] stored:[null] session:[null]"),
                "visit {visit} saw earlier state: {:?}",
                page.text
            );
        }

        // A page can put terminal escape sequences into its title and text.
        // The library strips the control characters before returning them.
        let page = render_page(serve(ESCAPES), Duration::from_secs(60))
            .await
            .expect("render should succeed");
        let has_control = |s: &str| s.chars().any(|c| c.is_control() && c != '\n' && c != '\t');
        assert!(
            !has_control(&page.title),
            "title kept a control character: {:?}",
            page.title
        );
        assert!(
            !has_control(&page.text),
            "text kept a control character: {:?}",
            page.text
        );
        assert_eq!(page.title, "esc[31mred[0m");
        assert!(
            page.text.contains("a[2Jb]0;titlec31md"),
            "text was: {:?}",
            page.text
        );

        // A page whose text sanitizes to nothing has no text to settle on, so
        // it comes back incomplete instead of as an empty success.
        let page = render_page(serve(ONLY_ESCAPE), Duration::from_secs(3))
            .await
            .expect("render should succeed");
        assert_eq!(page.text, "");
        assert!(
            page.incomplete.is_some(),
            "an ESC-only page should be incomplete: {page:?}"
        );

        // A same-origin script GET that redirects to another origin is refused.
        // This checks the origin rule, not the address rule.
        let page = render_page(serve(REDIRECT), Duration::from_secs(20))
            .await
            .expect("render should succeed");
        assert!(
            page.text.contains("redirect-blocked"),
            "text was: {:?}",
            page.text
        );

        let url = url::Url::parse("http://127.0.0.1:9/").unwrap();
        for bad in [
            Duration::ZERO,
            MAX_TIMEOUT + Duration::from_secs(1),
            Duration::MAX,
        ] {
            assert_eq!(
                render_page(url.clone(), bad).await,
                Err(RenderError::InvalidTimeout)
            );
        }

        // Abandon an active render and one queued behind it. The queued URL
        // must never be requested, and the next job must not wait for 30s.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let queued_url: url::Url = format!("http://{}/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let (slow, mut hits) =
            serve_with_hits("<html><body>waiting<script>fetch('/hang')</script></body></html>");
        let active = tokio::spawn(render_page(slow, Duration::from_secs(30)));
        tokio::time::timeout(Duration::from_secs(15), async {
            while hits.recv().await.as_deref() != Some("/hang") {}
        })
        .await
        .expect("stalled request was not observed");
        let mut queued = Box::pin(render_page(queued_url, Duration::from_secs(30)));
        std::future::poll_fn(|cx| {
            assert!(
                queued.as_mut().poll(cx).is_pending(),
                "queued job completed unexpectedly"
            );
            std::task::Poll::Ready(())
        })
        .await;
        drop(queued);
        active.abort();
        let _ = active.await;
        let next = tokio::time::timeout(
            Duration::from_secs(8),
            render_page(
                serve("<html><body>next</body></html>"),
                Duration::from_secs(5),
            ),
        )
        .await
        .expect("cancelled render blocked the next job")
        .expect("next render failed");
        assert!(next.text.contains("next"));
        assert!(listener.accept().is_err(), "cancelled queued job started");

        // The second render waits longer than its budget and reply slack in
        // the queue, then still gets its own budget after it starts.
        let (slow, mut hits) = serve_with_hits("<html><body><div id='out'>waiting</div><script>setInterval(() => { document.getElementById('out').textContent += 'x'; }, 100)</script></body></html>");
        let first = tokio::spawn(render_page(slow, Duration::from_secs(20)));
        tokio::time::timeout(Duration::from_secs(15), async {
            while hits.recv().await.as_deref() != Some("/") {}
        })
        .await
        .expect("first render request was not observed");
        let (polled, first_poll) = tokio::sync::oneshot::channel::<()>();
        let second = tokio::spawn(async move {
            let mut render = Box::pin(render_page(
                serve("<html><body>second</body></html>"),
                Duration::from_secs(2),
            ));
            std::future::poll_fn(|cx| {
                assert!(render.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            let _ = polled.send(());
            render.await
        });
        first_poll.await.expect("second render was not polled");
        tokio::time::sleep(Duration::from_secs(2) + REPLY_SLACK + Duration::from_secs(1)).await;
        assert!(
            !first.is_finished(),
            "first render left the worker too early"
        );
        assert!(!second.is_finished(), "queued render completed too early");
        assert!(first.await.unwrap().is_ok());
        let second = second
            .await
            .expect("queued render task failed")
            .expect("queued render timed out before starting");
        assert!(second.text.contains("second"));

        // A queued caller is released when shutdown stops the worker.
        let (slow, mut hits) =
            serve_with_hits("<html><body>waiting<script>fetch('/hang')</script></body></html>");
        let active = tokio::spawn(render_page(slow, Duration::from_secs(30)));
        tokio::time::timeout(Duration::from_secs(15), async {
            while hits.recv().await.as_deref() != Some("/hang") {}
        })
        .await
        .expect("stalled request was not observed");
        let mut queued = Box::pin(render_page(
            serve("<html><body>queued</body></html>"),
            Duration::from_secs(30),
        ));
        std::future::poll_fn(|cx| {
            assert!(queued.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let shutdown = tokio::task::spawn_blocking(shutdown_renderer);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !SHUTTING_DOWN.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown did not begin");
        active.abort();
        let _ = active.await;
        let queued_result = tokio::time::timeout(Duration::from_secs(5), queued)
            .await
            .expect("queued caller remained blocked");
        assert!(
            matches!(queued_result, Err(RenderError::Failed(_))),
            "{queued_result:?}"
        );
        shutdown.await.unwrap();
        shutdown_renderer();
        let after = render_page(url, Duration::from_secs(5)).await;
        assert!(
            matches!(&after, Err(RenderError::Failed(e)) if e.contains("shut down")),
            "{after:?}"
        );
    }

    #[test]
    fn proxies_only_same_origin_script_gets() {
        let page = url::Url::parse("https://example.com/page").unwrap();
        let same = url::Url::parse("https://example.com/api").unwrap();
        let other = url::Url::parse("https://other.example/api").unwrap();
        assert!(should_proxy(Destination::None, "GET", &same, Some(&page)));
        assert!(!should_proxy(Destination::None, "POST", &same, Some(&page)));
        assert!(!should_proxy(
            Destination::Script,
            "GET",
            &same,
            Some(&page)
        ));
        assert!(!should_proxy(Destination::None, "GET", &other, Some(&page)));
        assert!(!should_proxy(Destination::None, "GET", &same, None));
    }

    #[test]
    fn strips_hop_by_hop_headers_and_those_the_connection_header_names() {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("close, x-hop-named"));
        for name in [
            "x-hop-named",
            "keep-alive",
            "upgrade",
            "te",
            "trailer",
            "proxy-authenticate",
            "proxy-connection",
            "transfer-encoding",
            "content-length",
        ] {
            headers.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_static("1"),
            );
        }
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain"),
        );
        strip_hop_by_hop(&mut headers);
        let kept: Vec<&str> = headers.keys().map(|name| name.as_str()).collect();
        assert_eq!(kept, ["content-type"]);
    }

    #[test]
    fn recognises_event_stream_requests_only() {
        let mut headers = HeaderMap::new();
        assert!(!is_event_stream(&headers));
        headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
        assert!(!is_event_stream(&headers));
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        assert!(is_event_stream(&headers));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, Text/Event-Stream; q=0.9"),
        );
        assert!(is_event_stream(&headers));
    }

    #[test]
    fn recognises_websocket_handshakes_only() {
        let mut headers = HeaderMap::new();
        assert!(!is_websocket_handshake(&headers));
        headers.insert(UPGRADE, HeaderValue::from_static("h2c"));
        assert!(!is_websocket_handshake(&headers));
        headers.insert(UPGRADE, HeaderValue::from_static("WebSocket"));
        assert!(is_websocket_handshake(&headers));
    }

    #[test]
    fn allows_only_https_and_opaque_schemes_by_default() {
        for url in [
            "https://example.com/",
            "data:text/plain,hi",
            "blob:https://example.com/x",
            "about:blank",
        ] {
            assert!(
                check_scheme(&url::Url::parse(url).unwrap(), false).is_ok(),
                "{url} should be allowed"
            );
        }
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/",
            "ws://example.com/",
        ] {
            assert!(
                check_scheme(&url::Url::parse(url).unwrap(), false).is_err(),
                "{url} should be refused"
            );
        }
    }

    #[test]
    fn refuses_http_unless_it_is_allowed() {
        let url = url::Url::parse("http://example.com/page").unwrap();
        assert_eq!(
            check_scheme(&url, false),
            Err(
                "refusing http://example.com/page: only https is allowed (use --allow-http)"
                    .to_string()
            )
        );
        assert_eq!(check_scheme(&url, true), Ok(()));
        // Opting in to http does not open any other scheme.
        let file = url::Url::parse("file:///etc/passwd").unwrap();
        assert!(check_scheme(&file, true).is_err());
    }

    #[test]
    fn http_is_off_by_default_and_part_of_the_config_identity() {
        assert!(!RendererConfig::default().allow_http);
        let on = RendererConfig {
            allow_http: true,
            ..Default::default()
        };
        assert_ne!(on, RendererConfig::default());
    }

    #[test]
    fn normalizes_text_lines() {
        assert_eq!(normalize_text("  a   b \n\n \t\n c\n"), "a b\nc");
    }

    #[tokio::test]
    async fn blocks_a_host_that_resolves_to_a_private_address() {
        set_test_dns("evil.test", vec![vec!["127.0.0.1".parse().unwrap()]]);
        let url = url::Url::parse("http://evil.test/").unwrap();
        let result = check_destination(&url).await;
        assert!(result.is_err(), "a host on 127.0.0.1 must be refused");
    }

    #[tokio::test]
    async fn blocks_a_host_with_a_public_and_a_private_answer() {
        // One private answer among public ones is enough to refuse the host.
        set_test_dns(
            "mixed-answers.test",
            vec![vec![
                "93.184.216.34".parse().unwrap(),
                "127.0.0.1".parse().unwrap(),
            ]],
        );
        let url = url::Url::parse("http://mixed-answers.test/").unwrap();
        let result = check_destination(&url).await;
        assert!(
            result.is_err(),
            "a host with a loopback answer must be refused: {result:?}"
        );
    }

    #[tokio::test]
    async fn a_bad_port_is_refused_even_with_private_networks_allowed() {
        // `allow_private` skips only the address check; the port check still applies.
        let err = check_host("127.0.0.1", 25, true).await.unwrap_err();
        assert!(err.contains("bad port"), "{err}");
    }

    /// A same-origin script request whose host rebinds between hops. The first
    /// answer is treated as public and served from loopback; it redirects to a
    /// path on the same origin, which passes the origin check, and the host's
    /// second answer is loopback. Only the per-hop address check stands between
    /// that hop and the listener.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_redirect_hop_is_address_checked_again_after_rebinding() {
        const HOST: &str = "rebind-xhr.test";
        // The render thread installs this before any proxied request.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = paths.clone();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut line = String::new();
                let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let reply = if path == "/first" {
                    "HTTP/1.1 302 Found\r\nLocation: /second\r\nContent-Length: 0\r\n\
                     Connection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret"
                };
                seen.lock().unwrap().push(path);
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let loopback: IpAddr = Ipv4Addr::LOCALHOST.into();
        set_test_dns(HOST, vec![vec![loopback]]);
        set_test_dns_public_lookups(HOST, 1);

        // The render loop normally answers the chain's cookie requests.
        let (cookie_tx, cookie_rx) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(request) = cookie_rx.recv() {
                if let CookieRequest::Read { reply, .. } = request {
                    let _ = reply.send(None);
                }
            }
        });
        // The chain reads the user agent, which would otherwise fix the
        // process-wide configuration to the default before `renders_pages`
        // sets its own.
        assert_eq!(configure(unit_test_config()), Ok(()));
        let url = url::Url::parse(&format!("http://{HOST}:{port}/first")).unwrap();
        let chain = Chain {
            headers: HeaderMap::new(),
            cookies: CookieLink(cookie_tx),
            script_origin: url.origin(),
            check_addresses: true,
            allow_http: true,
        };
        let result = fetch_redirect_chain(url, chain).await;

        let err = result.err().expect("the rebound hop must be refused");
        assert!(
            err.contains("non-public address"),
            "the hop was not refused by the address check: {err}"
        );
        assert_eq!(test_lookup_count(HOST), 2, "each hop is checked once");
        assert_eq!(
            *paths.lock().unwrap(),
            vec!["/first".to_string()],
            "the rebound hop reached the listener"
        );
    }

    /// A redirect chain refuses an http hop when http is off, before it connects.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_redirect_chain_refuses_an_http_hop_unless_http_is_allowed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        assert_eq!(configure(unit_test_config()), Ok(()));
        // reqwest needs a process-wide TLS provider, as the render thread installs.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (cookie_tx, cookie_rx) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(request) = cookie_rx.recv() {
                if let CookieRequest::Read { reply, .. } = request {
                    let _ = reply.send(None);
                }
            }
        });
        let chain = |allow_http| {
            let url = url::Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
            let chain = Chain {
                headers: HeaderMap::new(),
                cookies: CookieLink(cookie_tx.clone()),
                script_origin: url.origin(),
                check_addresses: false,
                allow_http,
            };
            (url, chain)
        };
        let (url, refused) = chain(false);
        let err = fetch_redirect_chain(url, refused)
            .await
            .err()
            .expect("an http hop is refused by default");
        assert!(err.contains("only https is allowed"), "{err}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        let (url, allowed) = chain(true);
        let result = fetch_redirect_chain(url, allowed).await;
        assert!(result.is_ok(), "{:?}", result.err());
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn strips_username_password_and_both() {
        for (raw, expected) in [
            (
                "http://user:pass@example.com/a?b#c",
                "http://example.com/a?b#c",
            ),
            ("http://user@example.com/", "http://example.com/"),
            ("http://:pass@example.com/", "http://example.com/"),
            (
                "https://u:p@example.com:8443/x",
                "https://example.com:8443/x",
            ),
            ("http://example.com/plain", "http://example.com/plain"),
        ] {
            let url = url::Url::parse(raw).unwrap();
            assert_eq!(strip_userinfo(url).as_str(), expected, "for {raw}");
        }
    }

    #[test]
    fn bad_ports_are_the_fetch_standards_list() {
        assert!(is_bad_port(25));
        assert!(is_bad_port(6000));
        assert!(is_bad_port(0));
        assert!(!is_bad_port(80));
        assert!(!is_bad_port(443));
        assert!(!is_bad_port(8080));
        assert!(
            BAD_PORTS.windows(2).all(|w| w[0] < w[1]),
            "binary search needs a sorted table"
        );
    }

    #[test]
    fn classifies_public_addresses() {
        for addr in [
            "93.184.216.34",
            "8.8.8.8",
            "172.32.0.1",
            "2606:4700:4700::1111",
            // NAT64 and 6to4 addresses embedding a public IPv4 are public.
            "64:ff9b::8.8.8.8",
            "2002:0808:0808::",
        ] {
            assert!(
                is_public_address(addr.parse().unwrap()),
                "{addr} should be public"
            );
        }
        for addr in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "127.1.2.3",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            // IPv6 transition and other reserved forms.
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::1",
            "2002:c0a8:101::",
            "2001::1",
            "fec0::1",
            "::7f00:1",
            "100::1",
            // SIIT, benchmarking, ORCHID, RFC 9637 documentation and SRv6.
            "::ffff:0:127.0.0.1",
            "::ffff:0:a9fe:a9fe",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "3fff::1",
            "5f00::1",
        ] {
            assert!(
                !is_public_address(addr.parse().unwrap()),
                "{addr} should be blocked"
            );
        }
    }

    #[test]
    fn strips_control_characters_but_keeps_newlines_and_tabs() {
        assert_eq!(
            sanitize_control("a\u{1b}[31mb\u{9b}c\td\ne"),
            "a[31mbc\td\ne"
        );
        // VT, FF and NEL separate words; CR is removed.
        assert_eq!(sanitize_control("a\u{b}b\u{c}c\u{85}d"), "a b c d");
        assert_eq!(sanitize_control("a\rb"), "ab");
        // Bidi overrides and isolates are removed.
        assert_eq!(sanitize_control("a\u{202e}b\u{2066}c"), "abc");
        // Every other C0, DEL and C1 code point is removed.
        for code in (0x00..=0x1f).chain(0x7f..=0x9f) {
            let c = char::from_u32(code).unwrap();
            if c == '\n' || c == '\t' {
                continue;
            }
            let expected = match c {
                '\u{b}' | '\u{c}' | '\u{85}' => "x y",
                _ => "xy",
            };
            assert_eq!(sanitize_control(&format!("x{c}y")), expected, "{code:#x}");
        }
        // Non-ASCII text is untouched.
        assert_eq!(
            sanitize_control("a\u{a0}b\u{e9}c\u{3042}d"),
            "a\u{a0}b\u{e9}c\u{3042}d"
        );
    }
    /// A file in a fresh directory under the system temp dir, removed on drop.
    struct TempFile {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempFile {
        fn new(name: &str, contents: &[u8]) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "cherrypi-ca-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name);
            std::fs::write(&path, contents).unwrap();
            Self { dir, path }
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const TEST_CA_PEM: &str = include_str!("../tests/fixtures/test-ca.pem");

    /// The message of an `InvalidCaBundle` error, or a panic naming `what`.
    fn bundle_error(path: &Path, what: &str) -> String {
        match load_ca_bundle(path) {
            Err(RenderError::InvalidCaBundle(message)) => message,
            other => panic!("{what}: expected InvalidCaBundle, got {other:?}"),
        }
    }

    #[test]
    fn a_ca_bundle_with_certificates_loads() {
        let one = TempFile::new("one.pem", TEST_CA_PEM.as_bytes());
        assert_eq!(load_ca_bundle(&one.path).unwrap().len(), 1);
        let two = TempFile::new(
            "two.pem",
            format!("{TEST_CA_PEM}\n{TEST_CA_PEM}").as_bytes(),
        );
        assert_eq!(load_ca_bundle(&two.path).unwrap().len(), 2);
    }

    #[test]
    fn a_missing_ca_bundle_is_rejected_with_its_path() {
        let missing = std::env::temp_dir().join("cherrypi-no-such-bundle.pem");
        let message = bundle_error(&missing, "missing");
        assert!(message.contains("cherrypi-no-such-bundle.pem"), "{message}");
        // A directory cannot be read as a file either.
        let dir = TempFile::new("x.pem", b"");
        let message = bundle_error(&dir.dir, "directory");
        assert!(message.contains(&*dir.dir.to_string_lossy()), "{message}");
    }

    #[test]
    fn an_empty_ca_bundle_is_rejected() {
        let empty = TempFile::new("empty.pem", b"");
        assert!(bundle_error(&empty.path, "empty").contains("no certificates"));
        // A bundle that holds only other PEM items has no certificates either.
        let key = TempFile::new(
            "key.pem",
            b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        );
        assert!(bundle_error(&key.path, "key only").contains("no certificates"));
    }

    #[test]
    fn a_ca_bundle_that_is_not_pem_is_rejected() {
        let text = TempFile::new("text.pem", b"this is not a certificate\n");
        assert!(bundle_error(&text.path, "text").contains("no certificates"));
        // DER is not PEM.
        let der = TempFile::new(
            "cert.pem",
            include_bytes!("../tests/fixtures/test-server-cert.der"),
        );
        bundle_error(&der.path, "der");
    }

    #[test]
    fn one_bad_certificate_rejects_the_whole_ca_bundle() {
        // Valid PEM framing and base64, but not a certificate.
        let garbage = "-----BEGIN CERTIFICATE-----\nAAAAAAAA\n-----END CERTIFICATE-----\n";
        let only = TempFile::new("bad.pem", garbage.as_bytes());
        bundle_error(&only.path, "bad only");
        // A good certificate beside it does not hide it.
        let mixed = TempFile::new("mixed.pem", format!("{TEST_CA_PEM}{garbage}").as_bytes());
        bundle_error(&mixed.path, "good then bad");
        // Broken base64 inside the framing.
        let base64 = TempFile::new(
            "base64.pem",
            b"-----BEGIN CERTIFICATE-----\n%%%%\n-----END CERTIFICATE-----\n",
        );
        bundle_error(&base64.path, "bad base64");
    }

    #[test]
    fn configure_rejects_an_invalid_ca_bundle_without_fixing_the_settings() {
        let missing = std::env::temp_dir().join("cherrypi-no-such-bundle.pem");
        assert!(matches!(
            configure(RendererConfig {
                ca_bundle: Some(missing),
                ..Default::default()
            }),
            Err(RenderError::InvalidCaBundle(_))
        ));
    }
    /// Check `chain` (end entity first) for `name` at `now` with the verifier
    /// that trusts `bundle` besides the system roots.
    fn verify(
        bundle: &[CertificateDer<'static>],
        chain: &[&[u8]],
        name: &str,
        now: u64,
    ) -> Result<(), String> {
        let (_, verifier) = verifier_with_roots(bundle).unwrap();
        let der = |bytes: &[u8]| CertificateDer::from(bytes.to_vec());
        let end_entity = der(chain[0]);
        let intermediates: Vec<_> = chain[1..].iter().map(|c| der(c)).collect();
        verifier
            .verify_server_cert(
                &end_entity,
                &intermediates,
                &rustls::pki_types::ServerName::try_from(name.to_string()).unwrap(),
                &[],
                rustls::pki_types::UnixTime::since_unix_epoch(Duration::from_secs(now)),
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// 2026-12-20 and 2027-06-01, inside the validity of the fixtures.
    const DEC_2026: u64 = 1_797_724_800;
    const JUN_2027: u64 = 1_811_808_000;

    /// The bundle is added to the system roots: a certificate from a public
    /// root still validates with a bundle set, and one signed by the bundle's
    /// CA validates too. Without the bundle the second is refused, so the
    /// check is not passing for another reason. Needs the system to trust the
    /// SSL.com TLS ECC Root CA 2022, as current operating systems do.
    #[test]
    fn the_ca_bundle_is_added_to_the_system_roots() {
        let bundle = load_ca_bundle(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test-ca.pem"),
        )
        .unwrap();
        let server = include_bytes!("../tests/fixtures/test-server-cert.der");
        let public = [
            &include_bytes!("../tests/fixtures/public-chain/leaf.der")[..],
            include_bytes!("../tests/fixtures/public-chain/intermediate-1.der"),
            include_bytes!("../tests/fixtures/public-chain/intermediate-2.der"),
        ];
        assert_eq!(verify(&bundle, &[server], "127.0.0.1", JUN_2027), Ok(()));
        assert_eq!(verify(&bundle, &public, "example.com", DEC_2026), Ok(()));
        // Control: the bundle CA is the only reason the first one passes.
        assert!(verify(&[], &[server], "127.0.0.1", JUN_2027).is_err());
        assert_eq!(verify(&[], &public, "example.com", DEC_2026), Ok(()));
    }
}
