//! A dependency-free HTTP/1.1 `/metrics` endpoint, and a JSON push client
//! (OTLP/HTTP, CloudEvents) over http or https.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, Context};

/// A response.
pub struct Reply {
    pub status: &'static str,
    pub content_type: &'static str,
    /// Extra header lines, each ending in `\r\n`.
    pub headers: &'static str,
    pub body: String,
}

impl Reply {
    pub fn new(status: &'static str, content_type: &'static str, body: String) -> Self {
        Reply {
            status,
            content_type,
            headers: "",
            body,
        }
    }

    pub fn json(body: String) -> Self {
        Reply::new("200 OK", "application/json", body)
    }

    /// A `/metrics` response.
    pub fn metrics(body: String) -> Self {
        Reply::new("200 OK", "text/plain; version=0.0.4; charset=utf-8", body)
    }
}

/// What the routes get to see of a request.
#[derive(Debug, Default, PartialEq)]
pub struct Request {
    pub path: String,
    /// The raw query string.
    pub query: String,
    pub host: Option<String>,
}

/// Answers a request on its connection's own thread, so it may take its time
/// without holding up a scrape. `None` passes the request on.
pub type Direct = Arc<dyn Fn(&Request) -> Option<Reply> + Send + Sync>;

/// Serve `GET /metrics` on `listen` forever, calling `render` per scrape.
/// With `tls`, every connection is HTTPS.
#[cfg(test)]
pub fn serve(
    listen: &str,
    tls: Option<crate::tls::Reloader>,
    render: impl Fn() -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    serve_routes(listen, tls, None, |path, _query| {
        (path == "/metrics").then(|| render().map(Reply::metrics))
    })
}

/// Connections handled at once; more are closed right away.
const MAX_CONNECTIONS: usize = 64;
/// A client must finish the TLS handshake and its request within this.
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);
/// And must have read the whole response within this.
const RESPONSE_DEADLINE: Duration = Duration::from_secs(120);
/// Request line plus headers.
const MAX_REQUEST: u64 = 16 << 10;

/// `None` is a 404.
type Answer = Option<anyhow::Result<Reply>>;

/// A parsed request on its way to the thread that owns the routes.
struct Job {
    path: String,
    query: String,
    answer: mpsc::Sender<Answer>,
}

/// Serve GET requests on `listen` forever. `direct` is asked first, on the
/// connection's thread; the rest goes to `route`. `route` gets the path and the
/// raw query string and returns `None` for a 404. `/healthz` is built in.
///
/// `route` runs on the calling thread, one request at a time. Connections
/// are read and written on threads of their own, so a slow client holds up
/// nobody else, and `/healthz` answers while a scrape is being rendered.
pub fn serve_routes(
    listen: &str,
    tls: Option<crate::tls::Reloader>,
    direct: Option<Direct>,
    route: impl Fn(&str, &str) -> Answer,
) -> anyhow::Result<()> {
    let (jobs, inbox) = mpsc::channel::<Job>();
    accept(listen, tls, direct, Some(jobs))?;
    for job in inbox {
        // The client may be gone by now.
        let _ = job.answer.send(route(&job.path, &job.query));
    }
    Ok(())
}

/// Serve only `direct` (and `/healthz`) on `listen`, in the background.
pub fn serve_direct(
    listen: &str,
    tls: Option<crate::tls::Reloader>,
    direct: Direct,
) -> anyhow::Result<()> {
    accept(listen, tls, Some(direct), None)
}

/// Bind `listen` and handle its connections in the background.
fn accept(
    listen: &str,
    mut tls: Option<crate::tls::Reloader>,
    direct: Option<Direct>,
    jobs: Option<mpsc::Sender<Job>>,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(listen).with_context(|| format!("binding {listen}"))?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    eprintln!("mvmeter: serving on {scheme}://{listen}");
    std::thread::spawn(move || {
        let open = Arc::new(AtomicUsize::new(0));
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                // Out of file descriptors, most likely: don't spin.
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            if open.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                continue;
            }
            let config = tls.as_mut().map(|r| r.config());
            let (direct, jobs) = (direct.clone(), jobs.clone());
            let slot = Slot::take(&open);
            let spawned = std::thread::Builder::new().spawn(move || {
                let _slot = slot;
                let stream = Timed::new(stream);
                let result = match config {
                    None => handle(stream, direct.as_ref(), jobs.as_ref()),
                    Some(c) => rustls::ServerConnection::new(c)
                        .map_err(Into::into)
                        .and_then(|conn| {
                            let stream = rustls::StreamOwned::new(conn, stream);
                            handle(stream, direct.as_ref(), jobs.as_ref())
                        }),
                };
                if let Err(e) = result {
                    // Handshake failures, scanners, timeouts: log and move on.
                    eprintln!("mvmeter: connection error: {e:#}");
                }
            });
            if let Err(e) = spawned {
                eprintln!("mvmeter: connection dropped: {e}");
            }
        }
    });
    Ok(())
}

/// Counts one open connection while it lives.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(open: &Arc<AtomicUsize>) -> Self {
        open.fetch_add(1, Ordering::Relaxed);
        Slot(open.clone())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A socket with one deadline for everything read from it and one for
/// everything written, however the peer spreads its bytes out.
struct Timed {
    stream: TcpStream,
    read_by: Instant,
    /// Set by the first write.
    write_by: Option<Instant>,
}

impl Timed {
    fn new(stream: TcpStream) -> Self {
        Timed {
            stream,
            read_by: Instant::now() + REQUEST_DEADLINE,
            write_by: None,
        }
    }
}

fn left(by: Instant) -> std::io::Result<Option<Duration>> {
    match by.saturating_duration_since(Instant::now()) {
        Duration::ZERO => Err(std::io::ErrorKind::TimedOut.into()),
        d => Ok(Some(d)),
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_read_timeout(left(self.read_by)?)?;
        self.stream.read(buf)
    }
}

impl Write for Timed {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let by = *self
            .write_by
            .get_or_insert_with(|| Instant::now() + REQUEST_DEADLINE + RESPONSE_DEADLINE);
        self.stream.set_write_timeout(left(by)?)?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

fn handle<S: Read + Write>(
    mut stream: S,
    direct: Option<&Direct>,
    jobs: Option<&mpsc::Sender<Job>>,
) -> anyhow::Result<()> {
    let Some(request) = read_request(&mut stream)? else {
        return Ok(()); // a TCP health check
    };
    let r = respond(request, direct, jobs)?;
    write!(
        stream,
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
        r.status,
        r.content_type,
        r.body.len(),
        r.headers,
    )?;
    stream.write_all(r.body.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn respond(
    request: Request,
    direct: Option<&Direct>,
    jobs: Option<&mpsc::Sender<Job>>,
) -> anyhow::Result<Reply> {
    if request.path == "/healthz" {
        return Ok(Reply::new("200 OK", "text/plain", "ok\n".into()));
    }
    if let Some(reply) = direct.and_then(|d| d(&request)) {
        return Ok(reply);
    }
    let Request { path, query, .. } = request;
    let answer = match jobs {
        None => None,
        Some(jobs) => {
            let (answer, wait) = mpsc::channel();
            jobs.send(Job {
                path: path.clone(),
                query,
                answer,
            })
            .context("server is stopping")?;
            wait.recv().context("server is stopping")?
        }
    };
    Ok(match answer {
        Some(Ok(r)) => r,
        Some(Err(e)) => {
            eprintln!("mvmeter: {path} failed: {e:#}");
            Reply::new(
                "500 Internal Server Error",
                "text/plain",
                format!("{e:#}\n"),
            )
        }
        None => Reply::new("404 Not Found", "text/plain", "not found\n".into()),
    })
}

/// Read the request line and headers. `None` if the peer closed without
/// asking anything.
fn read_request(stream: &mut impl Read) -> anyhow::Result<Option<Request>> {
    let mut reader = BufReader::new(stream.take(MAX_REQUEST));
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let target = line.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut request = Request {
        path: path.to_string(),
        query: query.to_string(),
        host: None,
    };
    // Read all headers so the client sees a clean close.
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 {
            if reader.get_ref().limit() == 0 {
                bail!("request headers over {MAX_REQUEST} bytes");
            }
            break;
        }
        if h == "\r\n" || h == "\n" {
            break;
        }
        if let Some((name, value)) = h.split_once(':') {
            if name.eq_ignore_ascii_case("host") {
                request.host = Some(value.trim().to_string());
            }
        }
    }
    Ok(Some(request))
}

/// Parse `a=1&b=2` (no percent-decoding; our parameters are numbers).
pub fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v)
}

/// Where and how to push (OTLP/HTTP JSON or CloudEvents).
#[derive(Debug, Default, Clone)]
pub struct PushOptions {
    /// `http://` or `https://` URL, usually ending in `/v1/metrics`.
    pub endpoint: String,
    /// Extra request headers, e.g. an API key for a hosted backend.
    pub headers: Vec<(String, String)>,
    /// PEM bundle of CAs to trust instead of the built-in web PKI roots.
    pub ca_cert: Option<PathBuf>,
    /// PEM client certificate chain and key, for mutual TLS.
    pub client_cert: Option<(PathBuf, PathBuf)>,
    pub timeout: Duration,
    /// Offer only X25519MLKEM768 key exchange; see [`crate::tls::provider`].
    pub pq_only: bool,
}

/// Parse `k=v,k2=v2`, the format of `OTEL_EXPORTER_OTLP_HEADERS`. Values may
/// be percent-encoded per the OpenTelemetry spec.
pub fn parse_headers(s: &str) -> anyhow::Result<Vec<(String, String)>> {
    s.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p
                .split_once('=')
                .with_context(|| format!("header {p:?} is not key=value"))?;
            Ok((k.trim().to_string(), percent_decode(v.trim())))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// POST `body` as `application/json`; see [`post`].
pub fn post_json(opts: &PushOptions, body: &str) -> anyhow::Result<u16> {
    post(opts, "application/json", body)
}

/// A client with the TLS settings in `opts` (`opts.endpoint` is ignored).
fn agent(opts: &PushOptions, url: &str) -> anyhow::Result<ureq::Agent> {
    use ureq::tls::{parse_pem, ClientCert, PemItem, RootCerts, TlsConfig};

    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("{url}: URL must start with http:// or https://");
    }
    let mut tls = TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(crate::tls::provider(opts.pq_only)));
    if let Some(path) = &opts.ca_cert {
        let pem = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let certs = parse_pem(&pem)
            .filter_map(|item| match item {
                Ok(PemItem::Certificate(c)) => Some(Ok(c)),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| format!("parsing {}", path.display()))?;
        if certs.is_empty() {
            bail!("no certificates in {}", path.display());
        }
        tls = tls.root_certs(RootCerts::new_with_certs(&certs));
    }
    if let Some((cert_path, key_path)) = &opts.client_cert {
        let cert_pem =
            std::fs::read(cert_path).with_context(|| format!("reading {}", cert_path.display()))?;
        let key_pem =
            std::fs::read(key_path).with_context(|| format!("reading {}", key_path.display()))?;
        let mut chain = Vec::new();
        for item in parse_pem(&cert_pem) {
            if let PemItem::Certificate(c) =
                item.with_context(|| format!("parsing {}", cert_path.display()))?
            {
                chain.push(c);
            }
        }
        let key = ureq::tls::PrivateKey::from_pem(&key_pem)
            .with_context(|| format!("parsing {}", key_path.display()))?;
        tls = tls.client_cert(Some(ClientCert::new_with_certs(&chain, key)));
    }
    Ok(ureq::Agent::config_builder()
        .tls_config(tls.build())
        .timeout_global(Some(opts.timeout))
        .http_status_as_error(false)
        .build()
        .into())
}

/// POST `body` with the given content type. Returns the status code; errors
/// on anything other than 2xx. Honors `HTTPS_PROXY`/`HTTP_PROXY`/`NO_PROXY`.
pub fn post(opts: &PushOptions, content_type: &str, body: &str) -> anyhow::Result<u16> {
    let url = &opts.endpoint;
    let agent = agent(opts, url)?;
    let mut req = agent.post(url).header("Content-Type", content_type);
    for (k, v) in &opts.headers {
        req = req.header(k, v);
    }
    let mut resp = req
        .send(body)
        .with_context(|| format!("posting to {url}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        bail!("{url} answered {status}: {}", text.trim());
    }
    Ok(status)
}

/// GET `url` with the TLS settings and headers in `opts` and return the
/// body. Errors on anything other than 2xx.
pub fn get(opts: &PushOptions, url: &str) -> anyhow::Result<String> {
    let agent = agent(opts, url)?;
    let mut req = agent.get(url);
    for (k, v) in &opts.headers {
        req = req.header(k, v);
    }
    let mut resp = req.call().with_context(|| format!("fetching {url}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .with_config()
        .limit(512 * 1024 * 1024)
        .read_to_string()
        .with_context(|| format!("reading {url}"))?;
    if !(200..300).contains(&status) {
        bail!("{url} answered {status}: {}", text.trim());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpStream, thread};

    #[test]
    fn serves_metrics_and_posts_json() {
        // Serve on an ephemeral port in the background.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        drop(l);
        let a = addr.clone();
        thread::spawn(move || serve(&a, None, || Ok("mvmeter_up 1\n".into())));
        thread::sleep(Duration::from_millis(100));

        let mut s = TcpStream::connect(&addr).unwrap();
        write!(s, "GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"));
        assert!(resp.ends_with("mvmeter_up 1\n"));

        // A server that accepts any POST, for the client side.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let paddr = l.local_addr().unwrap();
        thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let req = String::from_utf8_lossy(&buf).to_lowercase();
            assert!(req.starts_with("post /v1/metrics http/1.1"));
            assert!(req.contains("x-api-key: k"));
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
        });
        let opts = PushOptions {
            endpoint: format!("http://{paddr}/v1/metrics"),
            headers: vec![("x-api-key".into(), "k".into())],
            timeout: Duration::from_secs(5),
            ..Default::default()
        };
        assert_eq!(post_json(&opts, "{}").unwrap(), 200);
        let bad = PushOptions {
            endpoint: "ftp://x".into(),
            ..opts
        };
        assert!(post_json(&bad, "{}").is_err());
    }

    #[test]
    fn a_slow_client_or_scrape_does_not_block_health_checks() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        drop(l);
        let a = addr.clone();
        thread::spawn(move || {
            serve(&a, None, || {
                thread::sleep(Duration::from_secs(3));
                Ok(String::new())
            })
        });
        thread::sleep(Duration::from_millis(100));
        // One client never finishes its request, one waits for a scrape.
        let mut stuck = TcpStream::connect(&addr).unwrap();
        stuck.write_all(b"GET /metr").unwrap();
        let mut scrape = TcpStream::connect(&addr).unwrap();
        scrape.write_all(b"GET /metrics HTTP/1.1\r\n\r\n").unwrap();
        thread::sleep(Duration::from_millis(100));
        let t = Instant::now();
        let mut s = TcpStream::connect(&addr).unwrap();
        s.write_all(b"GET /healthz HTTP/1.1\r\n\r\n").unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.ends_with("ok\n"));
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn oversized_headers_are_refused() {
        let ok = b"GET /x?y HTTP/1.1\r\nhost: h:1\r\n\r\n";
        assert_eq!(
            read_request(&mut &ok[..]).unwrap(),
            Some(Request {
                path: "/x".into(),
                query: "y".into(),
                host: Some("h:1".into()),
            })
        );
        assert_eq!(read_request(&mut &b""[..]).unwrap(), None);
        let big = format!("GET / HTTP/1.1\r\n{}", "A: b\r\n".repeat(10_000));
        assert!(read_request(&mut big.as_bytes()).is_err());
    }

    #[test]
    fn parses_otel_headers() {
        assert_eq!(
            parse_headers("api-key=abc%3D%3D, x-team = infra").unwrap(),
            vec![
                ("api-key".to_string(), "abc==".to_string()),
                ("x-team".to_string(), "infra".to_string())
            ]
        );
        assert!(parse_headers("novalue").is_err());
    }
}
