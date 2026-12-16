//! Bounded, authenticated HTTP/1 transport for the native hosted session.
//!
//! This server owns only transport. Mutations and resource publication remain disabled until
//! their respective admission and snapshot implementations exist.

use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, TcpListener};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN, WWW_AUTHENTICATE,
    X_CONTENT_TYPE_OPTIONS,
};
use hyper::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Serialize;
use solidcraft_remote_protocol::wire::{
    Capabilities, Counter, Handshake, LeaseRequest, MAX_CONTROL_BODY_BYTES, MAX_HTTP_HANDLERS, OperationRequest, PROTOCOL_VERSION, Refusal,
    RefusalCode, StateHead,
};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use super::auth::BearerToken;

const HEADER_LIMIT: usize = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

type HttpResponse = Response<Full<Bytes>>;
type StateSource = dyn Fn() -> StateHead + Send + Sync;

/// One explicitly enumerated, in-memory asset. Request paths are never used as file paths.
struct Asset {
    path: &'static str,
    content_type: &'static str,
    contents: &'static [u8],
}

struct Context {
    token: BearerToken,
    state_head: Box<StateSource>,
    assets: &'static [Asset],
    asset_build_id: Option<&'static str>,
}

impl Context {
    fn handshake(&self, server_epoch: String) -> Handshake {
        Handshake {
            protocol_version: PROTOCOL_VERSION,
            asset_build_id: self.asset_build_id.map(str::to_owned),
            server_epoch,
            capabilities: Capabilities::default(),
        }
    }
}

pub(super) struct HttpServer {
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl HttpServer {
    pub(super) fn start(
        listener: TcpListener,
        token: BearerToken,
        state_head: impl Fn() -> StateHead + Send + Sync + 'static,
        on_failure: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        Self::start_with_assets(listener, token, state_head, on_failure, &[], None)
    }

    fn start_with_assets(
        listener: TcpListener,
        token: BearerToken,
        state_head: impl Fn() -> StateHead + Send + Sync + 'static,
        on_failure: impl FnOnce() + Send + 'static,
        assets: &'static [Asset],
        asset_build_id: Option<&'static str>,
    ) -> io::Result<Self> {
        if !listener.local_addr()?.ip().is_loopback() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "HTTP listener must be loopback"));
        }
        listener.set_nonblocking(true)?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let listener = {
            let _entered = runtime.enter();
            tokio::net::TcpListener::from_std(listener)?
        };
        let (shutdown, receiver) = oneshot::channel();
        let context = Arc::new(Context { token, state_head: Box::new(state_head), assets, asset_build_id });
        let thread = thread::Builder::new().name("solidcraft-http".into()).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(serve(listener, receiver, context))))
                .unwrap_or_else(|_| Err(io::Error::other("HTTP server thread failed")));
            if result.is_err() {
                on_failure();
            }
            result
        })?;
        Ok(Self { shutdown: Some(shutdown), thread: Some(thread) })
    }

    pub(super) fn stop(mut self) -> io::Result<()> {
        self.shutdown_and_join()
    }

    fn shutdown_and_join(&mut self) -> io::Result<()> {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        match self.thread.take() {
            Some(thread) => thread.join().map_err(|_| io::Error::other("HTTP server thread failed"))?,
            None => Ok(()),
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        let _ = self.shutdown_and_join();
    }
}

async fn serve(listener: tokio::net::TcpListener, mut shutdown: oneshot::Receiver<()>, context: Arc<Context>) -> io::Result<()> {
    let mut connections = JoinSet::new();
    let result = loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break Ok(()),
            Some(_) = connections.join_next(), if !connections.is_empty() => {},
            accepted = listener.accept() => {
                match accepted {
                    Ok((socket, _)) if connections.len() == MAX_HTTP_HANDLERS => {
                        // Refuse the connection before parsing or buffering any request.
                        drop(socket);
                    }
                    Ok((socket, _)) => {
                        let context = Arc::clone(&context);
                        connections.spawn(async move {
                            let service = service_fn(move |request| handle(request, Arc::clone(&context)));
                            let mut builder = http1::Builder::new();
                            builder.keep_alive(false).max_headers(32).max_buf_size(HEADER_LIMIT)
                                .timer(TokioTimer::new()).header_read_timeout(HEADER_TIMEOUT);
                            let connection = builder.serve_connection(TokioIo::new(socket), service);
                            let _ = tokio::time::timeout(REQUEST_TIMEOUT, connection).await;
                        });
                    }
                    Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset | io::ErrorKind::WouldBlock) => {
                        tokio::select! {
                            _ = &mut shutdown => break Ok(()),
                            _ = tokio::time::sleep(ACCEPT_RETRY) => {},
                        }
                    }
                    Err(error) => break Err(error),
                }
            }
        }
    };
    // There is no admitted work in this slice. Drop all active connections and join their tasks.
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    result
}

fn single_header(headers: &HeaderMap, name: hyper::header::HeaderName) -> Option<&HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    if values.next().is_some() { None } else { Some(first) }
}

#[derive(PartialEq, Eq)]
enum LoopbackHost {
    Localhost,
    Ip(IpAddr),
}

fn host_port(value: &str) -> Option<(LoopbackHost, u16)> {
    if value.is_empty() || !value.is_ascii() || value.bytes().any(|b| b.is_ascii_whitespace() || matches!(b, b'@' | b'/' | b'\\' | b'?' | b'#')) {
        return None;
    }
    let (host, port) = if let Some(value) = value.strip_prefix('[') {
        let (host, rest) = value.split_once(']')?;
        let ip = host.parse::<std::net::Ipv6Addr>().ok()?;
        if !ip.is_loopback() {
            return None;
        }
        (LoopbackHost::Ip(IpAddr::V6(ip)), rest)
    } else {
        let (host, rest) = value.split_once(':').map_or((value, ""), |(host, _)| (host, &value[host.len()..]));
        let parsed = if host.eq_ignore_ascii_case("localhost") {
            LoopbackHost::Localhost
        } else {
            let ip = host.parse::<std::net::Ipv4Addr>().ok()?;
            if !ip.is_loopback() {
                return None;
            }
            LoopbackHost::Ip(IpAddr::V4(ip))
        };
        (parsed, rest)
    };
    let port = if port.is_empty() {
        80
    } else {
        let digits = port.strip_prefix(':')?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse::<u16>().ok()?
    };
    Some((host, port))
}

fn valid_host_origin(headers: &HeaderMap) -> Result<(), RefusalCode> {
    let host = single_header(headers, HOST).and_then(|value| value.to_str().ok()).and_then(host_port).ok_or(RefusalCode::InvalidHost)?;
    if headers.contains_key(ORIGIN) {
        let origin = single_header(headers, ORIGIN)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("http://"))
            .and_then(host_port)
            .ok_or(RefusalCode::InvalidOrigin)?;
        if origin != host {
            return Err(RefusalCode::InvalidOrigin);
        }
    }
    Ok(())
}

fn response(status: StatusCode, content_type: &'static str, bytes: impl Into<Bytes>) -> HttpResponse {
    let mut response = Response::new(Full::new(bytes.into()));
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static("frame-ancestors 'none'"));
    response.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

fn json<T: Serialize>(status: StatusCode, value: &T) -> HttpResponse {
    match serde_json::to_vec(value) {
        Ok(body) => response(status, "application/json", body),
        Err(_) => refusal(RefusalCode::Internal),
    }
}

fn refusal(code: RefusalCode) -> HttpResponse {
    let status = match code {
        RefusalCode::InvalidHost | RefusalCode::InvalidOrigin | RefusalCode::InvalidRequest => StatusCode::BAD_REQUEST,
        RefusalCode::Unauthenticated => StatusCode::UNAUTHORIZED,
        RefusalCode::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        RefusalCode::BodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        RefusalCode::RequestTimeout => StatusCode::REQUEST_TIMEOUT,
        RefusalCode::Busy => StatusCode::SERVICE_UNAVAILABLE,
        RefusalCode::NotFound => StatusCode::NOT_FOUND,
        RefusalCode::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
        RefusalCode::UnsupportedAction => StatusCode::NOT_IMPLEMENTED,
        RefusalCode::ProtocolMismatch | RefusalCode::BuildMismatch | RefusalCode::EpochChanged => StatusCode::CONFLICT,
        RefusalCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    };
    // Refusal contains only static server-controlled strings and is always serializable.
    let body = serde_json::to_vec(&Refusal::unadmitted(code))
        .unwrap_or_else(|_| b"{\"code\":\"internal\",\"message\":\"Internal error\",\"admitted\":false}".to_vec());
    let mut reply = response(status, "application/json", body);
    if code == RefusalCode::Unauthenticated {
        reply.headers_mut().insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    reply
}

async fn handle(request: Request<Incoming>, context: Arc<Context>) -> Result<HttpResponse, Infallible> {
    Ok(route(request, &context).await)
}

async fn route(request: Request<Incoming>, context: &Context) -> HttpResponse {
    if let Err(code) = valid_host_origin(request.headers()) {
        return refusal(code);
    }
    let uri = request.uri();
    if uri.scheme().is_some() || uri.authority().is_some() || !uri.path().starts_with('/') {
        return refusal(RefusalCode::InvalidRequest);
    }
    let path = uri.path();
    let is_api = path == "/api" || path.starts_with("/api/");
    if is_api && !single_header(request.headers(), AUTHORIZATION).is_some_and(|value| context.token.matches(value.as_bytes())) {
        return refusal(RefusalCode::Unauthenticated);
    }
    if uri.query().is_some() {
        return refusal(RefusalCode::InvalidRequest);
    }
    if !is_api {
        if request.method() != Method::GET {
            return refusal(RefusalCode::MethodNotAllowed);
        }
        return context
            .assets
            .iter()
            .find(|asset| asset.path == path)
            .map_or_else(|| refusal(RefusalCode::NotFound), |asset| response(StatusCode::OK, asset.content_type, asset.contents));
    }
    let method = request.method();
    if path == "/api/v1/handshake" || path == "/api/v1/state" {
        if method != Method::GET {
            return refusal(RefusalCode::MethodNotAllowed);
        }
        let state = (context.state_head)();
        if path == "/api/v1/state" {
            return json(StatusCode::OK, &state);
        }
        return json(StatusCode::OK, &context.handshake(state.server_epoch));
    }
    if path == "/api/v1/operations" || path == "/api/v1/writer-lease" {
        if method != Method::POST {
            return refusal(RefusalCode::MethodNotAllowed);
        }
        let operation = path == "/api/v1/operations";
        return control_request(request, context, operation).await;
    }
    let reserved = path.strip_prefix("/api/v1/operations/").is_some_and(|id| id.parse::<Counter>().is_ok())
        || ["/api/v1/snapshots/", "/api/v1/scenes/"].iter().any(|prefix| path.strip_prefix(*prefix).is_some_and(canonical_id));
    if reserved && method != Method::GET {
        return refusal(RefusalCode::MethodNotAllowed);
    }
    refusal(RefusalCode::NotFound)
}

fn canonical_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

async fn control_request(request: Request<Incoming>, context: &Context, operation: bool) -> HttpResponse {
    let headers = request.headers();
    let valid_type = single_header(headers, CONTENT_TYPE).and_then(|value| value.to_str().ok()).is_some_and(|value| {
        let mut parts = value.split(';');
        parts.next().is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
            && parts.all(|part| part.trim().eq_ignore_ascii_case("charset=utf-8"))
    });
    if !valid_type || headers.contains_key(CONTENT_ENCODING) {
        return refusal(RefusalCode::UnsupportedMediaType);
    }
    if let Some(value) = headers.get(CONTENT_LENGTH) {
        match value.to_str().ok().and_then(|s| s.parse::<u64>().ok()) {
            Some(size) if size > MAX_CONTROL_BODY_BYTES as u64 => return refusal(RefusalCode::BodyTooLarge),
            None => return refusal(RefusalCode::InvalidRequest),
            _ => {}
        }
    }
    let mut body = request.into_body();
    let body = match tokio::time::timeout(BODY_TIMEOUT, async {
        let mut bytes = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| RefusalCode::InvalidRequest)?;
            if let Some(data) = frame.data_ref() {
                if data.len() > MAX_CONTROL_BODY_BYTES.saturating_sub(bytes.len()) {
                    return Err(RefusalCode::BodyTooLarge);
                }
                bytes.extend_from_slice(data);
            }
        }
        Ok(bytes)
    })
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(code)) => return refusal(code),
        Err(_) => return refusal(RefusalCode::RequestTimeout),
    };
    let (client, epoch) = if operation {
        match serde_json::from_slice::<OperationRequest>(&body) {
            Ok(value) => (value.client, value.server_epoch),
            Err(_) => return refusal(RefusalCode::InvalidRequest),
        }
    } else {
        match serde_json::from_slice::<LeaseRequest>(&body) {
            Ok(value) => (value.client, value.server_epoch),
            Err(_) => return refusal(RefusalCode::InvalidRequest),
        }
    };
    let handshake = context.handshake((context.state_head)().server_epoch);
    if let Err(code) = handshake.check_client(&client) {
        return refusal(code);
    }
    if epoch != handshake.server_epoch {
        return refusal(RefusalCode::EpochChanged);
    }
    refusal(RefusalCode::UnsupportedAction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use solidcraft_remote_protocol::wire::{Lifecycle, PersistenceState};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, TcpStream};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const ASSETS: &[Asset] = &[
        Asset { path: "/", content_type: "text/html", contents: b"independent fixture" },
        Asset { path: "/app-test.js", content_type: "text/javascript", contents: b"fixture code" },
    ];
    const LEASE: &str = r#"{"protocol_version":{"major":1,"minor":0},"asset_build_id":"fixture-build","server_epoch":"epoch-1","page_id":"page-1","action":{"kind":"acquire"}}"#;
    const OPERATION: &str = r#"{"protocol_version":{"major":1,"minor":0},"asset_build_id":"fixture-build","server_epoch":"epoch-1","writer_lease":"lease-1","operation_seq":"9007199254740993","document_id":"doc-1","expected_revision":"9007199254740993","snapshot_id":"snap-1","action":{"kind":"undo"}}"#;

    fn state() -> StateHead {
        StateHead {
            server_epoch: "epoch-1".into(),
            document_id: "doc-1".into(),
            document_revision: Counter(9_007_199_254_740_993),
            snapshot: None,
            lifecycle: Lifecycle::Ready,
            persistence: PersistenceState { dirty: false, saved_revision: None, recovery_available: false },
        }
    }

    fn server(with_assets: bool) -> (HttpServer, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = BearerToken::parse(TOKEN.as_bytes()).unwrap();
        let server = if with_assets {
            HttpServer::start_with_assets(listener, token, state, || {}, ASSETS, Some("fixture-build")).unwrap()
        } else {
            HttpServer::start(listener, token, state, || {}).unwrap()
        };
        (server, addr)
    }

    fn exchange(addr: SocketAddr, request: &[u8]) -> (u16, Vec<u8>, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        stream.write_all(request).unwrap();
        let mut reply = Vec::new();
        if let Err(error) = stream.read_to_end(&mut reply) {
            assert!(!reply.is_empty(), "no HTTP reply: {error}");
        }
        let split = reply.windows(4).position(|part| part == b"\r\n\r\n").unwrap();
        let headers = reply[..split].to_vec();
        let status = std::str::from_utf8(&headers).unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, headers, reply[split + 4..].to_vec())
    }

    fn request(addr: SocketAddr, method: &str, path: &str, headers: &str, body: &[u8]) -> (u16, Vec<u8>, Vec<u8>) {
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: localhost:8123\r\n{headers}Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        request.extend_from_slice(body);
        exchange(addr, &request)
    }

    fn auth() -> String {
        format!("Authorization: Bearer {TOKEN}\r\n")
    }

    fn assert_refusal(reply: (u16, Vec<u8>, Vec<u8>), status: u16, code: &str) {
        assert_eq!(reply.0, status);
        let value: serde_json::Value = serde_json::from_slice(&reply.2).unwrap();
        assert_eq!(value["code"], code);
        assert_eq!(value["admitted"], false);
        assert!(!String::from_utf8_lossy(&reply.2).contains(TOKEN));
    }

    #[test]
    fn real_socket_handshake_state_and_static_routes_are_separate() {
        let (server, addr) = server(true);
        let headers = format!("{}Origin: http://localhost:8123\r\n", auth());
        let reply = request(addr, "GET", "/api/v1/handshake", &headers, b"");
        assert_eq!(reply.0, 200);
        let handshake: serde_json::Value = serde_json::from_slice(&reply.2).unwrap();
        assert_eq!(handshake["asset_build_id"], "fixture-build");
        assert_eq!(handshake["server_epoch"], "epoch-1");
        assert_eq!(handshake["capabilities"]["edit"], false);
        assert!(String::from_utf8_lossy(&reply.1).to_ascii_lowercase().contains("cache-control: no-store"));
        let reply = request(addr, "GET", "/api/v1/state", &auth(), b"");
        assert_eq!(reply.0, 200);
        let head: serde_json::Value = serde_json::from_slice(&reply.2).unwrap();
        assert_eq!(head["document_revision"], "9007199254740993");
        assert!(head["snapshot"].is_null());
        let default_port = format!("GET /api/v1/state HTTP/1.1\r\nHost: localhost:80\r\n{}Origin: http://localhost\r\n\r\n", auth());
        assert_eq!(exchange(addr, default_port.as_bytes()).0, 200);
        let ipv6_host = format!("GET /api/v1/state HTTP/1.1\r\nHost: [::1]:43210\r\n{}Origin: http://[::1]:43210\r\n\r\n", auth());
        assert_eq!(exchange(addr, ipv6_host.as_bytes()).0, 200);
        let static_reply = request(addr, "GET", "/", "", b"");
        assert_eq!(static_reply.0, 200);
        assert_eq!(static_reply.2, b"independent fixture");
        assert!(String::from_utf8_lossy(&static_reply.1).contains("content-security-policy: frame-ancestors 'none'"));
        assert_refusal(request(addr, "GET", "/not-embedded", "", b""), 404, "not_found");
        assert_refusal(request(addr, "GET", "/../app-test.js", "", b""), 404, "not_found");
        server.stop().unwrap();
    }

    #[test]
    fn production_has_no_asset_identity_or_fallback_bundle() {
        let (server, addr) = server(false);
        assert_refusal(request(addr, "GET", "/", "", b""), 404, "not_found");
        let reply = request(addr, "GET", "/api/v1/handshake", &auth(), b"");
        let handshake: serde_json::Value = serde_json::from_slice(&reply.2).unwrap();
        assert!(handshake["asset_build_id"].is_null());
        let headers = format!("{}Content-Type: application/json\r\n", auth());
        assert_refusal(request(addr, "POST", "/api/v1/writer-lease", &headers, LEASE.as_bytes()), 409, "build_mismatch");
        server.stop().unwrap();
    }

    #[test]
    fn rejects_host_origin_auth_query_and_unknown_routes() {
        let (server, addr) = server(true);
        for host in ["evil.example:8123", "localhost.evil:8123", "127.0.0.1.evil:8123", "[::2]:8123", "localhost:"] {
            let raw = format!("GET /api/v1/state HTTP/1.1\r\nHost: {host}\r\n{}\r\n", auth());
            assert_refusal(exchange(addr, raw.as_bytes()), 400, "invalid_host");
        }
        let duplicate = format!("GET /api/v1/state HTTP/1.1\r\nHost: localhost:8123\r\nHost: localhost:8123\r\n{}\r\n", auth());
        assert_refusal(exchange(addr, duplicate.as_bytes()), 400, "invalid_host");
        for origin in
            ["http://evil.example:8123", "https://localhost:8123", "http://127.0.0.1:8123", "http://localhost:8124", "null", "http://localhost:8123/"]
        {
            let headers = format!("{}Origin: {origin}\r\n", auth());
            assert_refusal(request(addr, "GET", "/api/v1/state", &headers, b""), 400, "invalid_origin");
        }
        let duplicate_origin = format!("{}Origin: http://localhost:8123\r\nOrigin: http://localhost:8123\r\n", auth());
        assert_refusal(request(addr, "GET", "/api/v1/state", &duplicate_origin, b""), 400, "invalid_origin");
        let duplicate_auth = format!("{}{}", auth(), auth());
        assert_refusal(request(addr, "GET", "/api/v1/state", &duplicate_auth, b""), 401, "unauthenticated");
        let no_auth = request(addr, "GET", "/api/v1/state", "", b"");
        assert!(String::from_utf8_lossy(&no_auth.1).contains("www-authenticate: Bearer"));
        assert_refusal(no_auth, 401, "unauthenticated");
        assert_refusal(request(addr, "PATCH", "/api/v1/nonexistent", "", b""), 401, "unauthenticated");
        assert_refusal(request(addr, "GET", "/api/v1/state?token=secret", &auth(), b""), 400, "invalid_request");
        assert_refusal(request(addr, "GET", "/api/v1/missing", &auth(), b""), 404, "not_found");
        assert_refusal(request(addr, "GET", "/api/v1/operations/123", &auth(), b""), 404, "not_found");
        assert_refusal(request(addr, "POST", "/api/v1/operations/01", &auth(), b""), 404, "not_found");
        assert_refusal(request(addr, "POST", "/api/v1/snapshots/abc", &auth(), b""), 405, "method_not_allowed");
        assert_refusal(request(addr, "GET", "http://localhost:8123/api/v1/state", &auth(), b""), 400, "invalid_request");
        server.stop().unwrap();
    }

    #[test]
    fn control_requests_are_strict_and_never_admitted() {
        let (server, addr) = server(true);
        let headers = format!("{}Content-Type: application/json\r\n", auth());
        let post = |path: &str, body: &[u8]| request(addr, "POST", path, &headers, body);
        for (path, body) in [("/api/v1/operations", OPERATION), ("/api/v1/writer-lease", LEASE)] {
            assert_refusal(post(path, body.as_bytes()), 501, "unsupported_action");
            let major = body.replace(r#""major":1"#, r#""major":2"#);
            assert_refusal(post(path, major.as_bytes()), 409, "protocol_mismatch");
            let build = body.replace("fixture-build", "other-build");
            assert_refusal(post(path, build.as_bytes()), 409, "build_mismatch");
            let epoch = body.replace("epoch-1", "epoch-old");
            assert_refusal(post(path, epoch.as_bytes()), 409, "epoch_changed");
            let extra = body.replace(r#""server_epoch":"epoch-1""#, r#""server_epoch":"epoch-1","extra":true"#);
            assert_refusal(post(path, extra.as_bytes()), 400, "invalid_request");
            let invalid_action =
                body.replace(r#""kind":"undo""#, r#""kind":"not_supported""#).replace(r#""kind":"acquire""#, r#""kind":"not_supported""#);
            assert_refusal(post(path, invalid_action.as_bytes()), 400, "invalid_request");
        }
        for body in [&b"{"[..], &b"\xff"[..], &b"[]"[..], &b"{\"protocol_version\":7}"[..]] {
            assert_refusal(post("/api/v1/writer-lease", body), 400, "invalid_request");
        }
        assert_refusal(request(addr, "POST", "/api/v1/operations", &auth(), OPERATION.as_bytes()), 415, "unsupported_media_type");
        let encoded = format!("{headers}Content-Encoding: gzip\r\n");
        assert_refusal(request(addr, "POST", "/api/v1/operations", &encoded, OPERATION.as_bytes()), 415, "unsupported_media_type");
        server.stop().unwrap();
    }

    #[test]
    fn body_limits_apply_to_fixed_and_streamed_requests_before_admission() {
        let (server, addr) = server(true);
        let fixed = format!(
            "POST /api/v1/operations HTTP/1.1\r\nHost: localhost:8123\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            auth(),
            MAX_CONTROL_BODY_BYTES + 1
        );
        assert_refusal(exchange(addr, fixed.as_bytes()), 413, "body_too_large");

        let mut chunked = format!("POST /api/v1/operations HTTP/1.1\r\nHost: localhost:8123\r\n{}Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n", auth(), MAX_CONTROL_BODY_BYTES + 1).into_bytes();
        chunked.extend(std::iter::repeat_n(b' ', MAX_CONTROL_BODY_BYTES + 1));
        chunked.extend_from_slice(b"\r\n0\r\n\r\n");
        assert_refusal(exchange(addr, &chunked), 413, "body_too_large");

        // No body is needed to reject an unauthenticated request, even with a huge declared size.
        let unauth = format!("POST /api/v1/operations HTTP/1.1\r\nHost: localhost:8123\r\nContent-Length: {}\r\n\r\n", MAX_CONTROL_BODY_BYTES + 1);
        assert_refusal(exchange(addr, unauth.as_bytes()), 401, "unauthenticated");
        server.stop().unwrap();
    }

    #[test]
    fn excess_connection_is_closed_without_reading_a_request() {
        let (server, addr) = server(true);
        let mut active = Vec::new();
        for _ in 0..MAX_HTTP_HANDLERS {
            let mut socket = TcpStream::connect(addr).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            write!(
                socket,
                "POST /api/v1/operations HTTP/1.1\r\nHost: localhost:8123\r\n{}Content-Type: application/json\r\nContent-Length: 1\r\nExpect: 100-continue\r\n\r\n",
                auth()
            )
            .unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "HTTP/1.1 100 Continue\r\n");
            active.push(reader);
        }
        let mut excess = TcpStream::connect(addr).unwrap();
        excess.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        assert_closed(&mut excess);
        server.stop().unwrap();
        drop(active);
    }

    fn assert_closed(stream: &mut TcpStream) {
        let mut bytes = [0; 1];
        match stream.read(&mut bytes) {
            Ok(0) => {}
            Err(error) if matches!(error.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted) => {}
            other => panic!("connection remained open: {other:?}"),
        }
    }

    #[test]
    fn shutdown_closes_incomplete_connections() {
        let (server, addr) = server(true);
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        stream.write_all(b"GET /api/v1/state HTTP/1.1\r\nHost: localhost\r\n").unwrap();
        server.stop().unwrap();
        assert_closed(&mut stream);
    }
}
