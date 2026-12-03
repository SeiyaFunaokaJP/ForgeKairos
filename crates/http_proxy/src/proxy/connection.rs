//! Per-connection logic: parse the first request, decide allowed/denied,
//! either pump bytes through to the upstream or close (with an explanatory
//! 511 for policy denials).
//!
//! Both CONNECT and HTTP forward go through here. After the policy decision,
//! the TCP connection is pinned to the approved destination — directly, or
//! via a CONNECT tunnel through the upstream proxy — and everything becomes
//! opaque byte pumping. We don't parse anything else (chunked encoding,
//! keep-alive HTTP requests after the first, etc.); because the whole
//! connection can only reach the one approved host, later requests the
//! client sends on it cannot escape the policy decision. Per-TCP-connection
//! event granularity, by design.

use crate::pinned_host::{PinnedHost, PinnedHostError};
use crate::proxy::{
    DenyReason, PolicyDecision, ProxyEvent, RequestMethod, RequestOutcome, RuntimeState,
    UpstreamProxy,
};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use std::io::{Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs as _};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

/// Buffer size for each direction of bidir copy. 64 KiB is the sweet spot
/// for most networks — large enough to keep the pipe full, small enough
/// not to balloon memory under many concurrent connections.
const PUMP_BUFFER_SIZE: usize = 64 * 1024;

/// Cap on request/response header bytes. The proxy runs inside the editor
/// process and its sole client is model-driven code — exactly the party the
/// sandbox distrusts — so an unbounded header read would let a malicious
/// command balloon the editor's memory. 64 KiB is far beyond what real HTTP
/// clients send.
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// How long to wait for the client's request headers. Pooled connections
/// that never send a request get closed; well-behaved clients retry on a
/// fresh connection. Cleared before the pump phase so long-lived idle
/// tunnels (long polls, slow downloads) are unaffected.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Timeout for outbound TCP connects (direct or to the upstream proxy),
/// so a black-holed destination doesn't pin a connection thread for the
/// OS default (~75s or more).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait for the upstream proxy's CONNECT response.
const UPSTREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Top-level entry from the listener thread. Owns the client connection
/// and the runtime state; emits events; never returns errors that escape
/// the connection (those are logged at the listener level).
pub(crate) enum ClientStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl ClientStream {
    fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            Self::Tcp(stream) => stream.try_clone().map(Self::Tcp),
            #[cfg(unix)]
            Self::Unix(stream) => stream.try_clone().map(Self::Unix),
        }
    }

    fn set_read_timeout(&self, duration: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.set_read_timeout(duration),
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_read_timeout(duration),
        }
    }
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(buf),
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buf),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(buf),
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.flush(),
            #[cfg(unix)]
            Self::Unix(stream) => stream.flush(),
        }
    }
}

trait StreamIo: Read + Write + Send + 'static {
    fn shutdown(&self, how: Shutdown) -> std::io::Result<()>;
}

impl StreamIo for ClientStream {
    fn shutdown(&self, how: Shutdown) -> std::io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.shutdown(how),
            #[cfg(unix)]
            Self::Unix(stream) => stream.shutdown(how),
        }
    }
}

impl StreamIo for TcpStream {
    fn shutdown(&self, how: Shutdown) -> std::io::Result<()> {
        TcpStream::shutdown(self, how)
    }
}

pub(crate) fn handle(client: ClientStream, state: Arc<RuntimeState>) -> Result<()> {
    if let ClientStream::Tcp(stream) = &client
        && let Err(error) = stream.set_nodelay(true)
    {
        log::debug!("[http_proxy] failed to set TCP_NODELAY on client socket: {error}");
    }

    let mut client = client;
    if let Err(error) = client.set_read_timeout(Some(HEADER_READ_TIMEOUT)) {
        log::debug!("[http_proxy] failed to set client header read timeout: {error}");
    }

    // Read until end-of-headers (`\r\n\r\n`). The first request determines
    // the destination for this entire TCP connection.
    let (header_buf, header_end) = read_request_headers(&mut client)?;

    // The header timeout must not apply to the pump phase. (Socket options
    // are shared with the `try_clone` handles used by the pump.)
    if let Err(error) = client.set_read_timeout(None) {
        log::debug!("[http_proxy] failed to clear client read timeout: {error}");
    }

    let request = ParsedRequest::parse(&header_buf[..header_end])?;

    // Bytes after the request headers — the start of an HTTP request body
    // for forwarding cases, or (for unusually eager clients) bytes pipelined
    // ahead of the CONNECT response. Replayed to the upstream either way.
    let leftover_body = header_buf[header_end..].to_vec();

    match request {
        ParsedRequest::Connect { host, port } => {
            handle_connect(client, host, port, leftover_body, state)
        }
        ParsedRequest::Http {
            method,
            host,
            port,
            request_bytes,
        } => handle_http_forward(
            client,
            method,
            host,
            port,
            request_bytes,
            leftover_body,
            state,
        ),
    }
}

/// Reads request headers (until `\r\n\r\n`) from the client. Returns the
/// full buffer (which may include some bytes after the headers) and the
/// offset where the headers ended. Capped at [`MAX_HEADER_BYTES`].
fn read_request_headers(client: &mut ClientStream) -> Result<(Vec<u8>, usize)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut searched = 0usize;
    loop {
        let n = client.read(&mut tmp)?;
        if n == 0 {
            bail!("client closed before sending complete request headers");
        }
        buf.extend_from_slice(&tmp[..n]);
        // Only scan the new bytes (plus 3 bytes of overlap for a delimiter
        // straddling the read boundary), keeping the search linear overall.
        let scan_start = searched.saturating_sub(3);
        if let Some(end) = find_double_crlf(&buf[scan_start..]) {
            return Ok((buf, scan_start + end));
        }
        searched = buf.len();
        if buf.len() > MAX_HEADER_BYTES {
            bail!("request headers exceed {MAX_HEADER_BYTES} bytes");
        }
    }
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Parsed first request from the client.
enum ParsedRequest {
    Connect {
        host: String,
        port: u16,
    },
    Http {
        method: String,
        host: String,
        port: u16,
        /// Request bytes (line + headers) to forward to the origin.
        /// Absolute-form requests are rewritten to origin-form (see
        /// [`build_origin_form_request`]); origin-form requests pass
        /// through verbatim.
        request_bytes: Vec<u8>,
    },
}

impl ParsedRequest {
    fn parse(headers: &[u8]) -> Result<Self> {
        let mut header_storage = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut header_storage);
        let status = req.parse(headers).context("malformed HTTP request")?;
        if !status.is_complete() {
            bail!("incomplete HTTP request after \\r\\n\\r\\n boundary");
        }

        let method = req
            .method
            .ok_or_else(|| anyhow!("missing HTTP method"))?
            .to_string();
        let target = req.path.ok_or_else(|| anyhow!("missing request target"))?;

        if method.eq_ignore_ascii_case("CONNECT") {
            let (host, port) = parse_authority_form(target)?;
            Ok(ParsedRequest::Connect { host, port })
        } else if target.starts_with("http://") || target.starts_with("https://") {
            let (host, port, url) = parse_absolute_form_target(target)?;
            let request_bytes = build_origin_form_request(&method, &url, req.version, req.headers);
            Ok(ParsedRequest::Http {
                method,
                host,
                port,
                request_bytes,
            })
        } else {
            // Origin-form request: destination comes from the Host: header,
            // and the bytes are already in the form an origin server expects,
            // so forward them verbatim.
            let host_hdr = req
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("host"))
                .ok_or_else(|| anyhow!("origin-form request missing Host: header"))?;
            let value =
                std::str::from_utf8(host_hdr.value).context("Host: header is not valid UTF-8")?;
            let (host, port) = parse_host_header(value)?;
            Ok(ParsedRequest::Http {
                method,
                host,
                port,
                request_bytes: headers.to_vec(),
            })
        }
    }
}

/// Parse `host:port` (CONNECT authority-form). Port is required, per RFC 9112
/// §3.2.3.
///
/// The port is split off manually rather than via `Url::parse`, because `Url`
/// elides scheme-default ports — `host:80` parsed with an `http://` prefix
/// becomes indistinguishable from a missing port, and `CONNECT host:80` is
/// legitimate (e.g. `ws://` through a proxy). `Url` still canonicalizes the
/// host part (bracketed IPv6, IDN-to-punycode, lowercasing).
fn parse_authority_form(input: &str) -> Result<(String, u16)> {
    let (host_part, port_part) = input
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("CONNECT target '{input}' must include a port"))?;
    let port: u16 = port_part
        .parse()
        .with_context(|| format!("CONNECT target '{input}' has an invalid port"))?;
    let parsed = Url::parse(&format!("http://{host_part}"))
        .with_context(|| format!("parsing CONNECT target '{input}'"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("CONNECT target '{input}' has no host"))?
        .to_string();
    Ok((host, port))
}

/// Parse an absolute-form HTTP request target like `http://foo.com/path`.
/// Returns the parsed URL too, for the origin-form rewrite.
fn parse_absolute_form_target(target: &str) -> Result<(String, u16, Url)> {
    let parsed =
        Url::parse(target).with_context(|| format!("parsing absolute-form target '{target}'"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("absolute-form target '{target}' has no host"))?
        .to_string();
    // `port_or_known_default` covers `http://foo.com` (→ 80) without forcing
    // the agent to spell it.
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| anyhow!("absolute-form target '{target}' has no port"))?;
    Ok((host, port, parsed))
}

/// Rewrite an absolute-form proxy request into origin-form for the origin
/// server.
///
/// RFC 9112 §3.2.2 requires origin servers to accept absolute-form, but many
/// real servers and frameworks don't handle it; every production proxy
/// rewrites, and so do we. The `Host` header is regenerated from the URL
/// (per the same section, a proxy must use the URI host and ignore a
/// mismatched `Host`), and `Proxy-*` headers — which are addressed to us and
/// may carry credentials (`Proxy-Authorization`) — are stripped rather than
/// leaked to the origin.
fn build_origin_form_request(
    method: &str,
    url: &Url,
    version: Option<u8>,
    headers: &[httparse::Header],
) -> Vec<u8> {
    let mut target = url.path().to_string();
    if let Some(query) = url.query() {
        target.push('?');
        target.push_str(query);
    }
    // `host_str` keeps brackets on IPv6 literals, which is what the Host
    // header wants. `url.port()` is None for scheme-default ports, matching
    // the convention of omitting them.
    let host_value = match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        // Unreachable in practice: callers parsed the host already.
        (None, _) => String::new(),
    };
    let minor_version = version.unwrap_or(1);

    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(format!("{method} {target} HTTP/1.{minor_version}\r\n").as_bytes());
    out.extend_from_slice(format!("Host: {host_value}\r\n").as_bytes());
    for header in headers {
        let name = header.name;
        if name.eq_ignore_ascii_case("host")
            || name
                .get(.."proxy-".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("proxy-"))
        {
            continue;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(header.value);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// Parse a `Host:` header value into `(host, port)`. Default port is 80
/// since this is only called for HTTP forward, never CONNECT.
fn parse_host_header(value: &str) -> Result<(String, u16)> {
    let value = value.trim();
    if value.is_empty() {
        bail!("empty Host header");
    }
    let parsed = Url::parse(&format!("http://{value}"))
        .with_context(|| format!("parsing Host header '{value}'"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("Host header '{value}' has no host"))?
        .to_string();
    let port = parsed.port().unwrap_or(80);
    Ok((host, port))
}

/// Normalize a hostname for allowlist matching. Strips brackets from IPv6
/// literals and a single trailing dot. Lowercasing happens inside the
/// allowlist matcher.
fn normalize_host(host: &str) -> String {
    let stripped = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    stripped.trim_end_matches('.').to_string()
}

/// Whether a hostname is an IP literal, per our policy.
fn is_ip_literal(host: &str) -> bool {
    let stripped = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    stripped.parse::<IpAddr>().is_ok()
}

/// An approved destination, carrying whether it may resolve into loopback /
/// private / link-local space. Produced once per connection so the policy is
/// consulted exactly once, then handed to [`plan_route`].
#[derive(Debug)]
struct DestinationGrant {
    permit_local_addresses: bool,
}

/// The policy check shared by CONNECT and HTTP forward.
///
/// Two decisions, ANDed: the base one (below), then
/// [`crate::ProxyConfig::outer_policy`] if the caller supplied one. The base
/// decision is evaluated first so that its denial reason — which tells the
/// client how to get *that* policy widened — is the one the client sees when
/// both would refuse.
///
/// The waiver of the DNS-rebinding filter is ANDed too: it survives only if
/// both decisions grant it, so nesting can never reopen loopback / private
/// space that either policy on its own would have closed.
fn evaluate_destination(
    host: &str,
    port: u16,
    state: &RuntimeState,
) -> Result<DestinationGrant, DenyReason> {
    let grant = evaluate_base_destination(host, port, state)?;
    let Some(outer_policy) = &state.outer_policy else {
        return Ok(grant);
    };
    match outer_policy.evaluate(host, port) {
        PolicyDecision::Allow {
            permit_local_addresses,
        } => Ok(DestinationGrant {
            permit_local_addresses: grant.permit_local_addresses && permit_local_addresses,
        }),
        PolicyDecision::Deny(reason) => Err(reason),
    }
}

/// The inner decision: a caller-supplied [`crate::DestinationPolicy`] replaces
/// it whole. Otherwise IP-literal targets and hosts outside the allowlist are
/// denied, both checks being skipped when the allowlist allows any host — that
/// grant means unrestricted egress, including IP literals (matching the
/// pre-allowlist `allow_network` behavior).
fn evaluate_base_destination(
    host: &str,
    port: u16,
    state: &RuntimeState,
) -> Result<DestinationGrant, DenyReason> {
    if let Some(policy) = &state.policy {
        return match policy.evaluate(host, port) {
            PolicyDecision::Allow {
                permit_local_addresses,
            } => Ok(DestinationGrant {
                permit_local_addresses,
            }),
            PolicyDecision::Deny(reason) => Err(reason),
        };
    }
    if state.allowlist.allows_any() {
        return Ok(DestinationGrant {
            permit_local_addresses: true,
        });
    }
    if is_ip_literal(host) {
        return Err(DenyReason::IpLiteralRejected {
            target: format!("{host}:{port}"),
        });
    }
    if !state.allowlist.allows(host) {
        return Err(DenyReason::HostNotInAllowlist {
            host: host.to_string(),
        });
    }
    Ok(DestinationGrant {
        permit_local_addresses: false,
    })
}

/// How an approved request will reach its destination.
enum Route {
    /// Connect directly to one of the addresses pinned when the host was
    /// resolved and vetted.
    Direct(PinnedHost),
    /// Tunnel through the upstream proxy with a CONNECT handshake.
    ViaUpstream(UpstreamProxy),
}

enum RouteFailure {
    /// Policy denial — respond with 511.
    Denied(DenyReason),
    /// Network-level failure — close silently, per "no proxy here".
    Error(anyhow::Error),
}

/// Decide how to reach `host:port`, resolving and vetting addresses for
/// direct connections.
///
/// Resolution happens here, in the unsandboxed editor process, so this is
/// also where we keep allowlisted hostnames from smuggling the sandboxed
/// command onto the local machine or local network: a hostname whose DNS
/// points into loopback / private / link-local space (DNS rebinding) is
/// denied, and the connection later uses the vetted addresses rather than
/// re-resolving. The filter is skipped when the grant permits local addresses,
/// which is what "allow any host" and this fork's egress policy both mean.
/// Upstream-proxied destinations aren't resolved locally at all — the upstream
/// does its own resolution inside the user's trusted network. A grant without
/// local addresses is still refused, before that route, what its name alone
/// shows to be local ([`names_a_local_destination`]): the upstream could reach
/// the intranet or this computer.
fn plan_route(
    host: &str,
    port: u16,
    grant: &DestinationGrant,
    state: &RuntimeState,
) -> Result<Route, RouteFailure> {
    if let Some(upstream) = &state.upstream
        && !upstream.bypasses(host, port)
    {
        if !grant.permit_local_addresses && names_a_local_destination(host, state) {
            return Err(RouteFailure::Denied(DenyReason::ResolvedToForbiddenIp {
                host: host.to_string(),
            }));
        }
        return Ok(Route::ViaUpstream(upstream.clone()));
    }

    let resolved = if grant.permit_local_addresses {
        PinnedHost::resolve_allowing_any(host, port)
    } else {
        PinnedHost::resolve(host, port)
    };
    // Each policy also decides about the addresses themselves, on the pinned
    // answer: what one refuses is out of reach however the name resolved, and
    // whether or not the grant waived the rebinding filter.
    let resolved = resolved.and_then(|pinned| {
        pinned.without_addresses(|address| {
            [state.policy.as_ref(), state.outer_policy.as_ref()]
                .into_iter()
                .flatten()
                .any(|policy| policy.forbids_address(address))
        })
    });
    match resolved {
        Ok(pinned) => Ok(Route::Direct(pinned)),
        Err(PinnedHostError::AllAddressesForbidden { host }) => {
            Err(RouteFailure::Denied(DenyReason::ResolvedToForbiddenIp {
                host,
            }))
        }
        Err(error) => Err(RouteFailure::Error(anyhow!(error))),
    }
}

/// Whether `host` names a destination a grant without local addresses must not
/// reach, judged from the name alone because the upstream proxy resolves it:
/// an IP literal the rebinding filter or a policy refuses, `localhost` and the
/// names under it, and a name a policy knows as this computer's. A numeric
/// name that is not a literal in the usual form (`167772160`, `0x0a.1`) is
/// refused too, since a resolver may read it as an address. A name only the
/// upstream can resolve is not caught here.
fn names_a_local_destination(host: &str, state: &RuntimeState) -> bool {
    let policies = || {
        [state.policy.as_ref(), state.outer_policy.as_ref()]
            .into_iter()
            .flatten()
    };
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(address) = unbracketed.parse::<IpAddr>() {
        return crate::pinned_host::is_forbidden_ip(address)
            || policies().any(|policy| policy.forbids_address(address));
    }
    let name = unbracketed.trim_end_matches('.').to_ascii_lowercase();
    let last_label = name.rsplit('.').next().unwrap_or_default();
    let numeric = !last_label.is_empty()
        && (last_label.bytes().all(|byte| byte.is_ascii_digit()) || last_label.starts_with("0x"));
    numeric
        || name == "localhost"
        || name.ends_with(".localhost")
        || policies().any(|policy| policy.forbids_host_name(&name))
}

fn handle_connect(
    mut client: ClientStream,
    host: String,
    port: u16,
    leftover_body: Vec<u8>,
    state: Arc<RuntimeState>,
) -> Result<()> {
    let normalized = normalize_host(&host);

    let grant = match evaluate_destination(&normalized, port, &state) {
        Ok(grant) => grant,
        Err(reason) => {
            return deny_request(
                &mut client,
                &state,
                normalized,
                port,
                RequestMethod::Connect,
                reason,
            );
        }
    };

    let route = match plan_route(&normalized, port, &grant, &state) {
        Ok(route) => route,
        Err(RouteFailure::Denied(reason)) => {
            return deny_request(
                &mut client,
                &state,
                normalized,
                port,
                RequestMethod::Connect,
                reason,
            );
        }
        Err(RouteFailure::Error(error)) => {
            log::debug!("[http_proxy] routing failed for CONNECT {normalized}:{port}: {error:#}");
            // Per "no proxy here" — close abruptly. Client sees a connection drop.
            return Ok(());
        }
    };

    emit(
        &state,
        ProxyEvent::RequestAttempt {
            host: normalized.clone(),
            port,
            method: RequestMethod::Connect,
            outcome: RequestOutcome::Allowed,
        },
    );

    let (mut upstream, upstream_leftover) = match open_route(&route, &normalized, port) {
        Ok(opened) => opened,
        Err(error) => {
            log::debug!(
                "[http_proxy] upstream open failed for CONNECT {normalized}:{port}: {error:#}"
            );
            return Ok(());
        }
    };

    if let Err(error) = upstream.set_nodelay(true) {
        log::debug!("[http_proxy] failed to set TCP_NODELAY on upstream socket: {error}");
    }

    // Tell the client the tunnel is up, then replay anything the upstream
    // sent past its CONNECT response and anything the client pipelined ahead
    // of ours.
    client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
    client.write_all(&upstream_leftover)?;
    upstream.write_all(&leftover_body)?;

    let started = Instant::now();
    let (pumped_to_remote, pumped_from_remote) = pump_bidir(client, upstream);

    emit(
        &state,
        ProxyEvent::RequestCompleted {
            host: normalized,
            port,
            method: RequestMethod::Connect,
            bytes_to_remote: pumped_to_remote + leftover_body.len() as u64,
            bytes_from_remote: pumped_from_remote + upstream_leftover.len() as u64,
            duration_ms: started.elapsed().as_millis() as u64,
        },
    );

    Ok(())
}

fn handle_http_forward(
    mut client: ClientStream,
    method: String,
    host: String,
    port: u16,
    request_bytes: Vec<u8>,
    leftover_body: Vec<u8>,
    state: Arc<RuntimeState>,
) -> Result<()> {
    let normalized = normalize_host(&host);

    let grant = match evaluate_destination(&normalized, port, &state) {
        Ok(grant) => grant,
        Err(reason) => {
            return deny_request(
                &mut client,
                &state,
                normalized,
                port,
                RequestMethod::Http(method),
                reason,
            );
        }
    };

    let route = match plan_route(&normalized, port, &grant, &state) {
        Ok(route) => route,
        Err(RouteFailure::Denied(reason)) => {
            return deny_request(
                &mut client,
                &state,
                normalized,
                port,
                RequestMethod::Http(method),
                reason,
            );
        }
        Err(RouteFailure::Error(error)) => {
            log::debug!("[http_proxy] routing failed for {method} {normalized}:{port}: {error:#}");
            return Ok(());
        }
    };

    emit(
        &state,
        ProxyEvent::RequestAttempt {
            host: normalized.clone(),
            port,
            method: RequestMethod::Http(method.clone()),
            outcome: RequestOutcome::Allowed,
        },
    );

    let (mut upstream, upstream_leftover) = match open_route(&route, &normalized, port) {
        Ok(opened) => opened,
        Err(error) => {
            log::debug!(
                "[http_proxy] upstream open failed for {method} {normalized}:{port}: {error:#}"
            );
            return Ok(());
        }
    };

    if let Err(error) = upstream.set_nodelay(true) {
        log::debug!("[http_proxy] failed to set TCP_NODELAY on upstream socket: {error}");
    }

    client.write_all(&upstream_leftover)?;
    upstream.write_all(&request_bytes)?;
    upstream.write_all(&leftover_body)?;

    let started = Instant::now();
    let (pumped_to_remote, pumped_from_remote) = pump_bidir(client, upstream);
    let to_remote = pumped_to_remote + request_bytes.len() as u64 + leftover_body.len() as u64;

    emit(
        &state,
        ProxyEvent::RequestCompleted {
            host: normalized,
            port,
            method: RequestMethod::Http(method),
            bytes_to_remote: to_remote,
            bytes_from_remote: pumped_from_remote + upstream_leftover.len() as u64,
            duration_ms: started.elapsed().as_millis() as u64,
        },
    );

    Ok(())
}

/// Open the connection that will carry this request's bytes to the origin —
/// a direct TCP connection to a vetted address, or a CONNECT tunnel through
/// the upstream proxy. Returns the stream plus any bytes the upstream sent
/// past its CONNECT response (rare; replayed to the client by the caller).
///
/// HTTP forward also goes through a CONNECT tunnel when chaining: handing
/// the upstream a routable absolute-form byte stream would let later
/// keep-alive requests on this connection name a different (unapproved)
/// host and have the upstream route them there. A tunnel pins the whole
/// connection to the approved `host:port` — and shares the upstream auth
/// handshake with the CONNECT path.
fn open_route(route: &Route, host: &str, port: u16) -> Result<(TcpStream, Vec<u8>)> {
    match route {
        Route::Direct(pinned) => {
            // Connect to the addresses pinned when the host was vetted, never
            // re-resolving `host` here — that re-resolution is exactly the
            // DNS-rebinding window `PinnedHost` exists to close.
            let addrs: Vec<SocketAddr> = pinned.socket_addrs().collect();
            Ok((connect_to_any(&addrs, host, port)?, Vec::new()))
        }
        Route::ViaUpstream(upstream) => connect_via_upstream(host, port, upstream),
    }
}

/// Connect to the first address that accepts, with a per-attempt timeout.
fn connect_to_any(addrs: &[SocketAddr], host: &str, port: u16) -> Result<TcpStream> {
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(addr, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(anyhow!("connect to {host}:{port}: {error}")),
        None => Err(anyhow!("no addresses to connect to for {host}:{port}")),
    }
}

/// Open a TCP connection to the upstream proxy and complete a CONNECT
/// handshake to (host, port). Returns once the upstream has confirmed `200`,
/// along with any bytes it sent past its response headers.
fn connect_via_upstream(
    host: &str,
    port: u16,
    upstream: &UpstreamProxy,
) -> Result<(TcpStream, Vec<u8>)> {
    let addrs: Vec<SocketAddr> = (upstream.host.as_str(), upstream.port)
        .to_socket_addrs()
        .with_context(|| format!("resolving upstream proxy {upstream}"))?
        .collect();
    let mut stream = connect_to_any(&addrs, &upstream.host, upstream.port)
        .with_context(|| format!("connect to upstream proxy {upstream}"))?;

    if let Err(error) = stream.set_read_timeout(Some(UPSTREAM_HANDSHAKE_TIMEOUT)) {
        log::debug!("[http_proxy] failed to set upstream handshake timeout: {error}");
    }

    let auth_header = upstream.auth.as_ref().map(|auth| {
        let creds = format!("{}:{}", auth.user, auth.password);
        format!(
            "Proxy-Authorization: Basic {}\r\n",
            base64::engine::general_purpose::STANDARD.encode(creds.as_bytes())
        )
    });

    let request = format!(
        "CONNECT {host}:{port} HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         {}\
         \r\n",
        auth_header.unwrap_or_default()
    );
    stream.write_all(request.as_bytes())?;

    // Read upstream's response status line + headers (up to \r\n\r\n).
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 512];
    let header_end = loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            bail!("upstream closed before responding to CONNECT");
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(end) = find_double_crlf(&buf) {
            break end;
        }
        if buf.len() > MAX_HEADER_BYTES {
            bail!("upstream CONNECT response headers exceed {MAX_HEADER_BYTES} bytes");
        }
    };

    let mut header_storage = [httparse::EMPTY_HEADER; 16];
    let mut response = httparse::Response::new(&mut header_storage);
    response
        .parse(&buf[..header_end])
        .context("malformed upstream CONNECT response")?;
    let status = response
        .code
        .ok_or_else(|| anyhow!("upstream CONNECT response missing status code"))?;
    if status != 200 {
        let reason = response.reason.unwrap_or("");
        bail!("upstream CONNECT refused: HTTP {status} {reason}");
    }

    if let Err(error) = stream.set_read_timeout(None) {
        log::debug!("[http_proxy] failed to clear upstream handshake timeout: {error}");
    }

    // Bytes past the response headers already belong to the tunnel (an
    // origin could in principle speak first); hand them back for replay.
    Ok((stream, buf[header_end..].to_vec()))
}

/// Send a 511 response with `Via` and `Proxy-Status` headers and an
/// explanatory body. Closes the connection afterwards.
fn deny_request(
    client: &mut ClientStream,
    state: &RuntimeState,
    host: String,
    port: u16,
    method: RequestMethod,
    reason: DenyReason,
) -> Result<()> {
    emit(
        state,
        ProxyEvent::RequestAttempt {
            host,
            port,
            method,
            outcome: RequestOutcome::Denied {
                reason: reason.clone(),
            },
        },
    );

    // A caller-supplied policy is not the sandbox, so naming the sandbox and
    // telling the client to ask for approval "on the next terminal call" would
    // both be wrong. The other reasons keep their original wording.
    let (proxy_token, policy_name, advice) = match &reason {
        DenyReason::NotPermittedByPolicy { .. } => (
            "zed-egress-proxy",
            branding::concat_const!("the ", branding::CURRENT.product_name, " network allowlist"),
            "To proceed, add the host to `allowed_hosts` in network_allowlist.json.",
        ),
        _ => (
            "zed-sandbox-proxy",
            branding::concat_const!(
                "the ",
                branding::CURRENT.product_name,
                " sandbox network policy"
            ),
            "To proceed, ask the user to approve the host on the next terminal call.",
        ),
    };
    let body = format!(
        "Request blocked by {policy_name}.\n\n  \
         Reason: {}\n\n  \
         This is not a network or server failure — it's a policy decision.\n  \
         {advice}\n",
        reason.human_explanation()
    );
    let response = format!(
        "HTTP/1.1 511 Network Authentication Required\r\n\
         Via: 1.1 {proxy_token}\r\n\
         Proxy-Status: {proxy_token}; error={}; details=\"{}\"\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        reason.proxy_status_error(),
        proxy_status_details(&reason),
        body.len(),
    );
    client.write_all(response.as_bytes())?;
    Ok(())
}

fn proxy_status_details(reason: &DenyReason) -> String {
    reason
        .human_explanation()
        .replace(['\r', '\n'], " ")
        .replace('"', "'")
}

fn emit(state: &RuntimeState, event: ProxyEvent) {
    // Unbounded send is sync and never blocks. Only fails if the receiver
    // has been dropped, which we silently ignore — events are diagnostic,
    // not load-bearing.
    let _ = state.events.unbounded_send(event);
}

/// Bidirectional byte pump.
///
/// The client→remote direction runs on a spawned thread; remote→client runs
/// on the current (connection) thread, halving the thread count per
/// connection. Each direction reads from one socket and writes to the other
/// in a tight loop with a fixed-size buffer. When one direction reaches EOF
/// (peer closed write-half), the receiving side shuts down the other side's
/// write-half so the partner eventually sees EOF too. This mirrors what
/// `tokio::io::copy_bidirectional` does, with explicit thread join.
///
/// Returns `(client→remote bytes, remote→client bytes)`. Errors are
/// swallowed — partial transfer is fine, the caller just emits whatever
/// totals we got.
fn pump_bidir(client: ClientStream, upstream: TcpStream) -> (u64, u64) {
    // Two clones per direction so each side owns the half it touches.
    // `try_clone` dups the underlying fd, so reads/writes on the two
    // halves don't contend for the same kernel state.
    let client_read = match client.try_clone() {
        Ok(s) => s,
        Err(e) => {
            log::debug!("[http_proxy] failed to clone client socket for bidir pump: {e}");
            return (0, 0);
        }
    };
    let upstream_read = match upstream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            log::debug!("[http_proxy] failed to clone upstream socket for bidir pump: {e}");
            return (0, 0);
        }
    };
    let client_write = client;
    let upstream_write = upstream;

    let to_remote_handle = match thread::Builder::new()
        .name("http-proxy-pump-out".to_string())
        .stack_size(128 * 1024)
        .spawn(move || copy_one_way(client_read, upstream_write))
    {
        Ok(handle) => handle,
        Err(error) => {
            // Returning drops all stream handles, closing both sockets.
            log::warn!("[http_proxy] failed to spawn pump thread: {error}");
            return (0, 0);
        }
    };
    let from_remote = copy_one_way(upstream_read, client_write);
    let to_remote = to_remote_handle.join().unwrap_or_else(|_| {
        log::warn!("[http_proxy] pump thread panicked");
        0
    });
    (to_remote, from_remote)
}

/// Copy bytes from `from` to `to` until EOF on the read side or write
/// failure. Half-closes `to` for writes when done so the partner sees EOF.
fn copy_one_way(mut from: impl Read, mut to: impl StreamIo) -> u64 {
    let mut total = 0u64;
    let mut buf = vec![0u8; PUMP_BUFFER_SIZE];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
        total += n as u64;
    }
    // Half-close the write side. Mirrors what tokio's copy_bidirectional
    // does on EOF: the partner's read returns EOF eventually, completing
    // the other direction.
    let _ = to.shutdown(Shutdown::Write);
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allowlist::{Allowlist, HostPattern};
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn plan_route_denies_host_resolving_to_loopback() {
        // `localhost` resolves to loopback without real DNS, standing in for
        // any allowlisted hostname whose DNS points at the local machine
        // (DNS rebinding).
        let state = runtime_state(Allowlist::from_patterns([
            HostPattern::parse("github.com").unwrap()
        ]));
        let grant = DestinationGrant {
            permit_local_addresses: false,
        };
        match plan_route("localhost", 80, &grant, &state) {
            Err(RouteFailure::Denied(DenyReason::ResolvedToForbiddenIp { host })) => {
                assert_eq!(host, "localhost");
            }
            Ok(_) => panic!("expected denial, got a route"),
            Err(RouteFailure::Denied(reason)) => panic!("unexpected deny reason: {reason:?}"),
            Err(RouteFailure::Error(error)) => panic!("expected denial, got error: {error}"),
        }
    }

    #[test]
    fn plan_route_allows_loopback_when_allowlist_allows_any() {
        let state = runtime_state(Allowlist::any());
        let grant = evaluate_destination("localhost", 80, &state).expect("allow-any never denies");
        assert!(grant.permit_local_addresses);
        match plan_route("localhost", 80, &grant, &state) {
            Ok(Route::Direct(pinned)) => {
                let addrs: Vec<SocketAddr> = pinned.socket_addrs().collect();
                assert!(!addrs.is_empty());
                assert!(addrs.iter().all(|addr| addr.ip().is_loopback()));
            }
            Ok(Route::ViaUpstream(_)) => panic!("expected direct route"),
            Err(RouteFailure::Denied(reason)) => panic!("unexpected denial: {reason:?}"),
            Err(RouteFailure::Error(error)) => panic!("unexpected error: {error}"),
        }
    }

    #[test]
    fn a_custom_policy_replaces_the_allowlist_and_the_rebinding_filter() {
        struct LoopbackOnly;
        impl crate::DestinationPolicy for LoopbackOnly {
            fn evaluate(&self, host: &str, _port: u16) -> PolicyDecision {
                if host == "localhost" {
                    PolicyDecision::Allow {
                        permit_local_addresses: true,
                    }
                } else {
                    PolicyDecision::Deny(DenyReason::NotPermittedByPolicy {
                        host: host.to_string(),
                        explanation: format!("host '{host}' is not allowed"),
                    })
                }
            }
        }

        // An empty allowlist would deny `localhost` twice over (not listed,
        // and resolving to loopback); the policy overrides both.
        let mut state = runtime_state(Allowlist::empty());
        state.policy = Some(Arc::new(LoopbackOnly));

        let grant = evaluate_destination("localhost", 80, &state).expect("policy allows localhost");
        assert!(grant.permit_local_addresses);
        assert!(matches!(
            plan_route("localhost", 80, &grant, &state),
            Ok(Route::Direct(_))
        ));

        // And it denies what the allowlist would otherwise have to decide.
        match evaluate_destination("example.com", 443, &state) {
            Err(DenyReason::NotPermittedByPolicy { host, .. }) => assert_eq!(host, "example.com"),
            other => panic!("expected a policy denial, got {other:?}"),
        }
    }

    /// A policy that refuses an address refuses it after the name resolved —
    /// where a list of host patterns cannot reach — whether the policy is the
    /// inner one or the ceiling, and whether or not local addresses were
    /// waived.
    #[test]
    fn a_policy_refusing_an_address_denies_the_route() {
        struct NoLoopback;
        impl crate::DestinationPolicy for NoLoopback {
            fn evaluate(&self, _host: &str, _port: u16) -> PolicyDecision {
                PolicyDecision::Allow {
                    permit_local_addresses: true,
                }
            }

            fn forbids_address(&self, address: std::net::IpAddr) -> bool {
                address.is_loopback()
            }
        }

        for outer in [false, true] {
            let mut state = runtime_state(Allowlist::any());
            if outer {
                state.outer_policy = Some(Arc::new(NoLoopback));
            } else {
                state.policy = Some(Arc::new(NoLoopback));
            }
            let grant = evaluate_destination("localhost", 80, &state).expect("the name is allowed");
            assert!(grant.permit_local_addresses);
            match plan_route("localhost", 80, &grant, &state) {
                Err(RouteFailure::Denied(DenyReason::ResolvedToForbiddenIp { host })) => {
                    assert_eq!(host, "localhost");
                }
                Ok(_) => panic!("expected the address to be refused, got a route"),
                Err(RouteFailure::Denied(reason)) => panic!("unexpected deny reason: {reason:?}"),
                Err(RouteFailure::Error(error)) => panic!("expected a denial, got error: {error}"),
            }
        }
    }

    /// A policy for public addresses only, as the sandbox's own: every host,
    /// never a local address, and `203.0.113.7` / `this-pc` standing for this
    /// computer's own public address and name.
    struct PublicOnly;

    impl crate::DestinationPolicy for PublicOnly {
        fn evaluate(&self, _host: &str, _port: u16) -> PolicyDecision {
            PolicyDecision::Allow {
                permit_local_addresses: false,
            }
        }

        fn forbids_address(&self, address: IpAddr) -> bool {
            address == IpAddr::from([203, 0, 113, 7])
        }

        fn forbids_host_name(&self, host: &str) -> bool {
            host == "this-pc" || host == "this-pc.corp.example"
        }
    }

    fn with_upstream(mut state: RuntimeState) -> RuntimeState {
        state.upstream = UpstreamProxy::parse(Some("http://corp.proxy.example:3128"), None)
            .expect("a valid upstream");
        state
    }

    /// N2: with a corporate upstream proxy, a grant for public addresses only
    /// still refuses what its name shows to be local, before handing it to the
    /// upstream, whether the policy is the inner one or the ceiling.
    #[test]
    fn a_public_only_grant_refuses_local_names_before_the_upstream() {
        for outer in [false, true] {
            let mut state = with_upstream(runtime_state(Allowlist::any()));
            if outer {
                state.outer_policy = Some(Arc::new(PublicOnly));
            } else {
                state.policy = Some(Arc::new(PublicOnly));
            }
            for host in [
                "10.1.2.3",
                "192.168.1.20",
                "127.0.0.1",
                "169.254.169.254",
                "::1",
                "[::ffff:10.0.0.1]",
                "fd00::1",
                "203.0.113.7",
                "localhost",
                "LocalHost.",
                "printer.localhost",
                "this-pc",
                "THIS-PC.corp.example",
                "167772160",
                "0x0a.0x01.0x02.0x03",
                "10.1",
            ] {
                let grant =
                    evaluate_destination(host, 8080, &state).expect("every host is allowed");
                match plan_route(host, 8080, &grant, &state) {
                    Err(RouteFailure::Denied(DenyReason::ResolvedToForbiddenIp {
                        host: denied,
                    })) => {
                        assert_eq!(denied, host);
                    }
                    Ok(Route::ViaUpstream(_)) => {
                        panic!("{host} (outer: {outer}) was handed to the upstream")
                    }
                    Ok(Route::Direct(_)) => panic!("{host} (outer: {outer}) was routed direct"),
                    Err(RouteFailure::Denied(reason)) => {
                        panic!("{host}: unexpected deny reason {reason:?}")
                    }
                    Err(RouteFailure::Error(error)) => panic!("{host}: unexpected error {error}"),
                }
            }
            for host in [
                "example.com",
                "93.184.215.14",
                "2606:4700::1111",
                "intranet.corp",
            ] {
                let grant = evaluate_destination(host, 443, &state).expect("every host is allowed");
                assert!(
                    matches!(
                        plan_route(host, 443, &grant, &state),
                        Ok(Route::ViaUpstream(_))
                    ),
                    "{host} (outer: {outer}) is not handed to the upstream"
                );
            }
        }
    }

    /// N2: a grant that permits local addresses ("any host" without a policy
    /// of its own) still hands every destination to the upstream, as before.
    #[test]
    fn a_grant_with_local_addresses_hands_local_names_to_the_upstream() {
        let state = with_upstream(runtime_state(Allowlist::any()));
        for host in ["10.1.2.3", "localhost"] {
            let grant = evaluate_destination(host, 80, &state).expect("allow-any never denies");
            assert!(grant.permit_local_addresses);
            assert!(
                matches!(
                    plan_route(host, 80, &grant, &state),
                    Ok(Route::ViaUpstream(_))
                ),
                "{host} is not handed to the upstream"
            );
        }
    }

    /// N2: under a host allowlist, a listed name that a ceiling knows as this
    /// computer's is refused before the upstream too, as the direct route
    /// refuses it after resolving it.
    #[test]
    fn an_allowlisted_name_of_this_computer_is_refused_before_the_upstream() {
        let mut state = with_upstream(runtime_state(Allowlist::from_patterns([
            HostPattern::parse("this-pc.corp.example").unwrap(),
            HostPattern::parse("github.com").unwrap(),
        ])));
        state.outer_policy = Some(Arc::new(PublicOnly));
        let grant = evaluate_destination("this-pc.corp.example", 80, &state).expect("listed");
        assert!(!grant.permit_local_addresses);
        assert!(matches!(
            plan_route("this-pc.corp.example", 80, &grant, &state),
            Err(RouteFailure::Denied(
                DenyReason::ResolvedToForbiddenIp { .. }
            ))
        ));
        let grant = evaluate_destination("github.com", 443, &state).expect("listed");
        assert!(matches!(
            plan_route("github.com", 443, &grant, &state),
            Ok(Route::ViaUpstream(_))
        ));
    }

    fn runtime_state(allowlist: Allowlist) -> RuntimeState {
        let (events, _receiver) = futures::channel::mpsc::unbounded();
        RuntimeState {
            allowlist,
            upstream: None,
            events,
            policy: None,
            outer_policy: None,
            active_connections: AtomicUsize::new(0),
        }
    }

    /// An outer policy standing in for this fork's egress allowlist: one host,
    /// loopback and private space permitted (as that allowlist permits them),
    /// and a record of every host it was asked about.
    struct OuterAllowlist {
        allowed: &'static str,
        consulted: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl OuterAllowlist {
        fn new(allowed: &'static str) -> Self {
            Self {
                allowed,
                consulted: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn consulted(&self) -> Vec<String> {
            self.consulted
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }
    }

    impl crate::DestinationPolicy for OuterAllowlist {
        fn evaluate(&self, host: &str, _port: u16) -> PolicyDecision {
            self.consulted
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(host.to_string());
            if host == self.allowed {
                PolicyDecision::Allow {
                    permit_local_addresses: true,
                }
            } else {
                PolicyDecision::Deny(DenyReason::NotPermittedByPolicy {
                    host: host.to_string(),
                    explanation: format!("host '{host}' is not on the network allowlist"),
                })
            }
        }
    }

    /// The nesting this fork puts the terminal sandbox in: a host reaches the
    /// network only when the sandbox's own allowlist *and* the editor-wide
    /// egress allowlist both permit it.
    #[test]
    fn an_outer_policy_intersects_with_the_allowlist_rather_than_widening_it() {
        let outer = Arc::new(OuterAllowlist::new("github.com"));
        let mut state = runtime_state(Allowlist::from_patterns([
            HostPattern::parse("github.com").unwrap(),
            HostPattern::parse("crates.io").unwrap(),
        ]));
        state.outer_policy = Some(outer.clone());

        // In both boxes.
        assert!(evaluate_destination("github.com", 443, &state).is_ok());

        // In the sandbox's list only: the ceiling refuses it, and the client is
        // told which policy to widen.
        match evaluate_destination("crates.io", 443, &state) {
            Err(DenyReason::NotPermittedByPolicy { host, .. }) => assert_eq!(host, "crates.io"),
            other => panic!("expected an outer-policy denial, got {other:?}"),
        }

        // In the ceiling only: still denied, because the sandbox never listed
        // it. The sandbox's own reason wins, since widening *that* list is what
        // would let this through.
        match evaluate_destination("example.com", 443, &state) {
            Err(DenyReason::HostNotInAllowlist { host }) => assert_eq!(host, "example.com"),
            other => panic!("expected an allowlist denial, got {other:?}"),
        }

        // In neither: denied, and the outer policy was never consulted about it
        // — the base decision short-circuits.
        assert!(evaluate_destination("evil.example", 443, &state).is_err());
        assert_eq!(outer.consulted(), vec!["github.com", "crates.io"]);
    }

    #[test]
    fn an_outer_policy_cannot_reopen_loopback_the_inner_decision_closed() {
        // The inner policy waives the DNS-rebinding filter, the outer one also
        // permits local addresses: loopback stays reachable.
        struct Loopback;
        impl crate::DestinationPolicy for Loopback {
            fn evaluate(&self, _host: &str, _port: u16) -> PolicyDecision {
                PolicyDecision::Allow {
                    permit_local_addresses: true,
                }
            }
        }
        let mut state = runtime_state(Allowlist::empty());
        state.policy = Some(Arc::new(Loopback));
        state.outer_policy = Some(Arc::new(OuterAllowlist::new("localhost")));
        let grant = evaluate_destination("localhost", 80, &state).expect("both policies allow it");
        assert!(grant.permit_local_addresses);

        // The sandbox's own allowlist never waives the filter, so the outer
        // policy permitting loopback must not reinstate it: the narrower of the
        // two wins, and the rebinding filter still fires.
        let mut state = runtime_state(Allowlist::from_patterns([
            HostPattern::parse("github.com").unwrap()
        ]));
        state.outer_policy = Some(Arc::new(OuterAllowlist::new("github.com")));
        let grant =
            evaluate_destination("github.com", 443, &state).expect("both policies allow it");
        assert!(!grant.permit_local_addresses);
    }

    /// What an `allow_all_hosts` sandbox becomes once it is nested inside this
    /// fork's egress ceiling: its own half of the decision permits everything,
    /// so the ceiling is the only policy left that can refuse a host. Before
    /// ADR-F17's follow-up such a grant skipped the proxy entirely and the
    /// ceiling never saw the traffic at all.
    #[test]
    fn an_allow_any_inner_decision_leaves_the_outer_policy_deciding_alone() {
        let mut state = runtime_state(Allowlist::any());
        state.outer_policy = Some(Arc::new(OuterAllowlist::new("github.com")));

        // On the ceiling: through, and the local-address waiver allow-any
        // carries survives (this ceiling grants it too).
        let grant = evaluate_destination("github.com", 443, &state).expect("the ceiling allows it");
        assert!(grant.permit_local_addresses);

        // Off it: refused, even though the sandbox itself would have waved
        // every host through.
        match evaluate_destination("evil.example", 443, &state) {
            Err(DenyReason::NotPermittedByPolicy { host, .. }) => assert_eq!(host, "evil.example"),
            other => panic!("expected an outer-policy denial, got {other:?}"),
        }

        // Including IP literals and private space, which allow-any on its own
        // is defined to permit.
        assert!(evaluate_destination("10.0.0.5", 443, &state).is_err());
    }

    /// The half of that grant which must survive: an unrestricted sandbox has
    /// always reached the local machine (a local LLM server, say), and the
    /// egress allowlist exempts loopback, so nesting must not close it.
    #[test]
    fn an_allow_any_inner_decision_still_reaches_loopback_the_ceiling_permits() {
        let mut state = runtime_state(Allowlist::any());
        state.outer_policy = Some(Arc::new(OuterAllowlist::new("localhost")));

        let grant = evaluate_destination("localhost", 80, &state).expect("both halves allow it");
        assert!(grant.permit_local_addresses);
        match plan_route("localhost", 80, &grant, &state) {
            Ok(Route::Direct(pinned)) => {
                let addrs: Vec<SocketAddr> = pinned.socket_addrs().collect();
                assert!(!addrs.is_empty());
                assert!(addrs.iter().all(|addr| addr.ip().is_loopback()));
            }
            Ok(Route::ViaUpstream(_)) => panic!("expected direct route"),
            Err(RouteFailure::Denied(reason)) => panic!("unexpected denial: {reason:?}"),
            Err(RouteFailure::Error(error)) => panic!("unexpected error: {error}"),
        }
    }

    #[test]
    fn parse_authority_form_basic() {
        let (h, p) = parse_authority_form("github.com:443").unwrap();
        assert_eq!(h, "github.com");
        assert_eq!(p, 443);
    }

    #[test]
    fn parse_authority_form_ipv6() {
        let (h, p) = parse_authority_form("[::1]:443").unwrap();
        assert_eq!(h, "[::1]");
        assert_eq!(p, 443);
    }

    #[test]
    fn parse_authority_form_accepts_scheme_default_ports() {
        // Regression test: `Url::parse` elides scheme-default ports, so a
        // naive URL round-trip would reject `host:80` as "missing a port".
        let (h, p) = parse_authority_form("example.com:80").unwrap();
        assert_eq!(h, "example.com");
        assert_eq!(p, 80);
    }

    #[test]
    fn parse_authority_form_requires_port() {
        assert!(parse_authority_form("github.com").is_err());
        assert!(parse_authority_form("[::1]").is_err());
    }

    #[test]
    fn parse_absolute_form_basic() {
        let (h, p, _) = parse_absolute_form_target("http://example.com/path").unwrap();
        assert_eq!(h, "example.com");
        assert_eq!(p, 80);
    }

    #[test]
    fn parse_absolute_form_with_port() {
        let (h, p, _) = parse_absolute_form_target("http://example.com:8080/").unwrap();
        assert_eq!(h, "example.com");
        assert_eq!(p, 8080);
    }

    #[test]
    fn host_header_default_port() {
        let (h, p) = parse_host_header("example.com").unwrap();
        assert_eq!(h, "example.com");
        assert_eq!(p, 80);
    }

    #[test]
    fn host_header_explicit_port() {
        let (h, p) = parse_host_header("example.com:8080").unwrap();
        assert_eq!(h, "example.com");
        assert_eq!(p, 8080);
    }

    #[test]
    fn host_header_ipv6() {
        let (h, p) = parse_host_header("[::1]:443").unwrap();
        assert_eq!(h, "[::1]");
        assert_eq!(p, 443);
    }

    #[test]
    fn detects_ip_literals() {
        assert!(is_ip_literal("1.2.3.4"));
        assert!(is_ip_literal("[::1]"));
        assert!(is_ip_literal("::1"));
        assert!(!is_ip_literal("github.com"));
        assert!(!is_ip_literal("localhost"));
    }

    // Forbidden-IP range coverage lives with the logic in `pinned_host.rs`.

    #[test]
    fn parsed_request_recognizes_connect() {
        let req = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n";
        match ParsedRequest::parse(req).unwrap() {
            ParsedRequest::Connect { host, port } => {
                assert_eq!(host, "example.com");
                assert_eq!(port, 443);
            }
            ParsedRequest::Http { .. } => panic!("expected Connect"),
        }
    }

    #[test]
    fn parsed_request_recognizes_http_absolute_form() {
        let req = b"GET http://example.com/foo HTTP/1.1\r\nHost: example.com\r\n\r\n";
        match ParsedRequest::parse(req).unwrap() {
            ParsedRequest::Http {
                method, host, port, ..
            } => {
                assert_eq!(method, "GET");
                assert_eq!(host, "example.com");
                assert_eq!(port, 80);
            }
            ParsedRequest::Connect { .. } => panic!("expected Http"),
        }
    }

    #[test]
    fn absolute_form_is_rewritten_to_origin_form() {
        let req = b"GET http://example.com/foo?q=1 HTTP/1.1\r\n\
            Host: wrong.example\r\n\
            Proxy-Connection: keep-alive\r\n\
            Proxy-Authorization: Basic c2VjcmV0\r\n\
            User-Agent: test\r\n\r\n";
        match ParsedRequest::parse(req).unwrap() {
            ParsedRequest::Http { request_bytes, .. } => {
                let text = String::from_utf8(request_bytes).unwrap();
                assert!(text.starts_with("GET /foo?q=1 HTTP/1.1\r\n"), "{text}");
                // Host is regenerated from the URI, not trusted from the
                // (mismatched) header.
                assert!(text.contains("Host: example.com\r\n"), "{text}");
                assert!(!text.contains("wrong.example"), "{text}");
                // Proxy-* headers are addressed to us (and may carry
                // credentials); they must not leak to the origin.
                assert!(!text.to_ascii_lowercase().contains("proxy-"), "{text}");
                assert!(text.contains("User-Agent: test\r\n"), "{text}");
                assert!(text.ends_with("\r\n\r\n"), "{text}");
            }
            ParsedRequest::Connect { .. } => panic!("expected Http"),
        }
    }

    #[test]
    fn absolute_form_rewrite_keeps_non_default_port_in_host_header() {
        let req = b"GET http://example.com:8080/ HTTP/1.1\r\nHost: example.com:8080\r\n\r\n";
        match ParsedRequest::parse(req).unwrap() {
            ParsedRequest::Http { request_bytes, .. } => {
                let text = String::from_utf8(request_bytes).unwrap();
                assert!(text.starts_with("GET / HTTP/1.1\r\n"), "{text}");
                assert!(text.contains("Host: example.com:8080\r\n"), "{text}");
            }
            ParsedRequest::Connect { .. } => panic!("expected Http"),
        }
    }

    #[test]
    fn parsed_request_recognizes_http_origin_form_via_host_header() {
        let req = b"GET /foo HTTP/1.1\r\nHost: example.com:8080\r\n\r\n";
        match ParsedRequest::parse(req).unwrap() {
            ParsedRequest::Http {
                host,
                port,
                request_bytes,
                ..
            } => {
                assert_eq!(host, "example.com");
                assert_eq!(port, 8080);
                // Origin-form bytes pass through verbatim.
                assert_eq!(request_bytes, req.to_vec());
            }
            ParsedRequest::Connect { .. } => panic!("expected Http"),
        }
    }
}
