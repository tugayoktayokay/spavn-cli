const MAX_HTTP_BODY_BYTES: u64 = 16 * 1024 * 1024;

use std::sync::Mutex;
use std::time::{Duration, SystemTime};

/// Agent tuned for long-lived streaming (SSE) responses.
///
/// `timeout_per_read` restarts on every transport read, so a slow model never
/// trips a total-body budget, while a dead connection still fails within 180s.
///
/// Shared process-wide (an `Agent` clone shares its pool) so consecutive model calls reuse the
/// TCP/TLS connection. ureq probes a pooled socket before reuse and measures idle time with
/// `Instant`, which stands still while the machine sleeps: after a resume a dead connection would
/// look fresh and swallow the request. So the pool is also dropped by wall-clock idle time.
pub fn agent_stream() -> ureq::Agent {
    pooled_agent(&STREAM_POOL)
}

type StreamPool = Mutex<Option<(ureq::Agent, SystemTime)>>;

fn pooled_agent(pool: &StreamPool) -> ureq::Agent {
    let mut slot = pool.lock().unwrap_or_else(|e| e.into_inner());
    let now = SystemTime::now();
    let agent = match slot.take() {
        Some((agent, last_used)) if pool_is_fresh(last_used, now) => agent,
        _ => build_agent_stream(),
    };
    *slot = Some((agent.clone(), now));
    agent
}

/// Longer than ureq's 15s default because tool calls sit between two model calls; short enough
/// to stay under the idle limits of common NATs and proxies.
const STREAM_IDLE: Duration = Duration::from_secs(30);

static STREAM_POOL: StreamPool = Mutex::new(None);

/// A clock that went backwards counts as stale.
fn pool_is_fresh(last_used: SystemTime, now: SystemTime) -> bool {
    now.duration_since(last_used)
        .is_ok_and(|idle| idle < STREAM_IDLE)
}

/// A long answer is activity too: idle time starts when its body ends.
fn mark_stream_used() {
    if let Some((_, last_used)) = &mut *STREAM_POOL.lock().unwrap_or_else(|e| e.into_inner()) {
        *last_used = SystemTime::now();
    }
}

fn build_agent_stream() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(360)))
        .timeout_per_read(Some(Duration::from_secs(180)))
        .max_idle_age(STREAM_IDLE)
        .http_status_as_error(false)
        .build();
    config.into()
}

/// True for the line that ends a model stream (`[DONE]`, or Anthropic's `message_stop`).
fn is_sse_terminal(line: &str) -> bool {
    let line = line.trim();
    if let Some(event) = line.strip_prefix("event:") {
        return event.trim() == "message_stop";
    }
    line.strip_prefix("data:").is_some_and(|data| {
        let data = data.trim();
        data == "[DONE]" || data.contains(r#""type":"message_stop""#)
    })
}

/// After a transport error the other pooled sockets are suspect too (network change, VPN toggle):
/// a retry must dial fresh.
pub(crate) fn reset_stream_pool() {
    clear_pool(&STREAM_POOL);
}

fn clear_pool(pool: &StreamPool) {
    *pool.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Forwards response lines to `send` until EOF, or until `send` returns false (receiver gone).
///
/// The receiver leaves at the terminal event, a few bytes before the body really ends, and ureq
/// only pools a connection whose body was read to EOF. So after a terminal event the short tail is
/// drained; a receiver that left earlier (cancelled turn) still drops the connection at once.
pub(crate) fn pump_sse_lines(
    reader: impl std::io::BufRead,
    mut send: impl FnMut(String) -> bool,
) -> std::io::Result<()> {
    const MAX_TAIL_LINES: usize = 16;
    let mut finished = false;
    let mut receiver_gone = false;
    let mut tail_lines = 0usize;
    for line in reader.lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) if receiver_gone => return Ok(()),
            Err(err) => {
                reset_stream_pool();
                return Err(err);
            }
        };
        finished = finished || is_sse_terminal(&line);
        if !receiver_gone {
            receiver_gone = !send(line);
        }
        if receiver_gone {
            tail_lines += 1;
            if !finished || tail_lines > MAX_TAIL_LINES {
                return Ok(());
            }
        }
    }
    mark_stream_used();
    Ok(())
}

/// Follows redirects by hand so every hop is classified before it is dialled.
///
/// ureq's automatic redirect following (default: 10 hops) validated nothing but the URL the
/// caller typed, so `evil.example` could answer `302 → http://169.254.169.254/…` and the
/// metadata service was reached on the second hop. Returns the final response.
/// Resolves a redirect `Location` header (absolute, protocol-relative, root-relative, query-only,
/// or path-relative) against the `base` URL so manual redirect following does not reject valid
/// relative locations such as `Location: /docs/v2`.
pub(crate) fn resolve_redirect_url(base: &str, location: &str) -> Option<String> {
    let loc = location.trim();
    if loc.is_empty() {
        return None;
    }
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return Some(loc.to_string());
    }
    let scheme_end = base.find("://")?;
    let scheme = &base[..scheme_end];
    if loc.starts_with("//") {
        return Some(format!("{scheme}:{loc}"));
    }
    let after_scheme = &base[scheme_end + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let origin = &base[..scheme_end + 3 + authority_end];
    if loc.starts_with('/') {
        return Some(format!("{origin}{loc}"));
    }
    let base_no_frag = base.split('#').next().unwrap_or(base);
    if loc.starts_with('#') {
        return Some(format!("{base_no_frag}{loc}"));
    }
    let base_no_query = base_no_frag.split('?').next().unwrap_or(base_no_frag);
    if loc.starts_with('?') {
        return Some(format!("{base_no_query}{loc}"));
    }
    let path_part = &base_no_query[origin.len()..];
    let dir = match path_part.rfind('/') {
        Some(idx) => &path_part[..=idx],
        None => "/",
    };
    Some(format!("{origin}{dir}{loc}"))
}

fn call_with_manual_redirects(
    agent: &ureq::Agent,
    mut url: String,
    headers: &[(&str, &str)],
    follow: bool,
) -> Result<(u16, String), String> {
    const MAX_HOPS: usize = 5;
    let mut hops = 0usize;
    // A caller that deliberately targets loopback (local model discovery) still gets its
    // answer, but a redirect there is never followed: that is the pivot this guard exists for.
    let follow = follow && !crate::guard::egress_is_blocked(&url);
    loop {
        let mut request = agent.get(&url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.call().map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        if follow && matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(raw_next) = location else {
                let text = response
                    .body_mut()
                    .with_config()
                    .limit(MAX_HTTP_BODY_BYTES)
                    .read_to_string()
                    .unwrap_or_default();
                return Ok((status, text));
            };
            hops += 1;
            if hops > MAX_HOPS {
                return Err(format!("redirect limit exceeded (>{MAX_HOPS})"));
            }
            let next = resolve_redirect_url(&url, &raw_next)
                .ok_or_else(|| format!("redirect location could not be resolved: {raw_next}"))?;
            if crate::guard::egress_is_blocked(&next) {
                return Err(format!(
                    "redirect to a non-public address refused: {}",
                    next
                ));
            }
            url = next;
            continue;
        }

        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_HTTP_BODY_BYTES)
            .read_to_string()
            .map_err(|e| e.to_string())?;
        return Ok((status, text));
    }
}

/// Resolver that refuses to hand back an address the egress policy forbids.
///
/// Classifying the *hostname* is not enough: `127.0.0.1.nip.io` is a public-looking name that
/// resolves to loopback, and a rebinding attacker can answer differently on the second lookup.
/// Resolving here means the address that was checked is the address that gets dialled.
#[derive(Debug, Default)]
struct PublicOnlyResolver {
    inner: ureq::unversioned::resolver::DefaultResolver,
}

impl ureq::unversioned::resolver::Resolver for PublicOnlyResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let addrs = self.inner.resolve(uri, config, timeout)?;
        for addr in addrs.iter() {
            if crate::guard::blocked_addr(addr.ip()) {
                return Err(ureq::Error::Other(
                    format!(
                        "egress policy: {} resolves to a non-public address ({})",
                        uri.authority().map(|a| a.host()).unwrap_or("?"),
                        addr.ip()
                    )
                    .into(),
                ));
            }
        }
        Ok(addrs)
    }
}

fn agent_with_timeout(secs: u64) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(secs.max(1))))
        .timeout_connect(Some(Duration::from_secs(secs.max(1))))
        .http_status_as_error(false)
        .max_redirects(0)
        .build();
    config.into()
}

/// Same timeouts, but DNS is pinned to public addresses only.
fn agent_public_only(secs: u64) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(secs.max(1))))
        .timeout_connect(Some(Duration::from_secs(secs.max(1))))
        .http_status_as_error(false)
        .max_redirects(0)
        .build();
    ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        PublicOnlyResolver::default(),
    )
}

pub fn post_json(
    url: &str,
    body: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<(u16, String), String> {
    post_with(
        &agent_with_timeout(timeout_secs),
        url,
        "application/json",
        body,
        headers,
    )
}

/// Same as [`post_json`] but returns the raw response body (e.g. audio/image bytes).
pub fn post_json_bytes(
    url: &str,
    body: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<(u16, Vec<u8>), String> {
    let agent = agent_with_timeout(timeout_secs);
    let mut request = agent.post(url).header("Content-Type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = request.send(body).map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_HTTP_BODY_BYTES)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    Ok((status, bytes))
}

/// Form POST to a public host; DNS is pinned like [`get_text_public`]. No redirects are followed.
pub fn post_form_public(
    url: &str,
    body: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<(u16, String), String> {
    if crate::guard::egress_is_blocked(url) {
        return Err(format!("{url} is not a public address (egress policy)"));
    }
    post_with(
        &agent_public_only(timeout_secs),
        url,
        "application/x-www-form-urlencoded",
        body,
        headers,
    )
}

fn post_with(
    agent: &ureq::Agent,
    url: &str,
    content_type: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> Result<(u16, String), String> {
    let mut request = agent.post(url).header("Content-Type", content_type);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = request.send(body).map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .with_config()
        .limit(MAX_HTTP_BODY_BYTES)
        .read_to_string()
        .map_err(|e| e.to_string())?;
    Ok((status, text))
}

pub fn get_text(
    url: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<(u16, String), String> {
    get_text_following(url, headers, timeout_secs, true)
}

/// Same as [`get_text`] with an explicit redirect policy.
pub fn get_text_following(
    url: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
    follow: bool,
) -> Result<(u16, String), String> {
    let agent = agent_with_timeout(timeout_secs);
    call_with_manual_redirects(&agent, url.to_string(), headers, follow)
}

/// Unattended fetch: every hop and every resolved address must be public.
///
/// This is the variant `web` uses. It additionally pins DNS through
/// [`PublicOnlyResolver`], so a name that resolves to loopback (or rebinds between the check and
/// the dial) is refused at connect time rather than trusted on the strength of its spelling.
pub fn get_text_public(
    url: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<(u16, String), String> {
    let agent = agent_public_only(timeout_secs);
    call_with_manual_redirects(&agent, url.to_string(), headers, true)
}

/// Unattended binary fetch with the same egress/DNS pinning and manual redirect checks as
/// [`get_text_public`]. Returns `(status, content_type, bytes)`, capped at `max_bytes`.
pub fn get_bytes_public(
    url: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<(u16, String, Vec<u8>), String> {
    if crate::guard::egress_is_blocked(url) {
        return Err(format!("{url} is not a public address (egress policy)"));
    }
    const MAX_HOPS: usize = 5;
    let agent = agent_public_only(timeout_secs);
    let mut current = url.to_string();
    let mut hops = 0usize;
    loop {
        let mut request = agent.get(&current);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.call().map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(raw_next) = location else {
                let ct = response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let bytes = response
                    .body_mut()
                    .with_config()
                    .limit(max_bytes as u64)
                    .read_to_vec()
                    .unwrap_or_default();
                return Ok((status, ct, bytes));
            };
            hops += 1;
            if hops > MAX_HOPS {
                return Err(format!("redirect limit exceeded (>{MAX_HOPS})"));
            }
            let next = resolve_redirect_url(&current, &raw_next)
                .ok_or_else(|| format!("redirect location could not be resolved: {raw_next}"))?;
            if crate::guard::egress_is_blocked(&next) {
                return Err(format!("redirect to a non-public address refused: {next}"));
            }
            current = next;
            continue;
        }
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(max_bytes as u64)
            .read_to_vec()
            .map_err(|e| e.to_string())?;
        return Ok((status, ct, bytes));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn resolve_redirect_url_handles_relative_and_protocol_relative_locations() {
        assert_eq!(
            resolve_redirect_url("https://example.com/a/b?x=1", "/docs/v2").as_deref(),
            Some("https://example.com/docs/v2")
        );
        assert_eq!(
            resolve_redirect_url("https://example.com/a/b", "c/d").as_deref(),
            Some("https://example.com/a/c/d")
        );
        assert_eq!(
            resolve_redirect_url("https://example.com/a/b?old=1", "?new=2").as_deref(),
            Some("https://example.com/a/b?new=2")
        );
        assert_eq!(
            resolve_redirect_url("https://example.com/a", "//cdn.example.com/x.js").as_deref(),
            Some("https://cdn.example.com/x.js")
        );
        assert_eq!(
            resolve_redirect_url("https://example.com/a", "http://127.0.0.1/secret").as_deref(),
            Some("http://127.0.0.1/secret")
        );
        let resolved = resolve_redirect_url("https://example.com/old", "/new").unwrap();
        assert!(!crate::guard::egress_is_blocked(&resolved));
    }

    #[test]
    fn an_unattended_fetch_never_reaches_loopback() {
        // The URL classifier alone was not enough: `127.0.0.1.nip.io` is a public-looking name,
        // so the resolver is the guard that actually holds. Pinning it here proves the refusal
        // happens at connect time, before any byte is spoken.
        let (port, _rx) = serve_once("HTTP/1.1 200 OK", r#"{"ok":true}"#);
        let url = format!("http://127.0.0.1:{}/v1/models", port);
        let err = get_text_public(&url, &[], 5).expect_err("loopback entry must be refused");
        assert!(err.to_lowercase().contains("egress policy"), "{err}");
    }

    #[test]
    fn a_redirect_hop_into_a_private_address_is_classified_as_blocked() {
        // `call_with_manual_redirects` asks `guard::egress_is_blocked` about every `Location`
        // before dialling it. These are the pivots that used to slip through ureq's automatic
        // follower, so each one must classify as blocked on its own.
        for target in [
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://10.0.0.1/",
            "http://192.168.1.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://0.0.0.0/",
            "http://localhost/",
            "http://something.local/",
        ] {
            assert!(
                crate::guard::egress_is_blocked(target),
                "redirect pivot not blocked: {target}"
            );
        }
        assert!(!crate::guard::egress_is_blocked(
            "https://api.anthropic.com/v1/messages"
        ));
    }

    /// Serves one canned HTTP/1.1 response on an ephemeral loopback port and returns
    /// `(port, captured_request)` where the captured request is filled in by the thread.
    fn serve_once(
        status_line: &'static str,
        body: &'static str,
    ) -> (u16, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let port = listener.local_addr().expect("local addr").port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut captured = String::new();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        captured.push_str(&line);
                        if line == "\r\n" || line == "\n" {
                            break;
                        }
                    }
                }
            }
            let mut stream = stream;
            let _ = stream.write_all(
                format!(
                    "{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status_line,
                    body.len(),
                    body
                )
                .as_bytes(),
            );
            let _ = stream.flush();
            let _ = tx.send(captured);
        });
        (port, rx)
    }

    #[test]
    fn post_json_returns_status_and_body_and_forwards_headers() {
        let (port, captured) = serve_once("HTTP/1.1 201 Created", r#"{"ok":true}"#);
        let url = format!("http://127.0.0.1:{}/v1/chat", port);
        let (status, body) = post_json(&url, r#"{"a":1}"#, &[("x-api-key", "sk-test")], 5)
            .expect("post_json should succeed against the loopback stub");
        assert_eq!(status, 201);
        assert_eq!(body, r#"{"ok":true}"#);

        let request = captured
            .recv_timeout(Duration::from_secs(5))
            .expect("captured request");
        let lower = request.to_lowercase();
        assert!(
            lower.contains("post /v1/chat"),
            "unexpected request line: {request}"
        );
        assert!(
            lower.contains("x-api-key: sk-test"),
            "custom header missing: {request}"
        );
        assert!(
            lower.contains("content-type: application/json"),
            "content-type missing: {request}"
        );
    }

    #[test]
    fn get_text_returns_error_status_without_failing() {
        let (port, _captured) = serve_once("HTTP/1.1 429 Too Many Requests", "rate limited");
        let url = format!("http://127.0.0.1:{}/models", port);
        let (status, body) =
            get_text(&url, &[], 5).expect("http_status_as_error(false) keeps error bodies");
        assert_eq!(status, 429);
        assert_eq!(body, "rate limited");
    }

    /// Keep-alive SSE server; reports how many TCP connections `requests` calls needed.
    ///
    /// Uses its own pool: router tests that provoke transport errors clear the global one.
    fn connections_used(
        body: &'static str,
        terminal: &'static str,
        requests: usize,
        after_each: impl Fn(&StreamPool),
    ) -> usize {
        let pool = StreamPool::new(None);
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut stream = stream;
                    loop {
                        let mut length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let lower = line.to_lowercase();
                            if let Some(v) = lower.strip_prefix("content-length:") {
                                length = v.trim().parse().unwrap();
                            }
                            if line == "\r\n" {
                                break;
                            }
                        }
                        let mut request = vec![0u8; length];
                        std::io::Read::read_exact(&mut reader, &mut request).unwrap();
                        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
                        write!(stream, "{head}{:x}\r\n{body}\r\n", body.len()).unwrap();
                        stream.flush().unwrap();
                        // The end-of-body chunk arrives late, as it does behind a real proxy.
                        std::thread::sleep(Duration::from_millis(30));
                        write!(stream, "0\r\n\r\n").unwrap();
                    }
                });
            }
        });
        for _ in 0..requests {
            let mut response = pooled_agent(&pool)
                .post(&format!("http://127.0.0.1:{port}/v1/chat"))
                .send("{}")
                .unwrap();
            // Same exit as the routers: the receiver hangs up on the terminal line.
            let mut gone = false;
            let reader = BufReader::new(response.body_mut().as_reader());
            pump_sse_lines(reader, |line| {
                let keep = !gone;
                gone = gone || line == terminal;
                keep
            })
            .unwrap();
            after_each(&pool);
        }
        accepted.load(Ordering::SeqCst)
    }

    #[test]
    fn consecutive_model_streams_reuse_one_connection() {
        assert_eq!(
            connections_used("data: {}\n\ndata: [DONE]\n\n", "data: [DONE]", 3, |_| {}),
            1
        );
        let stop = r#"data: {"type":"message_stop"}"#;
        assert_eq!(
            connections_used(
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                stop,
                3,
                |_| {}
            ),
            1
        );
    }

    #[test]
    fn a_cleared_pool_dials_fresh() {
        assert_eq!(
            connections_used("data: [DONE]\n\n", "data: [DONE]", 3, clear_pool),
            3
        );
    }

    #[test]
    fn the_pool_expires_by_wall_clock() {
        let now = SystemTime::now();
        assert!(pool_is_fresh(now - Duration::from_secs(5), now));
        assert!(!pool_is_fresh(now - Duration::from_secs(3600), now));
        assert!(!pool_is_fresh(now + Duration::from_secs(5), now));
    }

    #[test]
    fn a_cancelled_stream_stops_reading_immediately() {
        let mut sent = 0;
        let mut reader = std::io::Cursor::new("data: a\ndata: b\ndata: c\ndata: [DONE]\n");
        pump_sse_lines(&mut reader, |_| {
            sent += 1;
            false
        })
        .unwrap();
        assert_eq!(sent, 1);
        assert_eq!(reader.position(), 8, "must not drain an unfinished stream");
    }

    #[test]
    fn the_tail_drain_is_bounded_and_quoted_markers_do_not_end_a_stream() {
        let text = format!("data: [DONE]\n{}", ": ping\n".repeat(500));
        let mut reader = std::io::Cursor::new(text.as_str());
        pump_sse_lines(&mut reader, |_| false).unwrap();
        assert!((reader.position() as usize) < text.len() / 2);
        assert!(!is_sse_terminal(
            r#"data: {"text":"\"type\":\"message_stop\""}"#
        ));
        assert!(!is_sse_terminal(r#"data: {"text":"[DONE]"}"#));
    }
}
