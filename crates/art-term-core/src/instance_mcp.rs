//! Native MCP operations; credentials never enter frontend readback DTOs.
//! All errors are structured [`McpError`]s with fixed English messages —
//! user-facing localized text is the embedding client's job.
use crate::image::{DecodedImage, ImageError, ValidatedImage};
pub use crate::model::{DesktopProfile, DesktopSnapshot};
use crate::secret::Secret;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

/// Hard cap on a single MCP response body (JSON or SSE stream).
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Each JSON-RPC request — including its whole SSE stream — gets this
/// independent budget; there is no lifetime-wide deadline.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Tailnet CGNAT range 100.64.0.0/10, the only plaintext-HTTP trust boundary.
const TAILNET_V4_NETWORK: u32 = 0x6440_0000;
const TAILNET_V4_MASK: u32 = 0xffc0_0000;
/// Tailscale IPv6 ULA prefix fd7a:115c:a1e0::/48.
const TAILNET_V6_PREFIX: [u16; 3] = [0xfd7a, 0x115c, 0xa1e0];

/// Structured MCP client failures. Messages are fixed English strings and
/// never contain tokens, URLs with credentials, or payload data.
#[derive(Debug)]
pub enum McpError {
    /// Desktop token is empty or not ASCII.
    InvalidToken,
    /// Desktop URL failed canonicalization or parsing.
    InvalidUrl,
    /// Plain-HTTP desktop resolved outside loopback/Tailnet.
    UntrustedHttpHost,
    /// Connection, DNS, or TLS failure.
    Transport,
    /// A single request exceeded `REQUEST_TIMEOUT`.
    Timeout,
    /// The server answered with a non-success HTTP status.
    RequestRejected,
    /// Malformed session id, content type, JSON-RPC envelope, or duplicate reply id.
    Protocol,
    /// Response exceeded `MAX_RESPONSE_BYTES`.
    ResponseTooLarge,
    /// The screenshot tool reported `isError`.
    ToolFailed,
    /// The screenshot payload failed image validation.
    InvalidImage(ImageError),
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidToken => "desktop token has invalid format",
            Self::InvalidUrl => "desktop URL has invalid format",
            Self::UntrustedHttpHost => {
                "plain-HTTP desktop must be on Tailnet or localhost; use HTTPS otherwise"
            }
            Self::Transport => "desktop transport failure",
            Self::Timeout => "desktop request timed out",
            Self::RequestRejected => "desktop rejected the request",
            Self::Protocol => "desktop protocol violation",
            Self::ResponseTooLarge => "desktop response too large",
            Self::ToolFailed => "desktop screenshot tool failed",
            Self::InvalidImage(e) => return write!(f, "invalid desktop image: {e}"),
        })
    }
}
impl std::error::Error for McpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidImage(e) => Some(e),
            _ => None,
        }
    }
}

fn trusted_http(ip: IpAddr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    match ip {
        IpAddr::V4(ip) => u32::from(ip) & TAILNET_V4_MASK == TAILNET_V4_NETWORK,
        IpAddr::V6(ip) => ip.segments()[..3] == TAILNET_V6_PREFIX,
    }
}

/// Whether a Screen form should warn that a non-loopback URL uses plain HTTP.
/// This is a presentation hint; connection policy still checks resolved addresses.
pub fn screen_uses_remote_http(raw_url: &str) -> bool {
    let Ok(url) = url::Url::parse(raw_url.trim()) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) => !ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => !ip.is_loopback(),
        Some(url::Host::Domain(name)) => name.trim_end_matches('.') != "localhost",
        None => false,
    }
}

/// Incremental SSE event splitter. `feed` accepts arbitrary chunking —
/// including splits inside a `\r\n` terminator or a `\r\n\r\n` boundary —
/// and returns each completed event block exactly once. Scanning resumes
/// where the previous feed stopped, so total work is O(bytes received).
/// `finish` flushes a trailing event that EOF cut off before its blank
/// line. SSE line terminators are `\r\n`, `\n`, or `\r`; an event ends at
/// an empty line, i.e. two terminators back to back.
struct SseBuffer {
    /// Unparsed tail: everything not yet part of a completed event.
    buf: Vec<u8>,
    /// Index of the next byte to examine for a line terminator. Everything
    /// before it is known to contain no resolvable event boundary.
    scan: usize,
    /// Set when a boundary's second terminator was a trailing `\r` whose
    /// CR-vs-CRLF length was undecidable: the event is already dispatched,
    /// and if the next byte is `\n` it belongs to that CRLF and is skipped.
    pending_lf: bool,
}

impl SseBuffer {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            scan: 0,
            pending_lf: false,
        }
    }

    /// Append `chunk` and return every event completed by this feed.
    fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(chunk);
        self.drain(false)
    }

    /// Flush at EOF: yield remaining complete events plus a trailing
    /// unterminated event, if any bytes are left.
    fn finish(mut self) -> Vec<Vec<u8>> {
        let mut events = self.drain(true);
        if !self.buf.is_empty() {
            events.push(std::mem::take(&mut self.buf));
        }
        events
    }

    /// Length of the line terminator starting at `i`, or `None` when the
    /// bytes needed to decide are not all present yet (`eof` resolves a
    /// trailing `\r` as a lone-CR terminator).
    fn terminator_at(&self, i: usize, eof: bool) -> Option<usize> {
        match self.buf[i] {
            b'\n' => Some(1),
            b'\r' => match self.buf.get(i + 1) {
                Some(b'\n') => Some(2),
                Some(_) => Some(1),
                None if eof => Some(1),
                None => None,
            },
            _ => None,
        }
    }

    /// Scan `buf` for completed events, drain them from the front, and
    /// leave `scan` at the earliest byte that still needs re-examination
    /// (a terminator whose following bytes have not all arrived).
    fn drain(&mut self, eof: bool) -> Vec<Vec<u8>> {
        // A boundary dispatched on a trailing '\r' consumed through that CR;
        // a following '\n' is the LF half of its CRLF and must not be scanned
        // as a new line terminator.
        if self.pending_lf && !self.buf.is_empty() {
            self.pending_lf = false;
            if self.buf[0] == b'\n' {
                self.buf.remove(0);
            }
        }
        let mut events = Vec::new();
        // End offset (in `buf`) of the last completed event; completed
        // events always form a contiguous prefix of `buf`, so `consumed`
        // is also the start of the event currently being scanned.
        let mut consumed = 0usize;
        let mut stalled = false;
        let mut i = self.scan;
        while i < self.buf.len() {
            let Some(off) = self.buf[i..].iter().position(|&b| b == b'\r' || b == b'\n') else {
                break;
            };
            let t = i + off;
            let Some(tlen) = self.terminator_at(t, eof) else {
                // Trailing '\r' that may still become "\r\n": resume here
                // on the next feed.
                self.scan = t;
                stalled = true;
                break;
            };
            // A line ended at `t`; an event boundary needs an empty line,
            // i.e. a second terminator starting right after the first.
            let j = t + tlen;
            let boundary = match self.buf.get(j) {
                Some(b'\r') | Some(b'\n') => match self.terminator_at(j, eof) {
                    Some(blen) => Some(j + blen),
                    // `buf[j]` is a trailing '\r': whether it resolves as a
                    // lone CR or the CR of a CRLF, it is certainly the
                    // blank line's terminator, so the event boundary already
                    // exists. Dispatch now; `pending_lf` consumes an optional
                    // following '\n' on the next drain.
                    None => {
                        self.pending_lf = true;
                        Some(j + 1)
                    }
                },
                // No byte yet to decide whether an empty line follows.
                None if !eof => {
                    self.scan = t;
                    stalled = true;
                    break;
                }
                _ => None,
            };
            match boundary {
                Some(end) => {
                    events.push(self.buf[consumed..t].to_vec());
                    consumed = end;
                    i = end;
                }
                None => i = j,
            }
        }
        if !stalled {
            // Everything up to the end was scanned; only a trailing
            // undecidable terminator can require resuming earlier.
            self.scan = self.buf.len();
        }
        if consumed > 0 {
            self.buf.drain(..consumed);
            self.scan = self.scan.saturating_sub(consumed);
        }
        if self.scan > self.buf.len() {
            self.scan = self.buf.len();
        }
        events
    }
}

/// Scan one batch of completed SSE events for the JSON-RPC reply `want`.
/// More than one match inside a single batch is a protocol violation; a
/// single match must be a well-formed successful response and its
/// `result` is returned.
fn sse_reply(events: &[Vec<u8>], want: u64) -> Result<Option<Value>, McpError> {
    let mut found = None;
    for event in events {
        let Ok(text) = std::str::from_utf8(event) else {
            continue;
        };
        // SSE fields may be separated by CRLF, LF, or a bare CR; split on
        // every terminator byte (`str::lines` ignores lone CR).
        let data = text
            .split(['\r', '\n'])
            .filter_map(|l| l.strip_prefix("data:").map(str::trim_start))
            .collect::<Vec<_>>()
            .join("\n");
        let Ok(r) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if r.get("id").and_then(Value::as_u64) != Some(want) {
            continue;
        }
        if found.is_some() {
            return Err(McpError::Protocol);
        }
        found = Some(r);
    }
    let Some(r) = found else {
        return Ok(None);
    };
    if r["jsonrpc"] != "2.0" || r.get("error").is_some() {
        return Err(McpError::Protocol);
    }
    r.get("result").cloned().map(Some).ok_or(McpError::Protocol)
}

struct Mcp {
    http: reqwest::Client,
    url: String,
    /// `None` only inside `Drop`, which moves the secret into the
    /// background session-DELETE task without copying it.
    token: Option<Secret>,
    session: Option<String>,
    protocol: String,
    next: u64,
}

impl Mcp {
    async fn connect(snapshot: DesktopSnapshot) -> Result<Self, McpError> {
        let token = snapshot.token;
        if !token.expose().is_ascii() {
            return Err(McpError::InvalidToken);
        }
        let url = crate::model::canonical_mcp_url(&snapshot.profile.mcp_url)
            .map_err(|_| McpError::InvalidUrl)?;
        let u = url::Url::parse(&url).map_err(|_| McpError::InvalidUrl)?;
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5));
        if u.scheme() == "http" {
            let host = u
                .host_str()
                .ok_or(McpError::InvalidUrl)?
                .trim_matches(['[', ']']);
            let port = u.port_or_known_default().ok_or(McpError::InvalidUrl)?;
            let addrs: Vec<SocketAddr> = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((host, port)),
            )
            .await
            .map_err(|_| McpError::Timeout)?
            .map_err(|_| McpError::Transport)?
            .collect();
            if addrs.is_empty() || !addrs.iter().all(|a| trusted_http(a.ip())) {
                return Err(McpError::UntrustedHttpHost);
            }
            builder = builder.resolve_to_addrs(host, &addrs);
        }
        let mut m = Self {
            http: builder.build().map_err(|_| McpError::Transport)?,
            url,
            token: Some(token),
            session: None,
            protocol: "2025-03-26".into(),
            next: 0,
        };
        let initialized = m
            .call(
                "initialize",
                json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name":"art-term","version":"1"}}),
            )
            .await;
        let result = async {
            let result = initialized?;
            let version = result["protocolVersion"].as_str().unwrap_or_default();
            if !["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"].contains(&version) {
                return Err(McpError::Protocol);
            }
            m.protocol = version.into();
            m.request(
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                None,
            )
            .await?;
            Ok::<_, McpError>(())
        }
        .await;
        if let Err(e) = result {
            m.close().await;
            return Err(e);
        }
        Ok(m)
    }

    async fn request(&mut self, body: Value, id: Option<u64>) -> Result<Value, McpError> {
        self.request_within(body, id, REQUEST_TIMEOUT).await
    }

    /// `request` with an explicit budget; tests use a short budget to prove
    /// the timeout is per request rather than per connection lifetime.
    async fn request_within(
        &mut self,
        body: Value,
        id: Option<u64>,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        match tokio::time::timeout(timeout, self.request_inner(body, id)).await {
            Ok(result) => result,
            Err(_) => Err(McpError::Timeout),
        }
    }

    async fn request_inner(&mut self, body: Value, id: Option<u64>) -> Result<Value, McpError> {
        let token = self.token.as_ref().ok_or(McpError::Protocol)?;
        let mut req = self
            .http
            .post(&self.url)
            .bearer_auth(token.expose())
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", &self.protocol)
            .json(&body);
        if let Some(s) = &self.session {
            req = req.header("Mcp-Session-Id", s);
        }
        let res = req.send().await.map_err(|e| {
            if e.is_timeout() {
                McpError::Timeout
            } else {
                McpError::Transport
            }
        })?;
        if !res.status().is_success() {
            return Err(McpError::RequestRejected);
        }
        if let Some(s) = res.headers().get("Mcp-Session-Id") {
            let s = s.to_str().map_err(|_| McpError::Protocol)?;
            if s.is_empty() || s.len() > 1024 || !s.bytes().all(|b| (33..=126).contains(&b)) {
                return Err(McpError::Protocol);
            }
            self.session = Some(s.into());
        }
        if id.is_none() && res.status() == reqwest::StatusCode::ACCEPTED {
            return Ok(Value::Null);
        }
        let content_type = res
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if id.is_some() && !matches!(content_type, "application/json" | "text/event-stream") {
            return Err(McpError::Protocol);
        }
        let sse = content_type == "text/event-stream";
        let mut bytes = Vec::new();
        let mut received = 0usize;
        let mut sse_buffer = SseBuffer::new();
        let mut stream = res.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| McpError::Transport)?;
            received = received
                .checked_add(chunk.len())
                .ok_or(McpError::ResponseTooLarge)?;
            if received > MAX_RESPONSE_BYTES {
                return Err(McpError::ResponseTooLarge);
            }
            if sse {
                if let Some(want) = id {
                    if let Some(result) = sse_reply(&sse_buffer.feed(&chunk), want)? {
                        return Ok(result);
                    }
                } else {
                    // Notifications never match a reply id; drain without parsing.
                    let _ = sse_buffer.feed(&chunk);
                }
            } else {
                bytes.extend_from_slice(&chunk);
            }
        }
        let Some(want) = id else {
            return Ok(Value::Null);
        };
        if sse {
            if let Some(result) = sse_reply(&sse_buffer.finish(), want)? {
                return Ok(result);
            }
            return Err(McpError::Protocol);
        }
        let r: Value = serde_json::from_slice(&bytes).map_err(|_| McpError::Protocol)?;
        if r.get("id").and_then(Value::as_u64) != Some(want)
            || r["jsonrpc"] != "2.0"
            || r.get("error").is_some()
        {
            return Err(McpError::Protocol);
        }
        r.get("result").cloned().ok_or(McpError::Protocol)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, McpError> {
        self.next += 1;
        self.request(
            json!({"jsonrpc":"2.0", "id":self.next, "method":method,"params":params}),
            Some(self.next),
        )
        .await
    }

    async fn close(&mut self) {
        let (Some(session), Some(token)) = (self.session.take(), self.token.as_ref()) else {
            return;
        };
        let _ = self
            .http
            .delete(&self.url)
            .bearer_auth(token.expose())
            .header("Mcp-Session-Id", session)
            .header("MCP-Protocol-Version", &self.protocol)
            .timeout(Duration::from_secs(2))
            .send()
            .await;
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let (Some(token), Ok(runtime)) = (self.token.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let http = self.http.clone();
        let url = self.url.clone();
        let protocol = self.protocol.clone();
        runtime.spawn(async move {
            let _ = http
                .delete(url)
                .bearer_auth(token.expose())
                .header("Mcp-Session-Id", session)
                .header("MCP-Protocol-Version", protocol)
                .timeout(Duration::from_secs(2))
                .send()
                .await;
        });
    }
}

/// Connect, run the MCP `initialize` handshake, then close the session.
/// Used by callers that only need to prove the desktop is reachable.
pub async fn verify_connection(snapshot: DesktopSnapshot) -> Result<(), McpError> {
    let mut m = Mcp::connect(snapshot).await?;
    m.close().await;
    Ok(())
}

/// Capture one validated screenshot, keeping the original encoded bytes.
/// The image is base64-decoded and fully validated exactly once.
pub async fn screenshot(snapshot: DesktopSnapshot) -> Result<ValidatedImage, McpError> {
    capture(snapshot, crate::image::decode_mcp_image).await
}

/// Same capture as [`screenshot`] but returns the decoded pixels directly,
/// so terminal clients skip a second base64/decode pass.
pub async fn screenshot_decoded(snapshot: DesktopSnapshot) -> Result<DecodedImage, McpError> {
    capture(snapshot, crate::image::decode_mcp_image_pixels).await
}

/// Shared capture path: connect + handshake, one `tools/call`, session
/// DELETE, then the blocking image decode off the async worker.
async fn capture<T: Send + 'static>(
    snapshot: DesktopSnapshot,
    decode: fn(&Value) -> Result<T, ImageError>,
) -> Result<T, McpError> {
    let mut m = Mcp::connect(snapshot).await?;
    let response = m
        .call("tools/call", json!({"name":"screenshot", "arguments":{}}))
        .await;
    m.close().await;
    let result = response?;
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(McpError::ToolFailed);
    }
    tokio::task::spawn_blocking(move || decode(&result))
        .await
        .map_err(|_| McpError::Protocol)?
        .map_err(McpError::InvalidImage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn snapshot(url: String) -> DesktopSnapshot {
        DesktopSnapshot {
            profile: DesktopProfile {
                id: "fixture-desktop".into(),
                revision: 1,
                name: "Fixture".into(),
                mcp_url: url,
                token_present: true,
            },
            token: Secret::new("fixture-native-token".into()).unwrap(),
        }
    }
    fn image() -> String {
        use image::ImageEncoder;
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&[25, 50, 75], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }
    /// `images` image entries per tools/call reply; `delay` is applied
    /// before every 200 response to exercise per-request timeouts.
    async fn fixture(
        sse: bool,
        bad_id: bool,
        is_error: bool,
        images: usize,
        delay: Duration,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut methods = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut byte = [0u8; 1];
                while !raw.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).await.unwrap();
                    raw.push(byte[0]);
                }
                let header = String::from_utf8(raw).unwrap();
                assert!(header
                    .to_lowercase()
                    .contains("authorization: bearer fixture-native-token"));
                if header.starts_with("DELETE") {
                    methods.push("DELETE".into());
                    assert!(header
                        .to_lowercase()
                        .contains("mcp-session-id: native-fixture-session"));
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    return methods;
                }
                let length: usize = header
                    .lines()
                    .find_map(|line| {
                        line.to_lowercase()
                            .strip_prefix("content-length:")
                            .map(|n| n.trim().parse().unwrap())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let method = request["method"].as_str().unwrap();
                methods.push(method.into());
                if method == "notifications/initialized" {
                    assert!(header
                        .to_lowercase()
                        .contains("mcp-session-id: native-fixture-session"));
                    stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                    continue;
                }
                let result = if method == "initialize" {
                    json!({"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}})
                } else {
                    assert_eq!(method, "tools/call");
                    assert_eq!(request["params"]["name"], "screenshot");
                    let content: Vec<Value> = (0..images)
                        .map(|_| json!({"type":"image","mimeType":"image/png","data":image()}))
                        .collect();
                    json!({"isError":is_error,"content":content})
                };
                let reply = json!({"jsonrpc":"2.0","id":if bad_id && method != "initialize" {json!(999)} else {request["id"].clone()},"result":result});
                let body = if sse {
                    format!("event: message\r\ndata: {reply}\r\n\r\n")
                } else {
                    reply.to_string()
                };
                let content_type = if sse {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                tokio::time::sleep(delay).await;
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nMcp-Session-Id: native-fixture-session\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (url, task)
    }

    /// Same handshake as `fixture`, but a `tools/call` response sends its
    /// headers immediately and then drips SSE body fragments every
    /// `interval` until the client goes away — exercises a per-request
    /// timeout that must cover a slow stream body, not just slow headers.
    async fn drip_fixture(interval: Duration) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut methods = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut byte = [0u8; 1];
                while !raw.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).await.unwrap();
                    raw.push(byte[0]);
                }
                let header = String::from_utf8(raw).unwrap();
                if header.starts_with("DELETE") {
                    methods.push("DELETE".into());
                    assert!(header
                        .to_lowercase()
                        .contains("mcp-session-id: native-fixture-session"));
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    return methods;
                }
                let length: usize = header
                    .lines()
                    .find_map(|line| {
                        line.to_lowercase()
                            .strip_prefix("content-length:")
                            .map(|n| n.trim().parse().unwrap())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let method = request["method"].as_str().unwrap();
                methods.push(method.into());
                if method == "notifications/initialized" {
                    stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                    continue;
                }
                if method == "initialize" {
                    let reply = json!({"jsonrpc":"2.0","id":request["id"].clone(),"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}}});
                    let body = format!("event: message\r\ndata: {reply}\r\n\r\n");
                    stream
                        .write_all(
                            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: native-fixture-session\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes(),
                        )
                        .await
                        .unwrap();
                    continue;
                }
                assert_eq!(method, "tools/call");
                // Headers now; body fragments dribble until the client
                // times out and drops the connection.
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: native-fixture-session\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                loop {
                    tokio::time::sleep(interval).await;
                    if stream.write_all(b"data: dribble\r\n").await.is_err() {
                        break;
                    }
                }
            }
        });
        (url, task)
    }

    #[tokio::test]
    async fn direct_screenshot_negotiates_json_and_sse_without_tools_list() {
        for sse in [false, true] {
            let (url, task) = fixture(sse, false, false, 1, Duration::ZERO).await;
            let shot = screenshot(snapshot(url)).await.unwrap();
            assert_eq!(shot.mime, crate::image::ImageMime::Png);
            assert_eq!(shot.to_base64(), image());
            assert_eq!(
                task.await.unwrap(),
                [
                    "initialize",
                    "notifications/initialized",
                    "tools/call",
                    "DELETE"
                ]
            );
        }
    }
    #[tokio::test]
    async fn screenshot_decoded_returns_pixels_without_second_decode() {
        let (url, task) = fixture(true, false, false, 1, Duration::ZERO).await;
        let shot = screenshot_decoded(snapshot(url)).await.unwrap();
        assert_eq!(shot.mime, crate::image::ImageMime::Png);
        assert_eq!((shot.width, shot.height), (1, 1));
        assert_eq!(shot.pixels.width(), 1);
        assert_eq!(shot.pixels.height(), 1);
        assert_eq!(task.await.unwrap().last().unwrap(), "DELETE");
    }
    #[tokio::test]
    async fn verify_connection_completes_handshake_and_deletes_session() {
        let (url, task) = fixture(true, false, false, 1, Duration::ZERO).await;
        verify_connection(snapshot(url)).await.unwrap();
        assert_eq!(
            task.await.unwrap(),
            ["initialize", "notifications/initialized", "DELETE"]
        );
    }
    #[tokio::test]
    async fn direct_screenshot_rejects_wrong_rpc_identity_and_tool_error_and_deletes_session() {
        for (bad_id, is_error) in [(true, false), (false, true)] {
            let (url, task) = fixture(true, bad_id, is_error, 1, Duration::ZERO).await;
            assert!(screenshot(snapshot(url)).await.is_err());
            assert_eq!(task.await.unwrap().last().unwrap(), "DELETE");
        }
    }
    #[tokio::test]
    async fn screenshot_rejects_multiple_images_in_one_result() {
        for sse in [false, true] {
            let (url, task) = fixture(sse, false, false, 2, Duration::ZERO).await;
            assert!(matches!(
                screenshot(snapshot(url)).await,
                Err(McpError::InvalidImage(ImageError::InvalidEnvelope))
            ));
            assert_eq!(task.await.unwrap().last().unwrap(), "DELETE");
        }
    }
    #[tokio::test]
    async fn request_timeout_is_per_request_not_per_connection() {
        // Each reply is delayed 80ms; a shared 100ms connection budget
        // could never fit two of them, while a per-request 150ms budget can.
        let (url, task) = fixture(true, false, false, 1, Duration::from_millis(80)).await;
        let mut m = Mcp::connect(snapshot(url)).await.unwrap();
        for _ in 0..2 {
            m.next += 1;
            let body = json!({"jsonrpc":"2.0","id":m.next,"method":"tools/call","params":{"name":"screenshot","arguments":{}}});
            m.request_within(body, Some(m.next), Duration::from_millis(150))
                .await
                .unwrap();
        }
        m.next += 1;
        let body = json!({"jsonrpc":"2.0","id":m.next,"method":"tools/call","params":{"name":"screenshot","arguments":{}}});
        assert!(matches!(
            m.request_within(body, Some(m.next), Duration::from_millis(30))
                .await,
            Err(McpError::Timeout)
        ));
        m.close().await;
        task.abort();
    }
    #[tokio::test]
    async fn per_request_timeout_covers_slow_sse_body_not_just_headers() {
        // Headers arrive instantly but the SSE body drips forever: the
        // budget must expire mid-stream, proving it covers the whole
        // request rather than only time-to-first-byte.
        let (url, task) = drip_fixture(Duration::from_millis(30)).await;
        let mut m = Mcp::connect(snapshot(url)).await.unwrap();
        m.next += 1;
        let body = json!({"jsonrpc":"2.0","id":m.next,"method":"tools/call","params":{"name":"screenshot","arguments":{}}});
        // Independent guard: a timeout regression must fail promptly
        // instead of hanging the test until CI kills it.
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            m.request_within(body, Some(m.next), Duration::from_millis(120)),
        )
        .await
        .expect("request_within must respect its own timeout");
        assert!(matches!(result, Err(McpError::Timeout)));
        m.close().await;
        let methods = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(methods.iter().any(|m| m == "DELETE"));
    }
    #[tokio::test]
    async fn dropping_session_sends_authenticated_delete() {
        // Cancel after session establishment without close(): Drop must
        // spawn the background session DELETE while the runtime lives.
        let (url, task) = fixture(true, false, false, 1, Duration::ZERO).await;
        {
            let _m = Mcp::connect(snapshot(url)).await.unwrap();
        }
        let methods = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            methods,
            ["initialize", "notifications/initialized", "DELETE"]
        );
    }
    #[tokio::test]
    async fn direct_http_rejects_untrusted_address() {
        assert!(matches!(
            verify_connection(snapshot("http://192.168.1.1/mcp".into())).await,
            Err(McpError::UntrustedHttpHost)
        ));
    }
    #[test]
    fn trusted_http_accepts_loopback_and_tailnet() {
        for ip in [
            "127.0.0.1",
            "::1",
            "100.64.0.1",
            "100.127.255.255",
            "fd7a:115c:a1e0::1",
        ] {
            assert!(trusted_http(ip.parse().unwrap()));
        }
    }
    #[test]
    fn trusted_http_rejects_other_addresses() {
        for ip in [
            "192.168.1.1",
            "10.0.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "fd7a:115c:a1e1::1",
        ] {
            assert!(!trusted_http(ip.parse().unwrap()));
        }
    }
    #[test]
    fn canonical_url_rejects_unsupported_components() {
        for url in [
            "http://user@127.0.0.1/mcp",
            "http://@127.0.0.1/mcp",
            "http://127.0.0.1/mcp?token=x",
            "http://127.0.0.1/mcp#fragment",
            "ftp://127.0.0.1/mcp",
        ] {
            assert!(crate::model::canonical_mcp_url(url).is_err());
        }
    }

    #[test]
    fn sse_buffer_yields_events_for_arbitrary_chunking() {
        let wire =
            b"event: message\r\ndata: {\"id\":1}\r\n\r\nevent: message\r\ndata: {\"id\":2}\n\n";
        for chunk_size in [usize::MAX, 7, 3, 1] {
            let mut buffer = SseBuffer::new();
            let mut events = Vec::new();
            for chunk in wire.chunks(chunk_size) {
                events.extend(buffer.feed(chunk));
            }
            assert_eq!(events.len(), 2, "chunk size {chunk_size}");
            let first = std::str::from_utf8(&events[0]).unwrap();
            assert!(first.contains("data: {\"id\":1}"), "{first}");
            let second = std::str::from_utf8(&events[1]).unwrap();
            assert!(second.contains("data: {\"id\":2}"), "{second}");
        }
    }

    #[test]
    fn sse_buffer_resumes_inside_split_crlf_crlf_boundary() {
        let mut buffer = SseBuffer::new();
        let mut events = Vec::new();
        // '\r' at end of feed is undecidable until the next byte arrives.
        events.extend(buffer.feed(b"data: one\r"));
        assert!(events.is_empty());
        events.extend(buffer.feed(b"\n\r"));
        // "\r\n\r" is already a complete boundary: CRLF ends the line and
        // the trailing CR is certainly the blank line's terminator.
        assert_eq!(events.len(), 1);
        assert_eq!(std::str::from_utf8(&events[0]).unwrap(), "data: one");
        events.extend(buffer.feed(b"\ndata: two\n\n"));
        // The leading '\n' is the LF half of the pending CRLF and is
        // consumed, not scanned as another line ending.
        assert_eq!(events.len(), 2);
        assert_eq!(std::str::from_utf8(&events[1]).unwrap(), "data: two");
    }

    #[test]
    fn sse_buffer_holds_partial_event_and_flushes_at_eof() {
        let mut buffer = SseBuffer::new();
        assert!(buffer.feed(b"data: a\n").is_empty());
        assert!(buffer.feed(b"data: b").is_empty());
        // No blank line ever arrives: EOF flush yields the trailing event.
        let events = buffer.finish();
        assert_eq!(events.len(), 1);
        assert_eq!(std::str::from_utf8(&events[0]).unwrap(), "data: a\ndata: b");
    }

    #[test]
    fn sse_buffer_accepts_lf_and_cr_only_terminators() {
        let mut buffer = SseBuffer::new();
        let events = buffer.feed(b"data: x\ndata: y\n\n");
        assert_eq!(events.len(), 1);
        // "\r\r" is a CR line ending plus an empty CR line; the boundary
        // completes as soon as the second CR arrives, without waiting for
        // EOF or the next byte.
        let mut buffer = SseBuffer::new();
        let events = buffer.feed(b"data: x\r\r");
        assert_eq!(events.len(), 1);
        assert_eq!(std::str::from_utf8(&events[0]).unwrap(), "data: x");
        assert!(buffer.finish().is_empty());
    }

    #[test]
    fn sse_buffer_consumes_optional_lf_after_cr_cr_boundary() {
        // Boundary ends on a trailing '\r': the event dispatches now, and a
        // following '\n' (the CRLF form) is consumed rather than scanned.
        let mut buffer = SseBuffer::new();
        let events = buffer.feed(b"data: x\r\r");
        assert_eq!(events.len(), 1);
        let events = buffer.feed(b"\ndata: y\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(std::str::from_utf8(&events[0]).unwrap(), "data: y");
        assert!(buffer.finish().is_empty());
        // Same boundary, but the next byte is not '\n': nothing is consumed.
        let mut buffer = SseBuffer::new();
        assert_eq!(buffer.feed(b"data: x\r\r").len(), 1);
        let events = buffer.feed(b"data: y\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(std::str::from_utf8(&events[0]).unwrap(), "data: y");
    }

    #[test]
    fn sse_cr_cr_boundary_still_counts_duplicate_ids() {
        let want = 7u64;
        let mut buffer = SseBuffer::new();
        // Two same-id replies in one chunk, the second ending "\r\r": both
        // events complete in this single feed, so the duplicate is seen.
        let chunk = b"data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\r\r";
        let events = buffer.feed(chunk);
        assert_eq!(events.len(), 2);
        assert!(matches!(sse_reply(&events, want), Err(McpError::Protocol)));
    }

    #[test]
    fn sse_reply_parses_cr_only_field_lines() {
        // SSE fields may use bare CR line endings; `str::lines` would not
        // split them, so the reply must still parse to its JSON-RPC result.
        let event =
            b"event: message\rdata: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"ok\":true}}\r\r";
        let reply = sse_reply(&[event.to_vec()], 3).unwrap().unwrap();
        assert_eq!(reply["ok"], true);
    }

    #[test]
    fn sse_reply_rejects_duplicate_id_within_one_chunk() {
        let want = 7u64;
        let event = |id: u64| {
            format!(
                "data: {}\n\n",
                json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}})
            )
            .into_bytes()
        };
        let batch = vec![event(7), event(7), event(8)];
        assert!(matches!(sse_reply(&batch, want), Err(McpError::Protocol)));
        let batch = vec![event(8), event(7)];
        assert!(sse_reply(&batch, want).unwrap().is_some());
        let errored =
            vec![b"data: {\"jsonrpc\":\"2.0\",\"id\":7,\"error\":{\"code\":1}}\n\n".to_vec()];
        assert!(matches!(sse_reply(&errored, want), Err(McpError::Protocol)));
        assert!(sse_reply(&[event(8)], want).unwrap().is_none());
    }
}
