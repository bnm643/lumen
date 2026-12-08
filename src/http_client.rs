// SPDX-License-Identifier: Apache-2.0

//! Small HTTP/1.1 client for OpenAI-compatible servers.
//!
//! `http://` and `https://` are supported. Redirects are not followed, so a
//! bearer token cannot be sent on to another host. Credentials in the URL
//! are rejected. TLS uses the public web PKI and does not send a client cert.

use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_http_url(url: &str) -> Result<HttpUrl, String> {
    let (https, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err("only http:// and https:// endpoints are supported".into());
    };
    if rest.is_empty() {
        return Err("endpoint URL is empty".into());
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".into()),
    };
    if authority.contains('@') {
        return Err(
            "remove credentials from the endpoint URL and set api_key_env to an environment variable name"
                .into(),
        );
    }
    let (host, port) = split_host_port(authority, if https { 443 } else { 80 })?;
    if host.is_empty() {
        return Err("endpoint host is empty".into());
    }
    Ok(HttpUrl {
        https,
        host,
        port,
        path,
    })
}

fn split_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    if let Some(host) = authority.strip_prefix('[') {
        let Some((host, after)) = host.split_once(']') else {
            return Err("bad endpoint host".into());
        };
        let port = if let Some(port) = after.strip_prefix(':') {
            parse_port(port)?
        } else if after.is_empty() {
            default_port
        } else {
            return Err("bad endpoint host".into());
        };
        return Ok((host.to_string(), port));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err("endpoint host is empty".into());
        }
        return Ok((host.to_string(), parse_port(port)?));
    }
    Ok((authority.to_string(), default_port))
}

fn parse_port(port: &str) -> Result<u16, String> {
    port.parse::<u16>()
        .map_err(|_| "endpoint port is not a number".into())
}

pub fn join_url(base: &str, rel: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        rel.trim_start_matches('/')
    )
}

pub fn origin(base: &str) -> Result<String, String> {
    let url = parse_http_url(base)?;
    Ok(format!(
        "{}://{}:{}",
        if url.https { "https" } else { "http" },
        bracket_host(&url.host),
        url.port
    ))
}

pub fn safe_target(url: &str) -> String {
    match parse_http_url(url) {
        Ok(parsed) => {
            let path = parsed
                .path
                .split('?')
                .next()
                .unwrap_or(parsed.path.as_str());
            format!(
                "{}://{}:{}{path}",
                if parsed.https { "https" } else { "http" },
                bracket_host(&parsed.host),
                parsed.port
            )
        }
        Err(_) => "endpoint".into(),
    }
}

fn bracket_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

pub struct ResponseHead {
    pub status: u16,
}

pub async fn get_text(
    url: &str,
    bearer: Option<&str>,
    timeout: Duration,
) -> Result<String, String> {
    let mut buf = Vec::new();
    exchange(url, "GET", bearer, None, timeout, |chunk| {
        if buf.len() + chunk.len() > 2_000_000 {
            return Err("response is too large".into());
        }
        buf.extend_from_slice(chunk);
        Ok(())
    })
    .await?;
    String::from_utf8(buf).map_err(|_| "response was not text".into())
}

pub async fn exchange(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    body: Option<&[u8]>,
    timeout: Duration,
    mut on_body: impl FnMut(&[u8]) -> Result<(), String> + Send,
) -> Result<ResponseHead, String> {
    let work = exchange_inner(url, method, bearer, body, &mut on_body);
    match tokio::time::timeout(timeout, work).await {
        Ok(result) => result,
        Err(_) => Err(format!("timed out talking to {}", safe_target(url))),
    }
}

async fn exchange_inner(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    body: Option<&[u8]>,
    on_body: &mut (dyn FnMut(&[u8]) -> Result<(), String> + Send),
) -> Result<ResponseHead, String> {
    let parsed = parse_http_url(url)?;
    let mut reader = connect_reader(&parsed, url).await?;
    let default_port = if parsed.https { 443 } else { 80 };
    let host_header = if parsed.port == default_port {
        bracket_host(&parsed.host)
    } else {
        format!("{}:{}", bracket_host(&parsed.host), parsed.port)
    };
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: application/json, text/event-stream, */*\r\n",
        path = parsed.path,
    );
    if let Some(token) = bearer {
        if token.is_empty() || token.bytes().any(|byte| byte == b'\n' || byte == b'\r') {
            return Err("refusing to send an empty or multiline credential".into());
        }
        req.push_str("Authorization: Bearer ");
        req.push_str(token);
        req.push_str("\r\n");
    }
    if let Some(body) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        reader
            .write_all(req.as_bytes())
            .await
            .map_err(|err| err.to_string())?;
        reader
            .write_all(body)
            .await
            .map_err(|err| err.to_string())?;
    } else {
        req.push_str("\r\n");
        reader
            .write_all(req.as_bytes())
            .await
            .map_err(|err| err.to_string())?;
    }
    reader.flush().await.map_err(|err| err.to_string())?;
    let mut status_line = String::new();
    if reader
        .read_line(&mut status_line)
        .await
        .map_err(|err| err.to_string())?
        == 0
    {
        return Err(format!("empty response from {}", safe_target(url)));
    }
    let status = parse_status(&status_line)?;
    if (300..400).contains(&status) {
        return Err(format!(
            "{} returned a redirect, which is not followed",
            safe_target(url)
        ));
    }

    let mut content_length = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        if reader
            .read_line(&mut line)
            .await
            .map_err(|err| err.to_string())?
            == 0
        {
            return Err("connection closed before the response body".into());
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse().ok();
        } else if let Some(value) = lower.strip_prefix("transfer-encoding:") {
            if value.contains("chunked") {
                chunked = true;
            }
        }
    }

    let mut sink = |_: &[u8]| Ok(());
    let consumer: &mut (dyn FnMut(&[u8]) -> Result<(), String> + Send) =
        if status >= 400 { &mut sink } else { on_body };
    if chunked {
        read_chunked(&mut reader, consumer).await?;
    } else if let Some(len) = content_length {
        read_exact_len(&mut reader, len, consumer).await?;
    } else {
        let mut buf = vec![0u8; 8192];
        loop {
            let n = reader.read(&mut buf).await.map_err(|err| err.to_string())?;
            if n == 0 {
                break;
            }
            consumer(&buf[..n])?;
        }
    }
    if status >= 400 {
        return Err(format!("{} returned HTTP {status}", safe_target(url)));
    }
    Ok(ResponseHead { status })
}

fn parse_status(line: &str) -> Result<u16, String> {
    let mut parts = line.split_whitespace();
    let _version = parts.next();
    parts
        .next()
        .ok_or_else(|| "bad status line".to_string())?
        .parse::<u16>()
        .map_err(|_| "bad status code".into())
}

enum Io {
    Plain(TcpStream),
    Tls(tokio_rustls::client::TlsStream<TcpStream>),
}

impl AsyncRead for Io {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Io::Plain(stream) => std::pin::Pin::new(stream).poll_read(cx, buf),
            Io::Tls(stream) => std::pin::Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for Io {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Io::Plain(stream) => std::pin::Pin::new(stream).poll_write(cx, buf),
            Io::Tls(stream) => std::pin::Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Io::Plain(stream) => std::pin::Pin::new(stream).poll_flush(cx),
            Io::Tls(stream) => std::pin::Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Io::Plain(stream) => std::pin::Pin::new(stream).poll_shutdown(cx),
            Io::Tls(stream) => std::pin::Pin::new(stream).poll_shutdown(cx),
        }
    }
}

async fn connect_reader(parsed: &HttpUrl, url: &str) -> Result<BufReader<Io>, String> {
    let tcp = TcpStream::connect((parsed.host.as_str(), parsed.port))
        .await
        .map_err(|_| format!("could not connect to {}", safe_target(url)))?;
    if !parsed.https {
        return Ok(BufReader::new(Io::Plain(tcp)));
    }
    let name = rustls::pki_types::ServerName::try_from(parsed.host.clone())
        .map_err(|_| "tls name is not valid".to_string())?;
    let tls = tls_connector()?
        .connect(name, tcp)
        .await
        .map_err(|_| format!("tls handshake failed for {}", safe_target(url)))?;
    Ok(BufReader::new(Io::Tls(tls)))
}

fn tls_connector() -> Result<tokio_rustls::TlsConnector, String> {
    static CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    });
    Ok(tokio_rustls::TlsConnector::from(Arc::clone(config)))
}

async fn read_exact_len(
    reader: &mut (dyn AsyncBufRead + Unpin + Send),
    mut remaining: usize,
    on_body: &mut (dyn FnMut(&[u8]) -> Result<(), String> + Send),
) -> Result<(), String> {
    let mut buf = vec![0u8; 8192];
    while remaining > 0 {
        let want = remaining.min(buf.len());
        reader
            .read_exact(&mut buf[..want])
            .await
            .map_err(|_| "truncated response body".to_string())?;
        on_body(&buf[..want])?;
        remaining -= want;
    }
    Ok(())
}

async fn read_chunked(
    reader: &mut (dyn AsyncBufRead + Unpin + Send),
    on_body: &mut (dyn FnMut(&[u8]) -> Result<(), String> + Send),
) -> Result<(), String> {
    loop {
        let mut line = String::new();
        if reader
            .read_line(&mut line)
            .await
            .map_err(|err| err.to_string())?
            == 0
        {
            return Err("truncated chunked body".into());
        }
        let size_hex = line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| "bad chunk size".to_string())?;
        if size == 0 {
            loop {
                let mut trailer = String::new();
                let n = reader
                    .read_line(&mut trailer)
                    .await
                    .map_err(|err| err.to_string())?;
                if n == 0 || trailer.trim().is_empty() {
                    break;
                }
            }
            return Ok(());
        }
        if size > 8_000_000 {
            return Err("response chunk is too large".into());
        }
        let mut buf = vec![0u8; size];
        reader
            .read_exact(&mut buf)
            .await
            .map_err(|_| "truncated chunk".to_string())?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .await
            .map_err(|_| "truncated chunk".to_string())?;
        on_body(&buf)?;
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_http_url, safe_target};

    #[test]
    fn rejects_credentials_without_echoing_them() {
        let err = parse_http_url("http://user:supersecret@127.0.0.1:8080/v1").unwrap_err();
        assert!(!err.contains("supersecret"));
        assert!(!err.contains("user"));
    }

    #[test]
    fn parses_loopback_and_hides_query() {
        let url = parse_http_url("http://127.0.0.1:8080/v1/models?token=secret").unwrap();
        assert_eq!(url.host, "127.0.0.1");
        assert_eq!(url.port, 8080);
        assert_eq!(
            safe_target("http://127.0.0.1:8080/v1/models?token=secret"),
            "http://127.0.0.1:8080/v1/models"
        );
        assert!(!url.https);
    }

    #[test]
    fn parses_https_without_keeping_a_query_secret() {
        let url = parse_http_url("https://api.example/v1").unwrap();
        assert!(url.https);
        assert_eq!(url.host, "api.example");
        assert_eq!(url.port, 443);
        assert_eq!(
            safe_target("https://api.example/v1/models?token=secret"),
            "https://api.example:443/v1/models"
        );
        let err = parse_http_url("https://user:supersecret@api.example/v1").unwrap_err();
        assert!(!err.contains("supersecret"));
    }
}
