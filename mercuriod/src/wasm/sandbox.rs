//! What a plugin may reach: nothing on disk, the HTTP hosts and socket
//! addresses its configuration lists, a key-value store, and the log.

use std::{
    collections::BTreeMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
};

use http_body_util::BodyExt;
use wasmtime::{component::ResourceTable, ResourceLimiter, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{sockets::SocketAddrUse, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView};

use super::{
    publish::Publisher,
    runtime::bindings::mercurio::plugin::{
        host,
        types::{Level, Message},
    },
};

/// The data of one plugin copy's store.
pub(crate) struct State {
    wasi: WasiCtx,
    http: WasiHttpCtx,
    hooks: AllowHttp,
    table: ResourceTable,
    pub(crate) limits: Limits,
    kv: Arc<Kv>,
    publisher: Arc<Publisher>,
    /// Epoch ticks left for the running call
    pub(crate) ticks_left: u64,
    name: Arc<str>,
}

/// How many bytes a plugin's key-value store may hold, counting each
/// entry's key, value and [`ENTRY_OVERHEAD`]. The store lives outside the
/// copies' memory, so their memory limit doesn't cover it.
const KV_CAPACITY: usize = 16 << 20;

/// What an entry costs the host beyond its key and value, roughly: the
/// map's node and the two allocations. Without it, millions of empty
/// entries would fit in the quota.
const ENTRY_OVERHEAD: usize = 64;

/// The resources one component may create, beyond its memory size. A Rust
/// plugin for wasm32-wasip2 needs 3 instances, 2 tables, 1 memory and
/// fewer than 128 table elements; components from other toolchains may
/// need more, but not this much.
const INSTANCES: usize = 32;
const TABLES: usize = 32;
const MEMORIES: usize = 8;
const TABLE_ELEMENTS: usize = 100_000;

/// How many host resources, such as sockets, streams and HTTP requests, one
/// copy may hold at once. A copy keeps its resources between calls, so
/// without a limit it could hold sockets until the broker runs out of file
/// descriptors.
const RESOURCES: usize = 4096;

/// A plugin's key-value store, shared by its copies.
pub(crate) struct Kv {
    entries: Mutex<Entries>,
    capacity: usize,
}

#[derive(Default)]
struct Entries {
    map: BTreeMap<String, Vec<u8>>,
    /// Bytes of the entries in `map`, see [`Kv::cost`]
    size: usize,
}

impl Default for Kv {
    fn default() -> Self {
        Kv::with_capacity(KV_CAPACITY)
    }
}

impl Kv {
    fn with_capacity(capacity: usize) -> Kv {
        Kv {
            entries: Mutex::default(),
            capacity,
        }
    }

    fn cost(key: &str, value: &[u8]) -> usize {
        key.len() + value.len() + ENTRY_OVERHEAD
    }

    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.entries.lock().unwrap().map.get(key).cloned()
    }

    fn set(&self, key: String, value: Vec<u8>) -> Result<(), String> {
        let mut entries = self.entries.lock().unwrap();
        let old = entries.map.get(&key).map_or(0, |old| Kv::cost(&key, old));
        let size = entries.size - old + Kv::cost(&key, &value);
        if size > self.capacity {
            return Err("kv store full".into());
        }
        entries.size = size;
        entries.map.insert(key, value);
        Ok(())
    }

    fn delete(&self, key: &str) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(value) = entries.map.remove(key) {
            entries.size -= Kv::cost(key, &value);
        }
    }

    fn list(&self, prefix: &str) -> Vec<String> {
        self.entries
            .lock()
            .unwrap()
            .map
            .range(prefix.to_string()..)
            .map(|(key, _)| key)
            .take_while(|key| key.starts_with(prefix))
            .cloned()
            .collect()
    }
}

/// The network a plugin may reach.
pub(crate) struct Allowed {
    pub(crate) http: Arc<[HttpRule]>,
    pub(crate) sockets: Arc<[SocketAddr]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HttpScheme {
    Http,
    Https,
}

/// One parsed `allow_http` rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpRule {
    /// Required scheme, or `None` when an explicit non-default port was given
    /// without a scheme.
    pub(crate) scheme: Option<HttpScheme>,
    /// Lowercase host (with brackets stripped for IPv6 literals).
    pub(crate) host: String,
    pub(crate) port: u16,
    /// True when the operator named an IP literal or `localhost` directly;
    /// DNS hostnames must resolve only to globally routable addresses.
    pub(crate) allow_non_global: bool,
}

impl HttpRule {
    fn parse(entry: &str) -> anyhow::Result<Self> {
        let (explicit_scheme, rest) = if let Some(rest) = entry.strip_prefix("https://") {
            (Some(HttpScheme::Https), rest)
        } else if let Some(rest) = entry.strip_prefix("http://") {
            (Some(HttpScheme::Http), rest)
        } else if entry.contains("://") {
            anyhow::bail!("`{entry}` in allow_http: only http:// and https:// are supported");
        } else {
            (None, entry)
        };
        if rest.contains(['/', '?', '#', '@']) {
            anyhow::bail!("`{entry}` in allow_http: name only host and optional port");
        }
        let authority: http::uri::Authority = rest
            .parse()
            .map_err(|error| anyhow::anyhow!("`{entry}` in allow_http: {error}"))?;
        let raw_host = authority.host();
        if raw_host.is_empty() {
            anyhow::bail!("`{entry}` in allow_http: missing host");
        }
        let host = raw_host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        let (scheme, port) = match (explicit_scheme, authority.port_u16()) {
            (Some(HttpScheme::Https), port) => (Some(HttpScheme::Https), port.unwrap_or(443)),
            (Some(HttpScheme::Http), port) => (Some(HttpScheme::Http), port.unwrap_or(80)),
            (None, None) => (Some(HttpScheme::Https), 443),
            (None, Some(443)) => (Some(HttpScheme::Https), 443),
            (None, Some(80)) => (Some(HttpScheme::Http), 80),
            (None, Some(port)) => (None, port),
        };
        let allow_non_global = host == "localhost" || host.parse::<IpAddr>().is_ok();
        Ok(HttpRule {
            scheme,
            host,
            port,
            allow_non_global,
        })
    }

    fn matches(&self, scheme: HttpScheme, host: &str, port: u16) -> bool {
        self.port == port
            && self.host == host
            && self.scheme.is_none_or(|required| required == scheme)
    }
}

impl Allowed {
    /// Parses the `allow_http` and `allow_sockets` entries of a plugin's
    /// configuration. An HTTP host without a port means HTTPS, port 443.
    pub(crate) fn parse(http: &[String], sockets: &[String]) -> anyhow::Result<Allowed> {
        // ponytail: exact hosts and addresses only; CIDR ranges wait until
        // someone needs them
        let http = http
            .iter()
            .map(|entry| HttpRule::parse(entry))
            .collect::<anyhow::Result<_>>()?;
        let sockets = sockets
            .iter()
            .map(|entry| {
                let addr: SocketAddr = entry
                    .parse()
                    .map_err(|error| anyhow::anyhow!("`{entry}` in allow_sockets: {error}"))?;
                if addr.ip().is_unspecified() || addr.port() == 0 {
                    anyhow::bail!(
                        "`{entry}` in allow_sockets: name the address and port to connect to"
                    );
                }
                Ok(addr)
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Allowed { http, sockets })
    }
}

impl State {
    pub(crate) fn new(
        name: Arc<str>,
        allowed: &Allowed,
        memory: usize,
        kv: Arc<Kv>,
        publisher: Arc<Publisher>,
    ) -> State {
        let sockets = Arc::clone(&allowed.sockets);
        // Creating a socket opens it before any address is checked, so a
        // plugin with no allowed address may not create one at all
        let networked = !sockets.is_empty();
        // Standard input, output and error stay closed: a plugin logs
        // through the host
        let wasi = WasiCtxBuilder::new()
            .allow_tcp(networked)
            .allow_udp(networked)
            .socket_addr_check(move |addr, use_| {
                Box::pin(std::future::ready(socket_allowed(&sockets, addr, use_)))
            })
            .build();
        let mut table = ResourceTable::new();
        table.set_max_capacity(RESOURCES);
        State {
            wasi,
            http: WasiHttpCtx::new(),
            hooks: AllowHttp {
                hosts: Arc::clone(&allowed.http),
                name: Arc::clone(&name),
            },
            table,
            limits: Limits {
                memory,
                used: 0,
                tables: StoreLimitsBuilder::new()
                    .instances(INSTANCES)
                    .tables(TABLES)
                    .memories(MEMORIES)
                    .table_elements(TABLE_ELEMENTS)
                    .build(),
            },
            kv,
            publisher,
            ticks_left: 0,
            name,
        }
    }
}

/// What one copy may allocate: `memory` bytes across all its linear
/// memories, where wasmtime's `StoreLimits` caps each memory on its own;
/// the counts and table sizes are left to `StoreLimits`.
pub(crate) struct Limits {
    memory: usize,
    /// Bytes granted so far. Memories live as long as the copy's store, so
    /// they only grow; a growth that fails after being granted stays
    /// counted, which errs on the side of less memory
    used: usize,
    tables: StoreLimits,
}

impl ResourceLimiter for Limits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let more = desired.saturating_sub(current);
        let used = self.used.saturating_add(more);
        if used > self.memory || maximum.is_some_and(|max| desired > max) {
            return Ok(false);
        }
        self.used = used;
        Ok(true)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.tables.table_growing(current, desired, maximum)
    }

    fn instances(&self) -> usize {
        self.tables.instances()
    }

    fn tables(&self) -> usize {
        self.tables.tables()
    }

    fn memories(&self) -> usize {
        self.tables.memories()
    }
}

/// Whether a plugin allowed to reach `sockets` may use `addr` as `use_`
/// says: connect to them and exchange datagrams with them, never listen.
fn socket_allowed(sockets: &[SocketAddr], addr: SocketAddr, use_: SocketAddrUse) -> bool {
    match use_ {
        // A connect binds to the wildcard address first, so that bind has
        // to pass for any connect to work
        SocketAddrUse::TcpBind | SocketAddrUse::UdpBind => {
            addr.ip().is_unspecified() && addr.port() == 0
        }
        SocketAddrUse::TcpListen | SocketAddrUse::TcpAccept => false,
        SocketAddrUse::TcpConnect | SocketAddrUse::UdpSend | SocketAddrUse::UdpReceive => {
            sockets.contains(&addr)
        }
    }
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for State {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.hooks,
        }
    }
}

/// Sends a plugin's HTTP requests to the hosts it may reach and refuses
/// the others.
struct AllowHttp {
    hosts: Arc<[HttpRule]>,
    name: Arc<str>,
}

type IoFuture = Box<dyn Future<Output = wasmtime_wasi_http::Result<()>> + Send>;

impl WasiHttpHooks for AllowHttp {
    fn send_request(
        &mut self,
        request: http::Request<wasmtime_wasi_http::WasiBody>,
        options: Option<wasmtime_wasi_http::RequestOptions>,
        _io: IoFuture,
    ) -> Box<
        dyn Future<
                Output = wasmtime_wasi_http::Result<(
                    http::Response<wasmtime_wasi_http::WasiBody>,
                    IoFuture,
                )>,
            > + Send,
    > {
        let parsed = request_target(request.uri());
        let matched = parsed.as_ref().and_then(|(scheme, host, port)| {
            self.hosts
                .iter()
                .find(|rule| rule.matches(*scheme, host, *port))
                .cloned()
        });
        let Some(((scheme, host, port), rule)) = parsed.zip(matched) else {
            let shown = request
                .uri()
                .authority()
                .map(|a| a.as_str())
                .unwrap_or("no host");
            tracing::warn!(
                plugin = %self.name,
                "Refused an HTTP request to {shown}"
            );
            return Box::new(async { Err(wasmtime_wasi_http::Error::HttpRequestDenied) });
        };
        let plugin_name = Arc::clone(&self.name);
        Box::new(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| wasmtime_wasi_http::Error::HttpRequestDenied)?
                .collect();
            if addrs.is_empty() {
                return Err(wasmtime_wasi_http::Error::HttpRequestDenied);
            }
            if !rule.allow_non_global {
                for addr in &addrs {
                    if !is_global_ip(addr.ip()) {
                        tracing::warn!(
                            plugin = %plugin_name,
                            "Refused an HTTP request to {host}:{port} resolving to non-global address {}",
                            addr.ip()
                        );
                        return Err(wasmtime_wasi_http::Error::HttpRequestDenied);
                    }
                }
            }
            let (response, io) =
                send_pinned_request(request, options, scheme, &host, port, &addrs).await?;
            Ok((
                response.map(BodyExt::boxed_unsync),
                Box::new(io) as IoFuture,
            ))
        })
    }
}

/// Scheme, lowercase host (without IPv6 brackets), and port of an outgoing
/// HTTP request; `None` if userinfo is present or the scheme is unsupported.
fn request_target(uri: &http::Uri) -> Option<(HttpScheme, String, u16)> {
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    let scheme = match uri.scheme() {
        Some(s) if *s == http::uri::Scheme::HTTP => HttpScheme::Http,
        Some(s) if *s == http::uri::Scheme::HTTPS => HttpScheme::Https,
        None => HttpScheme::Https,
        Some(_) => return None,
    };
    let port = match authority.port_u16() {
        Some(port) => port,
        None => match scheme {
            HttpScheme::Http => 80,
            HttpScheme::Https => 443,
        },
    };
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some((scheme, host, port))
}

/// Sends an outgoing WASI HTTP request directly to pre-resolved, validated
/// `addrs`, preventing DNS-rebinding TOCTOU while preserving the original
/// `Host` header and TLS SNI (`host`).
async fn send_pinned_request(
    mut req: http::Request<wasmtime_wasi_http::WasiBody>,
    options: Option<wasmtime_wasi_http::RequestOptions>,
    scheme: HttpScheme,
    host: &str,
    port: u16,
    addrs: &[SocketAddr],
) -> wasmtime_wasi_http::Result<(
    http::Response<impl http_body::Body<Data = bytes::Bytes, Error = wasmtime_wasi_http::Error>>,
    impl Future<Output = wasmtime_wasi_http::Result<()>> + Send,
)> {
    use core::future::poll_fn;
    use core::pin::{pin, Pin};
    use core::task::{ready, Context, Poll};
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio::net::TcpStream;
    use wasmtime_wasi_http::Error;

    trait TokioStream: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static {}
    impl<T: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static> TokioStream for T {}

    let use_tls = scheme == HttpScheme::Https;
    let default_port = if use_tls { 443 } else { 80 };
    if !req.headers().contains_key(http::header::HOST) {
        let host_header = if host.contains(':') {
            if port == default_port {
                format!("[{host}]")
            } else {
                format!("[{host}]:{port}")
            }
        } else if port == default_port {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
        if let Ok(value) = http::header::HeaderValue::from_str(&host_header) {
            req.headers_mut().insert(http::header::HOST, value);
        }
    }

    let connect_timeout = options
        .and_then(|r| r.connect_timeout)
        .unwrap_or(Duration::from_secs(600));
    let first_byte_timeout = options
        .and_then(|r| r.first_byte_timeout)
        .unwrap_or(Duration::from_secs(600));
    let between_bytes_timeout = options
        .and_then(|r| r.between_bytes_timeout)
        .unwrap_or(Duration::from_secs(600));

    let connect = async {
        let stream = TcpStream::connect(addrs).await.map_err(Error::Connect)?;
        let stream: Box<dyn TokioStream> = if use_tls {
            let root_cert_store = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.into(),
            };
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|_| Error::HttpRequestDenied)?
                .with_root_certificates(root_cert_store)
                .with_no_client_auth();
            let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
            let domain = match host.parse::<IpAddr>() {
                Ok(ip) => rustls::pki_types::ServerName::from(ip),
                Err(_) => rustls::pki_types::ServerName::try_from(host)
                    .map_err(|_| Error::HttpRequestUriInvalid)?
                    .to_owned(),
            };
            let tls_stream = connector
                .connect(domain, stream)
                .await
                .map_err(Error::Tls)?;
            Box::new(tls_stream)
        } else {
            Box::new(stream)
        };
        hyper::client::conn::http1::Builder::new()
            .handshake(wasmtime_wasi_http::io::TokioIo::new(stream))
            .await
            .map_err(Error::from)
    };
    let (mut sender, conn) = tokio::time::timeout(connect_timeout, connect)
        .await
        .map_err(|_| Error::ConnectionTimeout)??;

    *req.uri_mut() = http::Uri::builder()
        .path_and_query(
            req.uri()
                .path_and_query()
                .map(|p| p.as_str())
                .unwrap_or("/"),
        )
        .build()
        .map_err(|_| Error::HttpRequestUriInvalid)?;

    struct IncomingResponseBody {
        incoming: hyper::body::Incoming,
        timeout: tokio::time::Interval,
    }
    impl http_body::Body for IncomingResponseBody {
        type Data = bytes::Bytes;
        type Error = Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            match Pin::new(&mut self.as_mut().incoming).poll_frame(cx) {
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Ready(Some(Err(err))) => {
                    let err = if err.is_timeout() {
                        Error::HttpResponseTimeout
                    } else {
                        Error::from(err)
                    };
                    Poll::Ready(Some(Err(err)))
                }
                Poll::Ready(Some(Ok(frame))) => {
                    self.timeout.reset();
                    Poll::Ready(Some(Ok(frame)))
                }
                Poll::Pending => {
                    ready!(self.timeout.poll_tick(cx));
                    Poll::Ready(Some(Err(Error::ConnectionReadTimeout)))
                }
            }
        }
        fn is_end_stream(&self) -> bool {
            self.incoming.is_end_stream()
        }
        fn size_hint(&self) -> http_body::SizeHint {
            self.incoming.size_hint()
        }
    }

    let send = async move {
        let res = tokio::time::timeout(first_byte_timeout, sender.send_request(req))
            .await
            .map_err(|_| Error::ConnectionReadTimeout)?
            .map_err(Error::from)?;
        let between_bytes_timeout = if between_bytes_timeout == Duration::ZERO {
            Duration::new(0, 1)
        } else {
            between_bytes_timeout
        };
        let mut timeout = tokio::time::interval(between_bytes_timeout);
        timeout.reset();
        Ok(res.map(|incoming| IncomingResponseBody { incoming, timeout }))
    };
    let mut send = pin!(send);
    let mut conn = Some(conn);
    let res = poll_fn(|cx| match send.as_mut().poll(cx) {
        Poll::Ready(Ok(res)) => Poll::Ready(Ok(res)),
        Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
        Poll::Pending => {
            let Some(fut) = conn.as_mut() else {
                return Poll::Pending;
            };
            let res = ready!(Pin::new(fut).poll(cx));
            conn = None;
            match res {
                Ok(()) => send.as_mut().poll(cx),
                Err(err) => Poll::Ready(Err(Error::from(err))),
            }
        }
    })
    .await?;
    Ok((res, async move {
        let Some(conn) = conn.take() else {
            return Ok(());
        };
        if let Err(err) = conn.await {
            if err.is_timeout() {
                return Err(Error::HttpResponseTimeout);
            }
            return Err(err.into());
        }
        Ok(())
    }))
}

fn is_global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Shared address space / CGNAT (RFC 6598): 100.64.0.0/10
        || (a == 100 && (b & 0b1100_0000) == 64)
        // IETF protocol assignments (RFC 6890): 192.0.0.0/24
        || (a == 192 && b == 0 && c == 0)
        // 6to4 relay anycast (RFC 7526): 192.88.99.0/24
        || (a == 192 && b == 88 && c == 99)
        // Benchmarking (RFC 2544): 198.18.0.0/15
        || (a == 198 && (b == 18 || b == 19))
        // Reserved / future use: 240.0.0.0/4 and 0.0.0.0/8
        || a == 0
        || a >= 240)
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_global_v4(v4);
    }
    let s = ip.segments();
    // IPv4-translated (::ffff:0:0:0/96) and well-known NAT64 (64:ff9b::/96)
    if (s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0xffff && s[5] == 0)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0)
    {
        let v4 = Ipv4Addr::from(((u32::from(s[6])) << 16) | u32::from(s[7]));
        return is_global_v4(v4);
    }
    // 6to4 (2002::/16): embedded IPv4 in segments 1..=2
    if s[0] == 0x2002 {
        let v4 = Ipv4Addr::from(((u32::from(s[1])) << 16) | u32::from(s[2]));
        return is_global_v4(v4);
    }
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Local-use NAT64 (64:ff9b:1::/48, RFC 8215)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 1)
        // Discard-only (100::/64, RFC 6666)
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
        // Documentation (2001:db8::/32, RFC 3849)
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        // Benchmarking (2001:2::/48, RFC 5180)
        || (s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0)
        // ORCHID / ORCHIDv2 (2001:10::/28, 2001:20::/28)
        || (s[0] == 0x2001 && ((s[1] & 0xfff0) == 0x0010 || (s[1] & 0xfff0) == 0x0020))
        // Unique local addresses (fc00::/7)
        || (s[0] & 0xfe00) == 0xfc00
        // Link-local unicast (fe80::/10)
        || (s[0] & 0xffc0) == 0xfe80
        // Deprecated site-local (fec0::/10)
        || (s[0] & 0xffc0) == 0xfec0)
}

fn is_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => is_global_v6(v6),
    }
}

/// The most bytes of one message a plugin logs; the rest is cut.
const LOG_MESSAGE: usize = 4096;

/// `message` cut to [`LOG_MESSAGE`] bytes, with control characters
/// escaped, so a plugin can't flood the log or forge lines in it.
fn loggable(message: String) -> String {
    let mut end = message.len().min(LOG_MESSAGE);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    let mut line = String::with_capacity(end);
    for c in message[..end].chars() {
        match c.is_control() {
            true => line.extend(c.escape_default()),
            false => line.push(c),
        }
    }
    if end < message.len() {
        line.push('…');
    }
    line
}

impl super::runtime::bindings::mercurio::plugin::types::Host for State {}

impl super::runtime::bindings_0_1::mercurio::plugin::types::Host for State {}

/// Interface 0.1's host functions, the same as the current ones.
impl super::runtime::bindings_0_1::mercurio::plugin::host::Host for State {
    async fn log(
        &mut self,
        level: super::runtime::bindings_0_1::mercurio::plugin::types::Level,
        message: String,
    ) {
        use super::runtime::bindings_0_1::mercurio::plugin::types::Level as Old;
        let level = match level {
            Old::Trace => Level::Trace,
            Old::Debug => Level::Debug,
            Old::Info => Level::Info,
            Old::Warn => Level::Warn,
            Old::Error => Level::Error,
        };
        host::Host::log(self, level, message).await;
    }

    async fn kv_get(&mut self, key: String) -> Option<Vec<u8>> {
        self.kv.get(&key)
    }

    async fn kv_set(&mut self, key: String, value: Vec<u8>) -> Result<(), String> {
        self.kv.set(key, value)
    }

    async fn kv_delete(&mut self, key: String) {
        self.kv.delete(&key);
    }

    async fn kv_list(&mut self, prefix: String) -> Vec<String> {
        self.kv.list(&prefix)
    }
}

impl host::Host for State {
    async fn log(&mut self, level: Level, message: String) {
        let name = &self.name;
        let message = loggable(message);
        match level {
            Level::Trace => tracing::trace!(plugin = %name, "{message}"),
            Level::Debug => tracing::debug!(plugin = %name, "{message}"),
            Level::Info => tracing::info!(plugin = %name, "{message}"),
            Level::Warn => tracing::warn!(plugin = %name, "{message}"),
            Level::Error => tracing::error!(plugin = %name, "{message}"),
        }
    }

    async fn kv_get(&mut self, key: String) -> Option<Vec<u8>> {
        self.kv.get(&key)
    }

    async fn kv_set(&mut self, key: String, value: Vec<u8>) -> Result<(), String> {
        self.kv.set(key, value)
    }

    async fn kv_delete(&mut self, key: String) {
        self.kv.delete(&key);
    }

    async fn kv_list(&mut self, prefix: String) -> Vec<String> {
        self.kv.list(&prefix)
    }

    async fn publish(&mut self, message: Message) -> Result<(), String> {
        self.publisher.publish(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn publisher() -> Arc<Publisher> {
        Arc::new(Publisher::new("t", None))
    }

    #[test]
    fn test_allowed_http_hosts_get_a_port() {
        let allowed = Allowed::parse(
            &[
                "Audit.example.com".into(),
                "10.0.0.5:8080".into(),
                "plain.example.com:80".into(),
                "https://secure.example.com:8443".into(),
            ],
            &[],
        )
        .unwrap();
        assert!(allowed.http[0].matches(HttpScheme::Https, "audit.example.com", 443));
        // Bare hostname without port pins HTTPS and refuses plaintext downgrade
        assert!(!allowed.http[0].matches(HttpScheme::Http, "audit.example.com", 443));
        assert!(!allowed.http[0].allow_non_global);

        assert!(allowed.http[1].matches(HttpScheme::Http, "10.0.0.5", 8080));
        assert!(allowed.http[1].matches(HttpScheme::Https, "10.0.0.5", 8080));
        assert!(allowed.http[1].allow_non_global);

        assert!(allowed.http[2].matches(HttpScheme::Http, "plain.example.com", 80));
        assert!(!allowed.http[2].matches(HttpScheme::Https, "plain.example.com", 80));

        assert!(allowed.http[3].matches(HttpScheme::Https, "secure.example.com", 8443));
        assert!(!allowed.http[3].matches(HttpScheme::Http, "secure.example.com", 8443));

        // Userinfo and unsupported schemes are refused
        assert!(Allowed::parse(&["user:pass@example.com".into()], &[]).is_err());
        assert!(Allowed::parse(&["ftp://example.com".into()], &[]).is_err());
    }

    #[test]
    fn test_a_bad_socket_entry_is_named() {
        let error = Allowed::parse(&[], &["localhost".into()]).err().unwrap();
        assert!(error.to_string().contains("`localhost`"), "{error}");
    }

    #[test]
    fn test_sockets_may_connect_out_but_never_listen() {
        let allowed: SocketAddr = "10.0.0.5:6379".parse().unwrap();
        let wildcard: SocketAddr = "0.0.0.0:0".parse().unwrap();
        let check = |addr, use_| socket_allowed(&[allowed], addr, use_);
        assert!(check(wildcard, SocketAddrUse::TcpBind));
        assert!(check(allowed, SocketAddrUse::TcpConnect));
        assert!(check(allowed, SocketAddrUse::UdpSend));
        assert!(check(allowed, SocketAddrUse::UdpReceive));
        assert!(!check(wildcard, SocketAddrUse::UdpReceive));
        assert!(!check(
            "10.0.0.6:6379".parse().unwrap(),
            SocketAddrUse::TcpConnect
        ));
        assert!(!check(
            "0.0.0.0:1883".parse().unwrap(),
            SocketAddrUse::TcpBind
        ));
        for use_ in [SocketAddrUse::TcpListen, SocketAddrUse::TcpAccept] {
            assert!(!check(wildcard, use_));
            assert!(!check(allowed, use_));
            assert!(!socket_allowed(&[wildcard], wildcard, use_));
        }
    }

    #[test]
    fn test_wildcard_socket_entries_are_refused() {
        for entry in ["0.0.0.0:0", "0.0.0.0:6379", "[::]:6379", "10.0.0.5:0"] {
            let error = Allowed::parse(&[], &[entry.into()]).err().unwrap();
            assert!(error.to_string().contains(&format!("`{entry}`")), "{error}");
        }
    }

    #[test]
    fn test_requests_match_with_the_default_port() {
        let uri = |s: &str| s.parse::<http::Uri>().unwrap();
        assert_eq!(
            request_target(&uri("https://Audit.example.com/x")),
            Some((HttpScheme::Https, "audit.example.com".into(), 443))
        );
        assert_eq!(
            request_target(&uri("http://example.com/")),
            Some((HttpScheme::Http, "example.com".into(), 80))
        );
        assert_eq!(
            request_target(&uri("http://example.com:8080/")),
            Some((HttpScheme::Http, "example.com".into(), 8080))
        );
        assert_eq!(request_target(&uri("https://user:pass@example.com/")), None);
        assert!(!is_global_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_global_ip("169.254.169.254".parse().unwrap()));
        assert!(!is_global_ip("10.0.0.1".parse().unwrap()));
        assert!(!is_global_ip("100.64.0.1".parse().unwrap()));
        assert!(!is_global_ip("::1".parse().unwrap()));
        assert!(!is_global_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_global_ip("fe80::1".parse().unwrap()));
        assert!(!is_global_ip("fc00::1".parse().unwrap()));
        assert!(is_global_ip("93.184.216.34".parse().unwrap()));
        assert!(is_global_ip("2606:2800:220:1::".parse().unwrap()));
    }

    #[tokio::test]
    async fn test_kv_list_returns_keys_with_the_prefix_in_order() {
        use host::Host;
        let allowed = Allowed::parse(&[], &[]).unwrap();
        let mut state = State::new("t".into(), &allowed, 1 << 20, Arc::default(), publisher());
        for key in ["b/2", "a", "b/1", "c"] {
            state.kv_set(key.into(), Vec::new()).await.unwrap();
        }
        assert_eq!(state.kv_list("b/".into()).await, ["b/1", "b/2"]);
        assert_eq!(state.kv_list(String::new()).await.len(), 4);
    }

    #[test]
    fn test_the_kv_store_refuses_values_past_its_capacity() {
        let kv = Kv::with_capacity(ENTRY_OVERHEAD + 10);
        kv.set("a".into(), vec![0; 5]).unwrap();
        assert_eq!(kv.set("b".into(), vec![0; 1]), Err("kv store full".into()));
        // Overwriting counts the new value, not both
        kv.set("a".into(), vec![0; 9]).unwrap();
        kv.delete("a");
        kv.set("b".into(), vec![0; 9]).unwrap();
        assert_eq!(kv.get("b").map(|v| v.len()), Some(9));
        assert!(kv.get("a").is_none());
    }

    #[test]
    fn test_logged_messages_stay_on_one_bounded_line() {
        assert_eq!(
            loggable("ok\nINFO forged\r\x1b[31m\tx".into()),
            "ok\\nINFO forged\\r\\u{1b}[31m\\tx"
        );
        let long = loggable("é".repeat(LOG_MESSAGE));
        assert!(long.len() <= LOG_MESSAGE + "…".len(), "{}", long.len());
        assert!(long.ends_with('…'));
        assert_eq!(loggable("plain".into()), "plain");
    }

    #[test]
    fn test_the_memory_limit_covers_all_memories_of_a_copy() {
        use wasmtime::{Engine, Memory, MemoryType, Store};

        const PAGE: usize = 64 << 10;
        let allowed = Allowed::parse(&[], &[]).unwrap();
        let state = State::new(
            "t".into(),
            &allowed,
            100 * PAGE,
            Arc::default(),
            publisher(),
        );
        let mut store = Store::new(&Engine::default(), state);
        store.limiter(|state| &mut state.limits);

        let first = Memory::new(&mut store, MemoryType::new(40, None).unwrap()).unwrap();
        let second = Memory::new(&mut store, MemoryType::new(40, None).unwrap()).unwrap();
        // 80 pages of 100 are taken, whichever memory asks for more
        assert!(Memory::new(&mut store, MemoryType::new(40, None).unwrap()).is_err());
        assert!(second.grow(&mut store, 30).is_err());
        assert!(first.grow(&mut store, 20).is_ok());
        assert!(second.grow(&mut store, 1).is_err());
        assert!(Memory::new(&mut store, MemoryType::new(0, None).unwrap()).is_ok());
    }

    #[test]
    fn test_every_kv_entry_costs_its_overhead() {
        // Empty values still cost their key and the entry
        let kv = Kv::with_capacity(4 * (ENTRY_OVERHEAD + 1));
        for key in ["a", "b", "c", "d"] {
            kv.set(key.into(), Vec::new()).unwrap();
        }
        assert_eq!(kv.set("e".into(), Vec::new()), Err("kv store full".into()));
        kv.delete("a");
        kv.set("e".into(), Vec::new()).unwrap();
    }
}
