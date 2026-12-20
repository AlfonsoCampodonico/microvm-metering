//! Just enough HTTP/1.1 for a `/metrics` endpoint and an OTLP push, with no
//! dependencies. Plain HTTP only: put TLS in a sidecar or collector.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    time::Duration,
};

use anyhow::{bail, Context};

/// Serve `GET /metrics` on `listen` forever, calling `render` per scrape.
/// Requests are handled one at a time, which is plenty for a scraper.
pub fn serve(listen: &str, render: impl Fn() -> anyhow::Result<String>) -> anyhow::Result<()> {
    let listener = TcpListener::bind(listen).with_context(|| format!("binding {listen}"))?;
    eprintln!("mvmeter: serving metrics on http://{listen}/metrics");
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let path = match read_request_path(&stream) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let (status, ctype, body) = match path.as_str() {
            "/metrics" => match render() {
                Ok(b) => ("200 OK", "text/plain; version=0.0.4; charset=utf-8", b),
                Err(e) => {
                    eprintln!("mvmeter: scrape failed: {e:#}");
                    (
                        "500 Internal Server Error",
                        "text/plain",
                        format!("{e:#}\n"),
                    )
                }
            },
            "/healthz" => ("200 OK", "text/plain", "ok\n".into()),
            _ => ("404 Not Found", "text/plain", "try /metrics\n".into()),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
    Ok(())
}

/// Read the request line and headers; return the path without query string.
fn read_request_path(stream: &TcpStream) -> anyhow::Result<String> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    // Drain headers so the client sees a clean close.
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
    }
    Ok(path.split('?').next().unwrap_or("/").to_string())
}

/// POST `body` as JSON to an `http://host[:port][/path]` URL. Returns the
/// status code; errors on anything other than 2xx.
pub fn post_json(url: &str, body: &str) -> anyhow::Result<u16> {
    let rest = match url.strip_prefix("http://") {
        Some(r) => r,
        None if url.starts_with("https://") => {
            bail!("https is not supported; push to a local collector over http")
        }
        None => bail!("endpoint must start with http://"),
    };
    let (hostport, path) = match rest.find('/') {
        Some(n) => (&rest[..n], &rest[n..]),
        None => (rest, "/"),
    };
    let addr = if hostport.contains(':') {
        hostport.to_string()
    } else {
        format!("{hostport}:80")
    };
    let sock = addr
        .to_socket_addrs()
        .with_context(|| format!("resolving {addr}"))?
        .next()
        .with_context(|| format!("no address for {addr}"))?;
    let mut stream = TcpStream::connect_timeout(&sock, Duration::from_secs(10))
        .with_context(|| format!("connecting to {addr}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut resp = String::new();
    stream.read_to_string(&mut resp)?;
    let status: u16 = resp
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("malformed HTTP response")?;
    if !(200..300).contains(&status) {
        let body = resp.split("\r\n\r\n").nth(1).unwrap_or("").trim();
        bail!("collector answered {status}: {body}");
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn serves_metrics_and_posts_json() {
        // Serve on an ephemeral port in the background.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        drop(l);
        let a = addr.clone();
        thread::spawn(move || serve(&a, || Ok("mvmeter_up 1\n".into())));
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
            let req = String::from_utf8_lossy(&buf);
            assert!(req.starts_with("POST /v1/metrics HTTP/1.1"));
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
        });
        let code = post_json(&format!("http://{paddr}/v1/metrics"), "{}").unwrap();
        assert_eq!(code, 200);
        assert!(post_json("https://x/v1/metrics", "{}").is_err());
    }
}
