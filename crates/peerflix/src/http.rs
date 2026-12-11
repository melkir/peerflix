//! Serving a stream's files on localhost with range support, which players
//! need to start early and to seek, and its control.
//!
//! A file is served at `/<index>/<escaped name>`, the name there for the
//! player's title. At `/control`, GET answers with the status, `PUT ?pause`
//! and `PUT ?resume` pause and resume the download, and DELETE stops.

use std::{
    io::SeekFrom,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::TryStreamExt;
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode, body::Frame, header, server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    net::TcpListener,
};
use tokio_util::{io::ReaderStream, sync::CancellationToken, task::AbortOnDropHandle};

use crate::{
    torrent::{Control, Status},
    util::parse_digits,
};

type Body = UnsyncBoxBody<Bytes, std::io::Error>;

/// How long a stream goes without a player connected before it's idle.
const IDLE: Duration = Duration::from_secs(30);

/// An HTTP server for a stream, until dropped.
pub struct Server {
    base: String,
    /// The connections that asked for a file, which players keep open.
    players: Arc<AtomicUsize>,
    _task: AbortOnDropHandle<()>,
}

struct Shared {
    control: Control,
    /// By index, the torrent's file id and length.
    files: Vec<(usize, u64)>,
    stop: CancellationToken,
    players: Arc<AtomicUsize>,
}

impl Server {
    pub async fn start(
        control: Control,
        files: Vec<(usize, u64)>,
        stop: CancellationToken,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let players = Arc::default();
        let shared = Arc::new(Shared {
            control,
            files,
            stop,
            players: Arc::clone(&players),
        });
        let task = AbortOnDropHandle::new(tokio::spawn(accept(listener, shared)));
        Ok(Self {
            base,
            players,
            _task: task,
        })
    }

    pub fn url(&self, index: usize, name: &str) -> String {
        format!("{}/{index}/{}", self.base, escape(name))
    }

    pub fn control_url(&self) -> String {
        format!("{}/control", self.base)
    }

    /// Returns once no player has been connected for IDLE, counting the time
    /// before the first connects.
    pub fn idle(&self) -> impl Future<Output = ()> + use<> {
        let players = Arc::clone(&self.players);
        async move {
            let mut since = tokio::time::Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if players.load(Ordering::Relaxed) > 0 {
                    since = tokio::time::Instant::now();
                } else if since.elapsed() >= IDLE {
                    return;
                }
            }
        }
    }
}

/// Counts a player's connection until dropped.
struct Player(Arc<AtomicUsize>);

impl Drop for Player {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn accept(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        let Ok((sock, _)) = listener.accept().await else {
            // Usually out of file descriptors.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let player = std::sync::OnceLock::new();
            let svc = service_fn(|req| {
                let shared = Arc::clone(&shared);
                let player = &player;
                async move { Ok::<_, std::convert::Infallible>(respond(&shared, player, &req).await) }
            });
            // Players close connections to seek.
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(sock), svc)
                .await;
        });
    }
}

async fn respond<B>(
    shared: &Shared,
    player: &std::sync::OnceLock<Player>,
    req: &Request<B>,
) -> Response<Body> {
    // A web page reaching the server through a rebound DNS name.
    if !local_host(
        req.headers()
            .get(header::HOST)
            .map(|h| h.to_str().unwrap_or("?")),
    ) {
        return text(StatusCode::FORBIDDEN, String::new());
    }
    let path = req.uri().path();
    if path == "/control" {
        return control(shared, req.method(), req.uri().query()).await;
    }
    let file = path
        .split('/')
        .nth(1)
        .and_then(parse_digits::<usize>)
        .and_then(|k| shared.files.get(k));
    let Some(&(id, len)) = file else {
        return text(StatusCode::NOT_FOUND, "no such file".into());
    };
    player.get_or_init(|| {
        shared.players.fetch_add(1, Ordering::Relaxed);
        Player(Arc::clone(&shared.players))
    });
    serve(shared, id, len, req).await
}

/// Serves the range req asks for of file id, of len bytes.
async fn serve<B>(shared: &Shared, id: usize, len: u64, req: &Request<B>) -> Response<Body> {
    let head = match *req.method() {
        Method::GET => false,
        Method::HEAD => true,
        _ => return text(StatusCode::METHOD_NOT_ALLOWED, String::new()),
    };
    let range = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok());
    let (status, start, end) = match parse_range(range, len) {
        Range::Full => (StatusCode::OK, 0, len),
        Range::Part(start, end) => (StatusCode::PARTIAL_CONTENT, start, end),
        Range::Unsatisfiable => {
            let mut resp = text(StatusCode::RANGE_NOT_SATISFIABLE, String::new());
            resp.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{len}").parse().expect("valid"),
            );
            return resp;
        }
    };
    let mut resp = Response::builder()
        .status(status)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, end - start);
    if status == StatusCode::PARTIAL_CONTENT {
        resp = resp.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{len}", end - 1),
        );
    }
    if head {
        return resp.body(full(Bytes::new())).expect("valid headers");
    }
    let mut reader = match Arc::clone(shared.control.torrent()).stream(id).await {
        Ok(reader) => reader,
        Err(e) => return text(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    };
    if let Err(e) = reader.seek(SeekFrom::Start(start)).await {
        return text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let body = ReaderStream::with_capacity(reader.take(end - start), 64 << 10).map_ok(Frame::data);
    resp.body(StreamBody::new(body).boxed_unsync())
        .expect("valid headers")
}

async fn control(shared: &Shared, method: &Method, query: Option<&str>) -> Response<Body> {
    #[derive(Serialize)]
    struct Json {
        #[serde(flatten)]
        status: Status,
        pausable: bool,
        text: String,
    }
    let paused = match (method, query) {
        (&Method::GET, _) => {
            let status = shared.control.status();
            let json = Json {
                status,
                pausable: status.pausable(),
                text: status.describe(),
            };
            let body = serde_json::to_string(&json).expect("the status serializes");
            let resp = Response::builder().header(header::CONTENT_TYPE, "application/json");
            return resp.body(full(body.into())).expect("valid headers");
        }
        (&Method::PUT, Some("pause")) => true,
        (&Method::PUT, Some("resume")) => false,
        (&Method::DELETE, _) => {
            shared.stop.cancel();
            return text(StatusCode::NO_CONTENT, String::new());
        }
        // Including the CORS preflight a web page needs to send PUT or DELETE.
        _ => return text(StatusCode::METHOD_NOT_ALLOWED, String::new()),
    };
    match shared.control.set_paused(paused).await {
        Ok(()) => text(StatusCode::NO_CONTENT, String::new()),
        // Such as pausing twice.
        Err(e) => text(StatusCode::CONFLICT, format!("{e:#}")),
    }
}

fn text(status: StatusCode, body: String) -> Response<Body> {
    let mut resp = Response::new(full(body.into()));
    *resp.status_mut() = status;
    resp
}

fn full(body: Bytes) -> Body {
    Full::new(body).map_err(|e| match e {}).boxed_unsync()
}

/// Whether a Host header names localhost, or is absent, as from HTTP/1.0.
fn local_host(host: Option<&str>) -> bool {
    let Some(host) = host else { return true };
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    ["127.0.0.1", "::1", "localhost"]
        .iter()
        .any(|l| name.eq_ignore_ascii_case(l))
}

#[derive(Debug, PartialEq, Eq)]
enum Range {
    Full,
    /// Start and exclusive end.
    Part(u64, u64),
    Unsatisfiable,
}

/// Parses a Range header for a file of len bytes. Anything but a single
/// byte range gets the whole file, as RFC 9110 allows.
fn parse_range(header: Option<&str>, len: u64) -> Range {
    let Some((first, last)) = header.and_then(|h| h.strip_prefix("bytes=")?.split_once('-')) else {
        return Range::Full;
    };
    let (start, end) = match (parse_digits::<u64>(first), parse_digits::<u64>(last)) {
        // The last n bytes.
        (None, Some(n)) if first.is_empty() => (len.saturating_sub(n), len),
        (Some(start), None) if last.is_empty() => (start, len),
        (Some(start), Some(end)) if start <= end => (start, end.saturating_add(1).min(len)),
        _ => return Range::Full,
    };
    if start < len {
        Range::Part(start, end)
    } else {
        Range::Unsatisfiable
    }
}

/// Escapes name for a URL path segment.
fn escape(name: &str) -> String {
    name.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        use Range::*;
        for (header, want) in [
            (None, Full),
            (Some("bytes=0-9"), Part(0, 10)),
            (Some("bytes=90-"), Part(90, 100)),
            (Some("bytes=90-500"), Part(90, 100)),
            (Some("bytes=-10"), Part(90, 100)),
            (Some("bytes=-500"), Part(0, 100)),
            (Some("bytes=100-"), Unsatisfiable),
            (Some("bytes=-0"), Unsatisfiable),
            (Some("bytes=9-0"), Full),
            (Some("bytes=0-1,5-6"), Full),
            (Some("items=0-1"), Full),
        ] {
            assert_eq!(parse_range(header, 100), want, "{header:?}");
        }
    }

    #[test]
    fn local_hosts() {
        for (host, want) in [
            (None, true),
            (Some("127.0.0.1:8888"), true),
            (Some("LocalHost"), true),
            (Some("[::1]:8888"), true),
            (Some("evil.example"), false),
            (Some("127.0.0.1.evil.example:80"), false),
        ] {
            assert_eq!(local_host(host), want, "{host:?}");
        }
    }

    #[test]
    fn escapes() {
        assert_eq!(
            escape("[Grp] Show - 01.mkv"),
            "%5BGrp%5D%20Show%20-%2001.mkv"
        );
        assert_eq!(escape("a/b?é"), "a%2Fb%3F%C3%A9");
    }
}
