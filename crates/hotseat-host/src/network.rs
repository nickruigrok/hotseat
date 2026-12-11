//! Egress, enforced on the host: the policy a Seat's traffic must pass, and
//! the per-Seat proxy that enforces it.
//!
//! A Seat has no network device. Its only way out is an HTTP proxy the host
//! serves on a Unix socket of that Seat's own ([`EgressProxy`]): `CONNECT
//! host:port` tunnels, and plain `GET http://host/path` requests. Before the
//! proxy dials anything, the Seat's [`EgressGuard`] checks the target
//! against the Seat's policy, resolves a name on the host only when the
//! policy could allow it, and checks every address it resolves to against
//! the addresses no Seat ever reaches ([`is_blocked`]): loopback, private,
//! carrier-grade NAT, link-local and cloud metadata ranges, whatever the
//! policy says, [`EgressPolicy::Allow`] included. The proxy then dials the
//! address it checked, never the name again, so DNS can't rebind it in
//! between. A refusal tells the Seat only that its policy blocked it, never
//! what a name resolved to.
//!
//! The policy changes live: new connections follow it at once, and open
//! tunnels it no longer allows are cut.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use hotseat_proto::EgressPolicy;
use http_body_util::{Either, Full};
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::http::uri::{Authority, PathAndQuery, Scheme};
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinHandle;

use crate::{HostError, Result};

/// The most a request's head may take, request line and headers together.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Connections one Seat may have open through its proxy at once.
const MAX_CONNECTIONS: usize = 64;
/// How long a client has to send a request's head.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long resolving a name may take.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long dialing one address may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one dial has before the next address is dialed beside it, as
/// RFC 8305 recommends.
const CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_millis(250);
/// How much each direction of a tunnel reads at once.
const TUNNEL_BUFFER: usize = 64 * 1024;
/// How long to wait before accepting again after accepting failed, as when
/// the host is out of file descriptors.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// The longest host name, without its trailing dot.
const MAX_HOST_LEN: usize = 253;
/// The longest label in a host name.
const MAX_LABEL_LEN: usize = 63;
/// What a Seat hears when its policy blocks a connection; the host logs
/// the details.
const BLOCKED: &str = "blocked by Seat egress policy";
/// The headers that describe one connection, not the request, so the proxy
/// never passes them on (RFC 9110, section 7.6.1), besides any the request's
/// `Connection` header names.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
];

/// IPv4 ranges no Seat reaches, whatever its policy.
const BLOCKED_V4: [(Ipv4Addr, u8); 9] = [
    // "This network", with the unspecified address.
    (Ipv4Addr::UNSPECIFIED, 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    // Carrier-grade NAT.
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    // Link-local, with cloud metadata at 169.254.169.254.
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    // Multicast.
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    // Reserved, with the broadcast address.
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

/// IPv6 ranges no Seat reaches, whatever its policy. Addresses that carry
/// an IPv4 address are checked as that address ([`embedded_v4`]).
const BLOCKED_V6: [(Ipv6Addr, u8); 8] = [
    (Ipv6Addr::UNSPECIFIED, 128),
    (Ipv6Addr::LOCALHOST, 128),
    // Teredo, which tunnels to an IPv4 address the prefix obscures.
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 32),
    // Local-use NAT64, which a site translates to its own IPv4 networks.
    (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
    // Unique local, with cloud metadata at fd00:ec2::254.
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
    // Link-local.
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
    // Site-local, deprecated but still routed by some networks.
    (Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 10),
    // Multicast.
    (Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8),
];

/// Whether `ip` is an address no Seat ever reaches: loopback, unspecified,
/// private, carrier-grade NAT, link-local (cloud metadata included),
/// multicast, broadcast or reserved. An IPv6 address carrying an IPv4 one
/// (`::ffff:169.254.169.254`) is judged as that IPv4 address.
#[must_use]
pub fn is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => match embedded_v4(v6) {
            Some(v4) => blocked_v4(v4),
            None => BLOCKED_V6
                .iter()
                .any(|&(network, prefix)| in_network(v6.into(), network.into(), prefix)),
        },
    }
}

fn blocked_v4(ip: Ipv4Addr) -> bool {
    BLOCKED_V4
        .iter()
        .any(|&(network, prefix)| in_network(ip.into(), network.into(), prefix))
}

/// The IPv4 address an IPv6 address stands for, where the host's network
/// could deliver it to that IPv4 address: IPv4-mapped (`::ffff:a.b.c.d`),
/// IPv4-translated (`::ffff:0:a.b.c.d`), IPv4-compatible (`::a.b.c.d`, but
/// not `::` or `::1`), NAT64 (`64:ff9b::a.b.c.d`) and 6to4
/// (`2002:aabb:ccdd::`).
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return Some(v4);
    }
    let segments = ip.segments();
    let v4 = |high: u16, low: u16| Ipv4Addr::from((u32::from(high) << 16) | u32::from(low));
    match segments {
        [0, 0, 0, 0, 0xffff, 0, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
            Some(v4(high, low))
        }
        [0, 0, 0, 0, 0, 0, high, low] if !ip.is_unspecified() && !ip.is_loopback() => {
            Some(v4(high, low))
        }
        [0x2002, high, low, ..] => Some(v4(high, low)),
        _ => None,
    }
}

/// Whether `ip` is in `network`/`prefix`; never across address families.
fn in_network(ip: IpAddr, network: IpAddr, prefix: u8) -> bool {
    match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(network)) => {
            let mask = u32::MAX
                .checked_shl(32 - u32::from(prefix.min(32)))
                .unwrap_or(0);
            u32::from(ip) & mask == u32::from(network) & mask
        }
        (IpAddr::V6(ip), IpAddr::V6(network)) => {
            let mask = u128::MAX
                .checked_shl(128 - u32::from(prefix.min(128)))
                .unwrap_or(0);
            u128::from(ip) & mask == u128::from(network) & mask
        }
        _ => false,
    }
}

/// `name` as a lowercase host name without its one optional trailing dot,
/// or `None` when it isn't one: labels of letters, digits, `-` and `_`,
/// none starting or ending with `-`, and a last label that doesn't start
/// with a digit: no top-level domain does, and resolvers read `127.1`,
/// `0x7f000001` and `127.0x1` as addresses, not names.
fn host_name(name: &str) -> Option<String> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.is_empty() || name.len() > MAX_HOST_LEN {
        return None;
    }
    let name = name.to_ascii_lowercase();
    let labels_valid = name.split('.').all(|label| {
        (1..=MAX_LABEL_LEN).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    });
    let address_like = name
        .rsplit('.')
        .next()
        .is_some_and(|label| label.starts_with(|char: char| char.is_ascii_digit()));
    (labels_valid && !address_like).then_some(name)
}

/// One allowlist entry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Rule {
    /// `app.example.com`: that host alone.
    Host(String),
    /// `*.example.com`, kept as `.example.com`: every name below it, at any
    /// depth, but not the domain itself.
    Subdomains(String),
    /// `203.0.113.7`: that address, asked for as an address. It never lets
    /// a name through, whatever the name resolves to: otherwise any name
    /// would reach the host's resolver, and a Seat could send data out in
    /// DNS queries.
    Ip(IpAddr),
    /// `198.51.100.0/24`: every address in it, asked for as an address;
    /// never a name, as with [`Rule::Ip`].
    Network {
        /// The range's first address.
        base: IpAddr,
        /// Its prefix length.
        prefix: u8,
    },
}

impl Rule {
    fn parse(entry: &str) -> Result<Self> {
        let invalid =
            |why: &str| HostError::InvalidSpec(format!("egress allowlist entry {entry:?} {why}"));
        if entry.is_empty() {
            return Err(invalid("is empty"));
        }
        if entry
            .chars()
            .any(|char| char.is_whitespace() || char.is_control())
        {
            return Err(invalid("holds whitespace or control characters"));
        }
        if entry == "*" {
            return Err(invalid("would allow every host; list the hosts instead"));
        }
        if let Some((address, prefix)) = entry.split_once('/') {
            return Self::network(address, prefix).map_err(invalid);
        }
        if let Ok(ip) = entry.parse::<IpAddr>() {
            return Ok(Self::Ip(ip.to_canonical()));
        }
        if let Some(domain) = entry.strip_prefix("*.") {
            let domain = host_name(domain).ok_or_else(|| invalid("is not a host name"))?;
            if !domain.contains('.') {
                return Err(invalid(
                    "would allow a whole top-level domain; name a domain in it",
                ));
            }
            return Ok(Self::Subdomains(format!(".{domain}")));
        }
        host_name(entry)
            .map(Self::Host)
            .ok_or_else(|| invalid("is not a host name, IP address or CIDR range"))
    }

    fn network(address: &str, prefix: &str) -> Result<Self, &'static str> {
        let base: IpAddr = address.parse().map_err(|_| "is not a CIDR range")?;
        // `u8::from_str` takes a leading `+`, which no CIDR range has.
        if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("is not a CIDR range");
        }
        let prefix: u8 = prefix.parse().map_err(|_| "is not a CIDR range")?;
        let longest = if base.is_ipv4() { 32 } else { 128 };
        if prefix > longest {
            return Err("has a prefix longer than its address");
        }
        if prefix == 0 {
            return Err("would allow every address; list narrower ranges");
        }
        let first = match base {
            IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from(
                u32::from(v4) & u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0),
            )),
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(
                u128::from(v6) & u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0),
            )),
        };
        if first != base {
            return Err("has address bits set past its prefix");
        }
        Ok(Self::Network { base, prefix })
    }

    /// Whether this entry lets the Seat reach `target` at `ip`, a canonical
    /// address `target` resolved to. Name rules govern names, and address
    /// rules addresses asked for as such.
    fn matches(&self, target: &Target, ip: IpAddr) -> bool {
        match (self, target) {
            (Self::Host(host), Target::Name(name)) => host == name,
            (Self::Subdomains(suffix), Target::Name(name)) => name.ends_with(suffix.as_str()),
            (Self::Ip(allowed), Target::Ip(_)) => *allowed == ip,
            (Self::Network { base, prefix }, Target::Ip(_)) => in_network(ip, *base, *prefix),
            _ => false,
        }
    }

    /// Whether this entry could let the Seat reach the host `name`: only a
    /// rule naming it, so only those names reach the host's resolver.
    fn may_match_name(&self, name: &str) -> bool {
        match self {
            Self::Host(host) => host == name,
            Self::Subdomains(suffix) => name.ends_with(suffix.as_str()),
            Self::Ip(_) | Self::Network { .. } => false,
        }
    }
}

/// What a Seat asked to reach: a host name, normalized, or an address.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Name(String),
    Ip(IpAddr),
}

impl Target {
    /// `host` as a URL or `CONNECT` line has it: a name, an IPv4 address or
    /// a bracketed IPv6 address.
    fn parse(host: &str) -> Option<Self> {
        if let Some(v6) = host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            return v6
                .parse::<Ipv6Addr>()
                .ok()
                .map(|ip| Self::Ip(IpAddr::V6(ip).to_canonical()));
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Some(Self::Ip(ip.to_canonical()));
        }
        host_name(host).map(Self::Name)
    }
}

/// A Seat's egress policy, checked and ready to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressRules {
    allowed: Allowed,
}

/// What [`EgressRules`] lets through, besides the addresses no Seat ever
/// reaches ([`is_blocked`]), which nothing lets through.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Allowed {
    /// Nothing.
    Nothing,
    /// Every public host and address.
    Public,
    /// What these rules match; nothing when there are none.
    Listed(Vec<Rule>),
}

impl EgressRules {
    /// Rules that deny everything.
    #[must_use]
    pub const fn deny() -> Self {
        Self {
            allowed: Allowed::Nothing,
        }
    }

    /// Checks `policy` and readies it.
    ///
    /// # Errors
    ///
    /// [`HostError::InvalidSpec`] for an allowlist entry that is empty,
    /// holds whitespace or control characters, is a bare `*`, a wildcard
    /// over a top-level domain, a CIDR range that is malformed, has bits
    /// past its prefix or covers every address, or is no host name, IP
    /// address or CIDR range at all.
    pub fn compile(policy: &EgressPolicy) -> Result<Self> {
        let allowed = match policy {
            EgressPolicy::Deny => Allowed::Nothing,
            EgressPolicy::Allow => Allowed::Public,
            EgressPolicy::Allowlist { hosts } => Allowed::Listed(
                hosts
                    .iter()
                    .map(|entry| Rule::parse(entry))
                    .collect::<Result<_>>()?,
            ),
        };
        Ok(Self { allowed })
    }

    fn denies_everything(&self) -> bool {
        match &self.allowed {
            Allowed::Nothing => true,
            Allowed::Public => false,
            Allowed::Listed(rules) => rules.is_empty(),
        }
    }

    /// Whether a Seat could reach the host `name` at all, before it is
    /// resolved: only then may the host's resolver hear of it.
    fn may_allow_name(&self, name: &str) -> bool {
        match &self.allowed {
            Allowed::Nothing => false,
            Allowed::Public => true,
            Allowed::Listed(rules) => rules.iter().any(|rule| rule.may_match_name(name)),
        }
    }

    /// Whether a Seat may reach `target` at `ip`, an address `target`
    /// resolved to. A blocked address is refused whatever the policy.
    fn allows(&self, target: &Target, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        if is_blocked(ip) {
            return false;
        }
        match &self.allowed {
            Allowed::Nothing => false,
            Allowed::Public => true,
            Allowed::Listed(rules) => rules.iter().any(|rule| rule.matches(target, ip)),
        }
    }
}

/// A Seat's live egress policy. The proxy reads it for every connection,
/// and [`EgressGuard::set`] changes it at once, for new connections and
/// open ones.
#[derive(Debug)]
pub struct EgressGuard {
    rules: watch::Sender<Arc<EgressRules>>,
}

impl EgressGuard {
    /// A guard applying `rules`.
    #[must_use]
    pub fn new(rules: EgressRules) -> Self {
        Self {
            rules: watch::Sender::new(Arc::new(rules)),
        }
    }

    /// Replaces the policy. Connections from now on follow it, and open
    /// tunnels it no longer allows are cut.
    pub fn set(&self, rules: EgressRules) {
        self.rules.send_replace(Arc::new(rules));
    }

    /// Whether the Seat may reach `host` (a name, or an address as a URL
    /// has it) at `ip`, an address it resolved to.
    #[must_use]
    pub fn allows(&self, host: &str, ip: IpAddr) -> bool {
        Target::parse(host).is_some_and(|target| self.rules.borrow().allows(&target, ip))
    }
}

/// Where the proxy's traffic goes: the host's resolver and network. Tests
/// stand in for the internet here.
#[async_trait]
pub trait Upstream: Send + Sync + fmt::Debug {
    /// The addresses `host` resolves to, with `port`.
    async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>>;

    /// A connection to `address`, which the proxy already checked.
    async fn connect(&self, address: SocketAddr) -> io::Result<TcpStream>;
}

/// The host's own resolver and network.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemUpstream;

#[async_trait]
impl Upstream for SystemUpstream {
    async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(tokio::net::lookup_host((host, port)).await?.collect())
    }

    async fn connect(&self, address: SocketAddr) -> io::Result<TcpStream> {
        let stream = TcpStream::connect(address).await?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }
}

/// A Seat's egress proxy on its Unix socket. Dropping it stops it: it
/// accepts no more connections, closes every open one, and removes its
/// socket.
#[derive(Debug)]
pub struct EgressProxy {
    path: PathBuf,
    accept: JoinHandle<()>,
    /// Dropped with the proxy, which ends every connection.
    _stop: watch::Sender<()>,
}

impl EgressProxy {
    /// Serves the proxy on a new Unix socket at `path`, checking every
    /// connection with `guard` and making it through `upstream`.
    ///
    /// The socket is open to every user who can reach its directory: the
    /// Seat's apps run as an unprivileged user, and the Seat's own
    /// directory is what keeps everyone else out.
    ///
    /// # Errors
    ///
    /// When the socket can't be bound, as when `path` exists.
    pub fn start(
        path: &Path,
        guard: Arc<EgressGuard>,
        upstream: Arc<dyn Upstream>,
    ) -> Result<Self> {
        let listener = UnixListener::bind(path)?;
        if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666)) {
            drop(listener);
            // Already failing; the socket may be gone with its directory.
            let _ = std::fs::remove_file(path);
            return Err(error.into());
        }
        let (stop, stopped) = watch::channel(());
        let proxy = Arc::new(Proxy {
            guard,
            upstream,
            stopped,
        });
        Ok(Self {
            path: path.to_owned(),
            accept: tokio::spawn(accept(listener, proxy)),
            _stop: stop,
        })
    }

    /// Where the proxy listens.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        self.accept.abort();
        // A socket already gone, with its directory, is no error.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// What every connection of one proxy shares.
#[derive(Debug)]
struct Proxy {
    guard: Arc<EgressGuard>,
    upstream: Arc<dyn Upstream>,
    /// Closes when the proxy stops.
    stopped: watch::Receiver<()>,
}

/// Why the proxy didn't open a connection, as its answer says.
#[derive(Debug)]
struct Refusal {
    status: StatusCode,
    message: String,
}

impl Refusal {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn response(self) -> Response<ProxyBody> {
        let mut response = Response::new(Either::Left(Full::new(Bytes::from(format!(
            "{}\n",
            self.message
        )))));
        *response.status_mut() = self.status;
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        response
    }
}

/// The proxy's own answers, or an upstream's passed on.
type ProxyBody = Either<Full<Bytes>, Incoming>;

/// An open, checked connection upstream.
struct Opened {
    stream: TcpStream,
    target: Target,
    ip: IpAddr,
}

impl Proxy {
    /// Checks `host`:`port` against the Seat's policy and connects to it.
    async fn open(&self, host: &str, port: u16) -> Result<Opened, Refusal> {
        let target = Target::parse(host).ok_or_else(|| {
            Refusal::new(
                StatusCode::BAD_REQUEST,
                format!("{host:?} is not a host name or IP address"),
            )
        })?;
        let forbidden = |ip: Option<IpAddr>| {
            if let Some(ip) = ip {
                tracing::info!(host, port, %ip, "egress refused by the Seat's policy");
            } else {
                tracing::info!(host, port, "egress refused by the Seat's policy");
            }
            Refusal::new(StatusCode::FORBIDDEN, BLOCKED)
        };
        let rules = Arc::clone(&self.guard.rules.borrow());
        if rules.denies_everything() {
            return Err(forbidden(None));
        }
        let addresses = match &target {
            Target::Ip(ip) => vec![SocketAddr::new(*ip, port)],
            // A name no rule could allow never reaches the resolver, so a
            // Seat can't send data out, or learn the host's network, in
            // DNS queries.
            Target::Name(name) if !rules.may_allow_name(name) => return Err(forbidden(None)),
            Target::Name(name) => self.resolve(name, port).await?,
        };
        // Every address must pass: a name that also resolves to a blocked
        // address is refused, however the resolver orders them.
        if let Some(address) = addresses
            .iter()
            .find(|address| !rules.allows(&target, address.ip()))
        {
            return Err(forbidden(Some(address.ip())));
        }
        let (stream, address) = self.dial(host, addresses).await.map_err(|failure| {
            Refusal::new(
                StatusCode::BAD_GATEWAY,
                failure.unwrap_or_else(|| format!("{host} resolved to no address")),
            )
        })?;
        Ok(Opened {
            stream,
            target,
            ip: address.ip().to_canonical(),
        })
    }

    /// Dials `addresses`, all checked already, as Happy Eyeballs does
    /// (RFC 8305): IPv6 and IPv4 interleaved, the next one starting when
    /// the last fails or after [`CONNECTION_ATTEMPT_DELAY`], so an address
    /// that never answers doesn't hold the others up. Up to
    /// `MAX_CONCURRENT_ATTEMPTS` run at once so large DNS answers bound FD
    /// use. The first to connect wins and the rest are dropped; otherwise
    /// why the last one failed.
    async fn dial(
        &self,
        host: &str,
        addresses: Vec<SocketAddr>,
    ) -> Result<(TcpStream, SocketAddr), Option<String>> {
        const MAX_CONCURRENT_ATTEMPTS: usize = 8;
        let mut pending = interleave(addresses);
        let mut attempts = FuturesUnordered::new();
        let mut failure = None;
        loop {
            if attempts.len() < MAX_CONCURRENT_ATTEMPTS
                && let Some(address) = pending.pop_front()
            {
                attempts.push(async move {
                    let result =
                        tokio::time::timeout(CONNECT_TIMEOUT, self.upstream.connect(address)).await;
                    (address, result)
                });
            }
            let can_stagger = !pending.is_empty() && attempts.len() < MAX_CONCURRENT_ATTEMPTS;
            tokio::select! {
                Some((address, result)) = attempts.next() => match result {
                    Ok(Ok(stream)) => return Ok((stream, address)),
                    Ok(Err(error)) => failure = Some(format!("connecting to {host} ({address}): {error}")),
                    Err(_) => failure = Some(format!("connecting to {host} ({address}) timed out")),
                },
                () = tokio::time::sleep(CONNECTION_ATTEMPT_DELAY), if can_stagger => {}
                else => return Err(failure),
            }
        }
    }

    async fn resolve(&self, name: &str, port: u16) -> Result<Vec<SocketAddr>, Refusal> {
        match tokio::time::timeout(RESOLVE_TIMEOUT, self.upstream.resolve(name, port)).await {
            Ok(Ok(addresses)) => Ok(addresses),
            Ok(Err(error)) => Err(Refusal::new(
                StatusCode::BAD_GATEWAY,
                format!("resolving {name}: {error}"),
            )),
            Err(_) => Err(Refusal::new(
                StatusCode::GATEWAY_TIMEOUT,
                format!("resolving {name} timed out"),
            )),
        }
    }

    /// Runs `work` until it ends, the proxy stops, or the Seat's policy no
    /// longer lets it reach `target` at `ip`.
    async fn while_allowed(&self, work: impl Future, target: &Target, ip: IpAddr) {
        let mut rules = self.guard.rules.subscribe();
        // Checked once on subscribing too: the policy may have changed
        // since the connection was checked and opened.
        let revoked = async {
            loop {
                let allowed = rules.borrow_and_update().allows(target, ip);
                if !allowed {
                    tracing::info!(%ip, "egress revoked by the Seat's policy; closing");
                    return;
                }
                if rules.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            _ = work => {}
            () = revoked => {}
            () = until_stopped(self.stopped.clone()) => {}
        }
    }
}

/// `addresses` with their families alternating, starting with the first
/// address's, each family in the resolver's order.
fn interleave(addresses: Vec<SocketAddr>) -> VecDeque<SocketAddr> {
    let first_is_v6 = addresses.first().is_some_and(SocketAddr::is_ipv6);
    let (mut first, mut second): (VecDeque<_>, VecDeque<_>) = addresses
        .into_iter()
        .partition(|address| address.is_ipv6() == first_is_v6);
    let mut interleaved = VecDeque::with_capacity(first.len() + second.len());
    while !first.is_empty() || !second.is_empty() {
        interleaved.extend(first.pop_front());
        interleaved.extend(second.pop_front());
    }
    interleaved
}

/// Resolves once the proxy stops.
async fn until_stopped(mut stopped: watch::Receiver<()>) {
    while stopped.changed().await.is_ok() {}
}

/// Takes connections while a slot is free; each holds its slot until it,
/// and any tunnel it opened, closes.
async fn accept(listener: UnixListener, proxy: Arc<Proxy>) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(serve(stream, Arc::clone(&proxy), Arc::new(slot)));
            }
            Err(error) => {
                tracing::warn!(%error, "accepting an egress connection failed");
                tokio::time::sleep(ACCEPT_BACKOFF).await;
            }
        }
    }
}

async fn serve(stream: UnixStream, proxy: Arc<Proxy>, slot: Arc<OwnedSemaphorePermit>) {
    let stopped = proxy.stopped.clone();
    let service = hyper::service::service_fn(move |request| {
        let proxy = Arc::clone(&proxy);
        let slot = Arc::clone(&slot);
        async move { Ok::<_, Infallible>(handle(request, proxy, slot).await) }
    });
    let connection = hyper::server::conn::http1::Builder::new()
        .max_buf_size(MAX_HEADER_BYTES)
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    tokio::select! {
        result = connection => {
            if let Err(error) = result {
                tracing::debug!(%error, "an egress connection failed");
            }
        }
        () = until_stopped(stopped) => {}
    }
}

async fn handle(
    request: Request<Incoming>,
    proxy: Arc<Proxy>,
    slot: Arc<OwnedSemaphorePermit>,
) -> Response<ProxyBody> {
    let answer = if request.method() == Method::CONNECT {
        tunnel(request, proxy, slot).await
    } else {
        forward(request, proxy, slot).await
    };
    answer.unwrap_or_else(Refusal::response)
}

/// The host and port in a request's `authority`, or `default_port` when it
/// names none. An authority with a user, an empty port or port 0 is
/// refused: it names no one place to connect to.
fn host_and_port(authority: &Authority, default_port: Option<u16>) -> Result<(&str, u16), Refusal> {
    let invalid = |why: &str| Refusal::new(StatusCode::BAD_REQUEST, why);
    if authority.as_str().contains('@') {
        return Err(invalid("the proxy takes no user in an address"));
    }
    let host = authority.host();
    let port = if authority.as_str().len() == host.len() {
        default_port.ok_or_else(|| invalid("CONNECT takes host:port"))?
    } else {
        authority
            .port_u16()
            .ok_or_else(|| invalid("the port must be a number"))?
    };
    if port == 0 {
        return Err(invalid("the port must be 1 to 65535"));
    }
    Ok((host, port))
}

/// Removes every hop-by-hop header from `headers`: those
/// [`HOP_BY_HOP`] lists, and those its `Connection` header names, except
/// the ones that frame the request's body.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .filter(|name| *name != header::CONTENT_LENGTH && *name != header::TRANSFER_ENCODING)
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
}

/// `CONNECT host:port`: answers `200` once the target is open, then joins
/// the two.
async fn tunnel(
    request: Request<Incoming>,
    proxy: Arc<Proxy>,
    slot: Arc<OwnedSemaphorePermit>,
) -> Result<Response<ProxyBody>, Refusal> {
    let authority = request
        .uri()
        .authority()
        .cloned()
        .ok_or_else(|| Refusal::new(StatusCode::BAD_REQUEST, "CONNECT takes host:port"))?;
    let (host, port) = host_and_port(&authority, None)?;
    let Opened {
        mut stream,
        target,
        ip,
    } = proxy.open(host, port).await?;
    tokio::spawn(async move {
        let _slot = slot;
        // Waiting for the upgrade counts too: a policy that stops allowing
        // the target meanwhile cuts the tunnel before it opens.
        let join = async move {
            let upgraded = match hyper::upgrade::on(request).await {
                Ok(upgraded) => upgraded,
                Err(error) => {
                    tracing::debug!(%error, "an egress tunnel never opened");
                    return;
                }
            };
            let mut client = TokioIo::new(upgraded);
            let _ = tokio::io::copy_bidirectional_with_sizes(
                &mut client,
                &mut stream,
                TUNNEL_BUFFER,
                TUNNEL_BUFFER,
            )
            .await;
        };
        proxy.while_allowed(join, &target, ip).await;
    });
    Ok(Response::new(Either::Left(Full::new(Bytes::new()))))
}

/// A plain `http://` request: sent on to its host in origin form, with the
/// `Host` that host is, without hop-by-hop headers, its answer passed back.
async fn forward(
    request: Request<Incoming>,
    proxy: Arc<Proxy>,
    slot: Arc<OwnedSemaphorePermit>,
) -> Result<Response<ProxyBody>, Refusal> {
    let uri = request.uri();
    let authority = match (uri.scheme(), uri.authority()) {
        (Some(scheme), Some(authority)) if *scheme == Scheme::HTTP => authority.clone(),
        _ => {
            return Err(Refusal::new(
                StatusCode::BAD_REQUEST,
                "the proxy takes CONNECT host:port, or a request for an http:// address",
            ));
        }
    };
    let (host, port) = host_and_port(&authority, Some(80))?;
    // The host the proxy checked is the host the request names: whatever
    // `Host` the Seat sent, a server behind a shared address sees this.
    let host_header = if port == 80 {
        HeaderValue::from_str(host)
    } else {
        HeaderValue::from_str(&format!("{host}:{port}"))
    }
    .map_err(|_| Refusal::new(StatusCode::BAD_REQUEST, "the host is not a valid header"))?;
    let Opened { stream, target, ip } = proxy.open(host, port).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|error| Refusal::new(StatusCode::BAD_GATEWAY, error.to_string()))?;
    let watcher = Arc::clone(&proxy);
    tokio::spawn(async move {
        let _slot = slot;
        watcher.while_allowed(connection, &target, ip).await;
    });
    let (mut parts, body) = request.into_parts();
    let origin = parts
        .uri
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"));
    parts.uri = Uri::from(origin);
    strip_hop_by_hop(&mut parts.headers);
    parts.headers.insert(header::HOST, host_header);
    // One request per upstream connection, each checked as it opens.
    parts
        .headers
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    let mut response = sender
        .send_request(Request::from_parts(parts, body))
        .await
        .map_err(|error| Refusal::new(StatusCode::BAD_GATEWAY, error.to_string()))?;
    strip_hop_by_hop(response.headers_mut());
    Ok(response.map(Either::Right))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn allowlist(hosts: &[&str]) -> EgressPolicy {
        EgressPolicy::Allowlist {
            hosts: hosts.iter().map(|&host| host.to_owned()).collect(),
        }
    }

    fn guard(hosts: &[&str]) -> EgressGuard {
        EgressGuard::new(EgressRules::compile(&allowlist(hosts)).expect("valid"))
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("an address")
    }

    /// An address on the public internet (TEST-NET-3).
    const PUBLIC: &str = "203.0.113.10";
    /// A public IPv6 address whose packets go nowhere: dialing it never
    /// ends.
    const BLACKHOLED: &str = "2001:db8::10";

    #[test]
    fn deny_blocks_everything() {
        let deny = EgressGuard::new(EgressRules::compile(&EgressPolicy::Deny).expect("valid"));
        for (host, address) in [("example.com", PUBLIC), (PUBLIC, PUBLIC)] {
            assert!(!deny.allows(host, ip(address)), "{host}");
        }
        let empty = guard(&[]);
        assert!(!empty.allows("example.com", ip(PUBLIC)));
    }

    #[test]
    fn allow_lets_any_public_host_or_address_through_but_no_blocked_one() {
        let open = EgressRules::compile(&EgressPolicy::Allow).expect("valid");
        assert!(!open.denies_everything());
        assert!(open.may_allow_name("anything.example"));
        let open = EgressGuard::new(open);
        for (host, address) in [
            ("example.com", PUBLIC),
            (PUBLIC, PUBLIC),
            ("[2606:4700::1111]", "2606:4700::1111"),
        ] {
            assert!(open.allows(host, ip(address)), "{host}");
        }
        for address in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.169.254",
            "::1",
            "fd00:ec2::254",
            "::ffff:127.0.0.1",
        ] {
            assert!(!open.allows("example.com", ip(address)), "{address}");
            let literal = if address.contains(':') {
                format!("[{address}]")
            } else {
                address.to_owned()
            };
            assert!(!open.allows(&literal, ip(address)), "{address}");
        }
    }

    #[test]
    fn hosts_match_exactly_without_case_or_a_trailing_dot() {
        let guard = guard(&["App.Example.com."]);
        for host in ["app.example.com", "APP.example.COM", "app.example.com."] {
            assert!(guard.allows(host, ip(PUBLIC)), "{host}");
        }
        for host in ["example.com", "x.app.example.com", "app.example.co"] {
            assert!(!guard.allows(host, ip(PUBLIC)), "{host}");
        }
    }

    #[test]
    fn wildcards_match_subdomains_only() {
        let guard = guard(&["*.example.com"]);
        for host in ["a.example.com", "a.b.example.com", "A.Example.Com."] {
            assert!(guard.allows(host, ip(PUBLIC)), "{host}");
        }
        for host in ["example.com", "evil-example.com", "example.com.evil.net"] {
            assert!(!guard.allows(host, ip(PUBLIC)), "{host}");
        }
    }

    #[test]
    fn addresses_and_ranges_match_addresses_only() {
        let guard = guard(&["198.51.100.0/24", "2001:db8::/32", "203.0.113.7"]);
        for (host, address) in [
            ("198.51.100.9", "198.51.100.9"),
            ("[2001:db8::1]", "2001:db8::1"),
            ("203.0.113.7", "203.0.113.7"),
            ("[::ffff:203.0.113.7]", "::ffff:203.0.113.7"),
        ] {
            assert!(guard.allows(host, ip(address)), "{host}");
        }
        for (host, address) in [
            ("198.51.101.1", "198.51.101.1"),
            ("api.example.com", "198.51.100.200"),
            ("api.example.com", "203.0.113.7"),
            ("api.example.com", "203.0.113.8"),
            ("[2001:db9::1]", "2001:db9::1"),
        ] {
            assert!(!guard.allows(host, ip(address)), "{host}");
        }
    }

    #[test]
    fn blocked_addresses_stay_blocked_whatever_the_allowlist_says() {
        let blocked = [
            "127.0.0.1",
            "127.1.2.3",
            "::1",
            "0.0.0.0",
            "::",
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "::ffff:127.0.0.1",
            "::ffff:0:127.0.0.1",
            "::127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "fe80::1",
            "2001::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "64:ff9b:1::1",
            "64:ff9b:1::a00:1",
            "fd00:ec2::254",
            "fc00::1",
            "224.0.0.1",
            "255.255.255.255",
            "ff02::1",
        ];
        let entries: Vec<String> = blocked.iter().map(|&address| address.to_owned()).collect();
        let entries: Vec<&str> = entries.iter().map(String::as_str).collect();
        let guard = guard(&[&entries[..], &["*.example.com", "1.0.0.0/8"]].concat());
        for address in blocked {
            assert!(is_blocked(ip(address)), "{address}");
            assert!(!guard.allows(address, ip(address)), "{address}");
            assert!(!guard.allows("a.example.com", ip(address)), "{address}");
        }
        for address in [
            PUBLIC,
            "1.1.1.1",
            "172.32.0.1",
            "2606:4700::1111",
            "2001:db8::1",
            "64:ff9b:2::1",
        ] {
            assert!(!is_blocked(ip(address)), "{address}");
        }
    }

    #[test]
    fn allowlists_stay_explicit() {
        for entry in [
            "",
            "*",
            " example.com",
            "exa mple.com",
            "example.com\n",
            "exa\u{7}mple.com",
            "*.com",
            "*example.com",
            "a.*.example.com",
            "0.0.0.0/0",
            "::/0",
            "198.51.100.1/24",
            "198.51.100.0/33",
            "198.51.100.0/+24",
            "198.51.100.0/",
            "2001:db8::/129",
            "not/a/range",
            "-example.com",
            "example-.com",
            "127.1",
            "1.2.3",
            "0x7f000001",
            "127.0x1",
            "example.0x1",
            "example.1com",
            "bücher.example",
            "a..example.com",
            &"a".repeat(64),
        ] {
            assert!(
                matches!(
                    EgressRules::compile(&allowlist(&[entry])),
                    Err(HostError::InvalidSpec(_))
                ),
                "{entry:?}"
            );
        }
        assert!(
            EgressRules::compile(&allowlist(&[
                "example.com",
                "*.internal.example",
                "203.0.113.7",
                "2001:db8::1",
                "198.51.100.0/24",
                "2001:db8::/32",
                "xn--bcher-kva.example",
                "_dmarc.example.com",
            ]))
            .is_ok()
        );
    }

    #[test]
    fn names_a_resolver_reads_as_addresses_are_no_targets() {
        for host in ["0x7f000001", "127.0x1", "127.1", "1.2.3", "0177.1", "a.0x1"] {
            assert_eq!(Target::parse(host), None, "{host}");
        }
        assert_eq!(
            Target::parse("Example.COM."),
            Some(Target::Name("example.com".to_owned()))
        );
        assert_eq!(
            Target::parse("[::ffff:127.0.0.1]"),
            Some(Target::Ip(ip("127.0.0.1")))
        );
    }

    // ---- The proxy, over its Unix socket ------------------------------------

    /// The internet, as the proxy sees it: a fixed resolver, and every
    /// connection going to one local server.
    #[derive(Debug)]
    struct FakeInternet {
        names: HashMap<&'static str, Vec<IpAddr>>,
        server: SocketAddr,
        resolved: Mutex<Vec<String>>,
        dialed: Mutex<Vec<SocketAddr>>,
    }

    #[async_trait]
    impl Upstream for FakeInternet {
        async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
            self.resolved.lock().expect("lock").push(host.to_owned());
            let ips = self.names.get(host).ok_or(io::ErrorKind::NotFound)?;
            Ok(ips.iter().map(|&ip| SocketAddr::new(ip, port)).collect())
        }

        async fn connect(&self, address: SocketAddr) -> io::Result<TcpStream> {
            self.dialed.lock().expect("lock").push(address);
            if address.ip() == ip(BLACKHOLED) {
                std::future::pending::<()>().await;
            }
            TcpStream::connect(self.server).await
        }
    }

    /// A server that answers a plain HTTP request with the head it arrived
    /// with, and echoes anything else.
    async fn upstream_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buffer = vec![0; 4096];
                    let mut head = Vec::new();
                    loop {
                        let Ok(read) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        let received = &buffer[..read];
                        let reply = if head.is_empty() && !received.starts_with(b"GET ") {
                            received.to_vec()
                        } else {
                            head.extend_from_slice(received);
                            if !head.ends_with(b"\r\n\r\n") {
                                continue;
                            }
                            let mut reply = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n",
                                head.len()
                            )
                            .into_bytes();
                            reply.append(&mut head);
                            reply
                        };
                        if stream.write_all(&reply).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        address
    }

    struct Harness {
        dir: PathBuf,
        guard: Arc<EgressGuard>,
        internet: Arc<FakeInternet>,
        proxy: EgressProxy,
    }

    impl Harness {
        async fn start(hosts: &[&str]) -> Self {
            Self::with_policy(&allowlist(hosts)).await
        }

        async fn with_policy(policy: &EgressPolicy) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hs-egress-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("mkdir");
            let guard = Arc::new(EgressGuard::new(
                EgressRules::compile(policy).expect("valid"),
            ));
            let internet = Arc::new(FakeInternet {
                names: HashMap::from([
                    ("allowed.example", vec![ip(PUBLIC)]),
                    ("other.example", vec![ip("203.0.113.11")]),
                    ("rebind.example", vec![ip(PUBLIC), ip("127.0.0.1")]),
                    ("metadata.example", vec![ip("169.254.169.254")]),
                    ("private.example", vec![ip("10.0.0.5")]),
                    ("lan.example", vec![ip("192.168.1.20")]),
                    ("loopback6.example", vec![ip("::1")]),
                    ("ula.example", vec![ip("fd00::1")]),
                    ("mapped.example", vec![ip("::ffff:127.0.0.1")]),
                    (
                        "dual.example",
                        vec![ip(BLACKHOLED), ip("2001:db8::11"), ip(PUBLIC)],
                    ),
                ]),
                server: upstream_server().await,
                resolved: Mutex::new(Vec::new()),
                dialed: Mutex::new(Vec::new()),
            });
            let upstream: Arc<dyn Upstream> = Arc::clone(&internet) as Arc<dyn Upstream>;
            let proxy = EgressProxy::start(&dir.join("egress.sock"), Arc::clone(&guard), upstream)
                .expect("starts");
            Self {
                dir,
                guard,
                internet,
                proxy,
            }
        }

        async fn client(&self) -> UnixStream {
            UnixStream::connect(self.proxy.path())
                .await
                .expect("connects")
        }

        /// Opens a tunnel to `target`; the answer's head, and the stream.
        async fn connect(&self, target: &str) -> (String, UnixStream) {
            let mut client = self.client().await;
            client
                .write_all(
                    format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes(),
                )
                .await
                .expect("writes");
            (read_head(&mut client).await, client)
        }

        /// Sends `request` on a new connection; the answer's head and body.
        async fn send(&self, request: &str) -> (String, String) {
            let mut client = self.client().await;
            client.write_all(request.as_bytes()).await.expect("writes");
            read_answer(&mut client).await
        }

        fn dialed(&self) -> Vec<SocketAddr> {
            self.internet.dialed.lock().expect("lock").clone()
        }

        fn resolved(&self) -> Vec<String> {
            self.internet.resolved.lock().expect("lock").clone()
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Reads an answer's head, up to the blank line, byte by byte so
    /// nothing after it is taken.
    async fn read_head(stream: &mut UnixStream) -> String {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read_u8().await {
                Ok(byte) => head.push(byte),
                Err(_) => break,
            }
        }
        String::from_utf8(head).expect("utf-8")
    }

    /// Reads an answer: its head, and the body its `content-length` gives.
    async fn read_answer(stream: &mut UnixStream) -> (String, String) {
        let head = read_head(stream).await;
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.expect("reads the body");
        (head, String::from_utf8(body).expect("utf-8"))
    }

    async fn echoes(stream: &mut UnixStream) -> bool {
        if stream.write_all(b"ping").await.is_err() {
            return false;
        }
        let mut reply = [0; 4];
        matches!(
            tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut reply)).await,
            Ok(Ok(_))
        ) && &reply == b"ping"
    }

    #[tokio::test]
    async fn connect_is_refused_unless_allowed() {
        let harness = Harness::start(&[]).await;
        let (head, _) = harness.connect("allowed.example:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        assert_eq!(harness.dialed(), Vec::<SocketAddr>::new());
    }

    #[tokio::test]
    async fn names_no_rule_allows_never_reach_the_resolver() {
        let harness = Harness::start(&["allowed.example", "*.trusted.example"]).await;
        for target in [
            "other.example:443",
            "unknown.example:443",
            "secret-data.attacker.example:443",
            "trusted.example:443",
        ] {
            let (head, _) = harness.connect(target).await;
            assert!(head.starts_with("HTTP/1.1 403"), "{target}: {head}");
        }
        let (head, body) = harness
            .send("GET http://other.example/ HTTP/1.1\r\nHost: other.example\r\n\r\n")
            .await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        assert_eq!(body, "blocked by Seat egress policy\n");
        assert_eq!(harness.resolved(), Vec::<String>::new());
        assert_eq!(harness.dialed(), Vec::<SocketAddr>::new());

        let (head, _) = harness.connect("allowed.example:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(harness.resolved(), ["allowed.example"]);
    }

    #[tokio::test]
    async fn address_rules_never_let_a_name_reach_the_resolver() {
        for rule in [PUBLIC, "203.0.113.0/24"] {
            let harness = Harness::start(&[rule]).await;
            for target in ["secret-data.attacker.example:443", "allowed.example:443"] {
                let (head, _) = harness.connect(target).await;
                assert!(head.starts_with("HTTP/1.1 403"), "{rule} {target}: {head}");
            }
            let (head, _) = harness
                .send(
                    "GET http://secret-data.attacker.example/ HTTP/1.1\r\n\
                     Host: secret-data.attacker.example\r\n\r\n",
                )
                .await;
            assert!(head.starts_with("HTTP/1.1 403"), "{rule}: {head}");
            assert_eq!(harness.resolved(), Vec::<String>::new(), "{rule}");
            assert_eq!(harness.dialed(), Vec::<SocketAddr>::new(), "{rule}");
        }
    }

    #[tokio::test]
    async fn address_rules_allow_addresses_asked_for_as_such() {
        for rule in [PUBLIC, "203.0.113.0/24"] {
            let harness = Harness::start(&[rule]).await;
            let (head, mut tunnel) = harness.connect(&format!("{PUBLIC}:443")).await;
            assert!(head.starts_with("HTTP/1.1 200"), "{rule}: {head}");
            assert!(echoes(&mut tunnel).await);
            let (head, _) = harness
                .send(&format!(
                    "GET http://{PUBLIC}/a HTTP/1.1\r\nHost: {PUBLIC}\r\n\r\n"
                ))
                .await;
            assert!(head.starts_with("HTTP/1.1 200"), "{rule}: {head}");

            let (head, _) = harness.connect("198.51.100.1:443").await;
            assert!(head.starts_with("HTTP/1.1 403"), "{rule}: {head}");
            let (head, _) = harness
                .send("GET http://198.51.100.1/ HTTP/1.1\r\nHost: 198.51.100.1\r\n\r\n")
                .await;
            assert!(head.starts_with("HTTP/1.1 403"), "{rule}: {head}");
            assert_eq!(harness.resolved(), Vec::<String>::new(), "{rule}");
            assert_eq!(
                harness.dialed(),
                vec![
                    SocketAddr::new(ip(PUBLIC), 443),
                    SocketAddr::new(ip(PUBLIC), 80)
                ],
                "{rule}"
            );
        }
    }

    #[tokio::test]
    async fn name_and_address_rules_each_govern_their_own_targets() {
        let harness = Harness::start(&["allowed.example", "198.51.100.7"]).await;
        let (head, mut tunnel) = harness.connect("allowed.example:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(echoes(&mut tunnel).await);
        let (head, _) = harness.connect("other.example:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        let (head, _) = harness.connect("198.51.100.7:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(harness.resolved(), ["allowed.example"]);
        assert_eq!(
            harness.dialed(),
            vec![
                SocketAddr::new(ip(PUBLIC), 443),
                SocketAddr::new(ip("198.51.100.7"), 443)
            ]
        );
    }

    #[tokio::test]
    async fn a_refusal_never_tells_what_a_name_resolved_to() {
        let harness = Harness::start(&["metadata.example", "rebind.example"]).await;
        for (target, hidden) in [
            ("metadata.example", "169.254.169.254"),
            ("rebind.example", "127.0.0.1"),
        ] {
            let mut client = harness.client().await;
            client
                .write_all(format!("CONNECT {target}:443 HTTP/1.1\r\n\r\n").as_bytes())
                .await
                .expect("writes");
            let (head, body) = read_answer(&mut client).await;
            assert!(head.starts_with("HTTP/1.1 403"), "{target}: {head}");
            assert_eq!(body, "blocked by Seat egress policy\n");
            assert!(!head.contains(hidden), "{head}");

            let (head, body) = harness
                .send(&format!("GET http://{target}/ HTTP/1.1\r\n\r\n"))
                .await;
            assert!(head.starts_with("HTTP/1.1 403"), "{target}: {head}");
            assert!(!body.contains(hidden), "{body}");
            assert!(!head.contains(hidden), "{head}");
        }
        assert_eq!(harness.dialed(), Vec::<SocketAddr>::new());
    }

    #[tokio::test]
    async fn addresses_with_a_user_or_no_port_are_refused() {
        let harness = Harness::start(&["allowed.example"]).await;
        for target in [
            "user@allowed.example:443",
            "user:pass@allowed.example:443",
            "allowed.example:0",
            "allowed.example:",
            "allowed.example",
        ] {
            let (head, _) = harness.connect(target).await;
            assert!(head.starts_with("HTTP/1.1 400"), "{target}: {head}");
        }
        for url in [
            "http://user@allowed.example/",
            "http://user:pass@allowed.example/",
            "http://allowed.example:0/",
            "http://allowed.example:/",
        ] {
            let (head, _) = harness
                .send(&format!(
                    "GET {url} HTTP/1.1\r\nHost: allowed.example\r\n\r\n"
                ))
                .await;
            assert!(head.starts_with("HTTP/1.1 400"), "{url}: {head}");
        }
        assert_eq!(harness.resolved(), Vec::<String>::new());
        assert_eq!(harness.dialed(), Vec::<SocketAddr>::new());
    }

    #[tokio::test]
    async fn plain_http_names_the_checked_host_and_drops_hop_by_hop_headers() {
        let harness = Harness::start(&["allowed.example"]).await;
        let (head, sent) = harness
            .send(
                "GET http://allowed.example/a HTTP/1.1\r\nHost: metadata.internal\r\n\
                 Host: second.internal\r\nConnection: X-Secret, keep-alive, Content-Length\r\n\
                 X-Secret: s\r\nKeep-Alive: timeout=5\r\nTE: trailers\r\nTrailer: X-T\r\n\
                 Proxy-Connection: keep-alive\r\nProxy-Authorization: secret\r\n\
                 X-Kept: yes\r\n\r\n",
            )
            .await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let sent = sent.to_ascii_lowercase();
        let headers: Vec<&str> = sent.split("\r\n").skip(1).collect();
        assert!(headers.contains(&"host: allowed.example"), "{sent}");
        assert!(headers.contains(&"connection: close"), "{sent}");
        assert!(headers.contains(&"x-kept: yes"), "{sent}");
        for gone in [
            "internal",
            "x-secret",
            "keep-alive",
            "te:",
            "trailer",
            "proxy-",
        ] {
            assert!(!sent.contains(gone), "{gone}: {sent}");
        }
        assert_eq!(
            headers
                .iter()
                .filter(|line| line.starts_with("host:"))
                .count(),
            1,
            "{sent}"
        );

        let (head, sent) = harness
            .send(
                "GET http://allowed.example:8080/ HTTP/1.1\r\nHost: allowed.example\r\n\
                 Upgrade: h2c\r\nConnection: Upgrade\r\n\r\n",
            )
            .await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let sent = sent.to_ascii_lowercase();
        assert!(
            sent.contains("\r\nhost: allowed.example:8080\r\n"),
            "{sent}"
        );
        assert!(!sent.contains("upgrade"), "{sent}");
        assert_eq!(
            harness.dialed(),
            vec![
                SocketAddr::new(ip(PUBLIC), 80),
                SocketAddr::new(ip(PUBLIC), 8080)
            ]
        );
    }

    #[tokio::test]
    async fn an_allowed_tunnel_reaches_the_checked_address() {
        let harness = Harness::start(&["allowed.example"]).await;
        let (head, mut tunnel) = harness.connect("allowed.example:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(echoes(&mut tunnel).await);
        assert_eq!(harness.dialed(), vec![SocketAddr::new(ip(PUBLIC), 443)]);

        let (head, _) = harness.connect("other.example:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    }

    #[tokio::test]
    async fn an_address_that_never_answers_doesnt_hold_up_the_next() {
        let harness = Harness::start(&["dual.example"]).await;
        // Well inside the dial's own timeout: the IPv4 address starts after
        // the first attempt's short head start, not after it times out.
        let (head, mut tunnel) =
            tokio::time::timeout(CONNECT_TIMEOUT / 2, harness.connect("dual.example:443"))
                .await
                .expect("opens before the blackholed dial times out");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(echoes(&mut tunnel).await);
        // Families alternate: the IPv4 address goes second, ahead of the
        // other IPv6 one.
        assert_eq!(
            harness.dialed(),
            vec![
                SocketAddr::new(ip(BLACKHOLED), 443),
                SocketAddr::new(ip(PUBLIC), 443)
            ]
        );
    }

    #[test]
    fn interleave_alternates_families_from_the_first() {
        let addresses = ["2001:db8::1", "2001:db8::2", "2001:db8::3", "203.0.113.1"]
            .map(|text| SocketAddr::new(ip(text), 443));
        assert_eq!(
            Vec::from(interleave(addresses.to_vec())),
            [addresses[0], addresses[3], addresses[1], addresses[2]]
        );
    }

    #[tokio::test]
    async fn names_resolving_to_blocked_addresses_are_refused() {
        let harness = Harness::start(&[
            "rebind.example",
            "metadata.example",
            "169.254.169.254",
            "127.0.0.1",
        ])
        .await;
        for target in [
            "rebind.example:443",
            "metadata.example:80",
            "169.254.169.254:80",
            "127.0.0.1:80",
            "[::ffff:127.0.0.1]:80",
        ] {
            let (head, _) = harness.connect(target).await;
            assert!(head.starts_with("HTTP/1.1 403"), "{target}: {head}");
        }
        assert_eq!(harness.dialed(), Vec::<SocketAddr>::new());
    }

    #[tokio::test]
    async fn a_policy_change_applies_at_once_and_cuts_open_tunnels() {
        let harness = Harness::start(&[]).await;
        let (head, _) = harness.connect("allowed.example:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");

        harness.guard.set(
            EgressRules::compile(&allowlist(&["allowed.example", "other.example"])).expect("valid"),
        );
        let (head, mut kept) = harness.connect("other.example:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let (head, mut cut) = harness.connect("allowed.example:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(echoes(&mut cut).await);

        harness
            .guard
            .set(EgressRules::compile(&allowlist(&["other.example"])).expect("valid"));
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(5), cut.read_to_end(&mut rest)).await;
        assert!(matches!(closed, Ok(Ok(0))), "{closed:?}");
        assert!(echoes(&mut kept).await);
        let (head, _) = harness.connect("allowed.example:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    }

    #[tokio::test]
    async fn allow_reaches_public_names_and_addresses() {
        let harness = Harness::with_policy(&EgressPolicy::Allow).await;
        for target in [
            "allowed.example:443",
            "other.example:443",
            "203.0.113.20:443",
        ] {
            let (head, mut tunnel) = harness.connect(target).await;
            assert!(head.starts_with("HTTP/1.1 200"), "{target}: {head}");
            assert!(echoes(&mut tunnel).await, "{target}");
        }
        let (head, _) = harness
            .send("GET http://other.example/a HTTP/1.1\r\nHost: other.example\r\n\r\n")
            .await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(
            harness.resolved(),
            ["allowed.example", "other.example", "other.example"]
        );
        assert_eq!(
            harness.dialed(),
            vec![
                SocketAddr::new(ip(PUBLIC), 443),
                SocketAddr::new(ip("203.0.113.11"), 443),
                SocketAddr::new(ip("203.0.113.20"), 443),
                SocketAddr::new(ip("203.0.113.11"), 80),
            ]
        );
    }

    #[tokio::test]
    async fn allow_still_refuses_blocked_addresses_asked_for_or_resolved() {
        let harness = Harness::with_policy(&EgressPolicy::Allow).await;
        for target in [
            "127.0.0.1:80",
            "10.0.0.5:443",
            "172.16.0.1:443",
            "192.168.1.20:443",
            "100.64.0.1:443",
            "169.254.169.254:80",
            "[::1]:80",
            "[fd00::1]:443",
            "[fd00:ec2::254]:80",
            "[::ffff:169.254.169.254]:80",
            "rebind.example:443",
            "metadata.example:80",
            "private.example:443",
            "lan.example:443",
            "loopback6.example:443",
            "ula.example:443",
            "mapped.example:443",
        ] {
            let (head, _) = harness.connect(target).await;
            assert!(head.starts_with("HTTP/1.1 403"), "{target}: {head}");
        }
        for url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.example/",
        ] {
            let (head, body) = harness
                .send(&format!("GET {url} HTTP/1.1\r\nHost: x\r\n\r\n"))
                .await;
            assert!(head.starts_with("HTTP/1.1 403"), "{url}: {head}");
            assert_eq!(body, "blocked by Seat egress policy\n");
        }
        assert_eq!(harness.dialed(), Vec::<SocketAddr>::new());
    }

    #[tokio::test]
    async fn switching_to_and_from_allow_applies_at_once_and_cuts_open_tunnels() {
        let harness = Harness::with_policy(&EgressPolicy::Deny).await;
        let (head, _) = harness.connect("other.example:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");

        // Deny -> Allow.
        harness
            .guard
            .set(EgressRules::compile(&EgressPolicy::Allow).expect("valid"));
        let (head, mut cut_by_deny) = harness.connect("other.example:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(echoes(&mut cut_by_deny).await);

        // Allow -> Deny.
        harness.guard.set(EgressRules::deny());
        let mut rest = Vec::new();
        let closed =
            tokio::time::timeout(Duration::from_secs(5), cut_by_deny.read_to_end(&mut rest)).await;
        assert!(matches!(closed, Ok(Ok(0))), "{closed:?}");
        let (head, _) = harness.connect("other.example:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");

        // Allow -> Allowlist: what the list names stays open, the rest is cut.
        harness
            .guard
            .set(EgressRules::compile(&EgressPolicy::Allow).expect("valid"));
        let (head, mut kept) = harness.connect("allowed.example:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let (head, mut cut) = harness.connect("other.example:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        harness
            .guard
            .set(EgressRules::compile(&allowlist(&["allowed.example"])).expect("valid"));
        let closed = tokio::time::timeout(Duration::from_secs(5), cut.read_to_end(&mut rest)).await;
        assert!(matches!(closed, Ok(Ok(0))), "{closed:?}");
        assert!(echoes(&mut kept).await);
        let (head, _) = harness.connect("other.example:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    }

    #[tokio::test]
    async fn plain_http_is_sent_on_in_origin_form() {
        let harness = Harness::start(&["allowed.example"]).await;
        let mut client = harness.client().await;
        client
            .write_all(
                b"GET http://allowed.example/hello?x=1 HTTP/1.1\r\nHost: allowed.example\r\n\
                  Proxy-Authorization: secret\r\n\r\n",
            )
            .await
            .expect("writes");
        let head = read_head(&mut client).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let mut line = vec![0; "GET /hello?x=1 HTTP/1.1".len()];
        client.read_exact(&mut line).await.expect("reads");
        assert_eq!(line, b"GET /hello?x=1 HTTP/1.1");
        assert_eq!(harness.dialed(), vec![SocketAddr::new(ip(PUBLIC), 80)]);

        let mut refused = harness.client().await;
        refused
            .write_all(b"GET http://other.example/ HTTP/1.1\r\nHost: other.example\r\n\r\n")
            .await
            .expect("writes");
        let head = read_head(&mut refused).await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    }

    #[tokio::test]
    async fn oversized_heads_are_refused() {
        let harness = Harness::start(&["allowed.example"]).await;
        let mut client = harness.client().await;
        let request = format!(
            "CONNECT allowed.example:443 HTTP/1.1\r\nX-Padding: {}\r\n\r\n",
            "a".repeat(MAX_HEADER_BYTES * 2)
        );
        // The proxy may hang up before it has read all of it.
        let _ = client.write_all(request.as_bytes()).await;
        let head = read_head(&mut client).await;
        assert!(!head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(harness.dialed(), Vec::<SocketAddr>::new());
    }

    #[tokio::test]
    async fn a_stopped_proxy_closes_its_tunnels_and_socket() {
        let harness = Harness::start(&["allowed.example"]).await;
        let (head, mut tunnel) = harness.connect("allowed.example:443").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let Harness { dir, proxy, .. } = &harness;
        let path = proxy.path().to_owned();
        let dir = dir.clone();
        drop(harness);
        let mut rest = Vec::new();
        let closed =
            tokio::time::timeout(Duration::from_secs(5), tunnel.read_to_end(&mut rest)).await;
        assert!(matches!(closed, Ok(Ok(0))), "{closed:?}");
        assert!(!path.exists());
        assert!(!dir.exists());
    }
}
