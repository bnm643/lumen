// SPDX-License-Identifier: Apache-2.0

//! Small HTTP/1.1 client for local OpenAI-compatible servers.
//!
//! Only `http://` is supported. Redirects are not followed, so a bearer token
//! cannot be sent on to another host. Credentials in the URL are rejected.

use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpUrl {
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_http_url(url: &str) -> Result<HttpUrl, String> {
    let Some(rest) = url.strip_prefix("http://") else {
        return Err("only http:// endpoints are supported".into());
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
    let (host, port) = split_host_port(authority)?;
    if host.is_empty() {
        return Err("endpoint host is empty".into());
    }
    Ok(HttpUrl { host, port, path })
}

fn split_host_port(authority: &str) -> Result<(String, u16), String> {
    if let Some(host) = authority.strip_prefix('[') {
        let Some((host, after)) = host.split_once(']') else {
            return Err("bad endpoint host".into());
        };
        let port = if let Some(port) = after.strip_prefix(':') {
            parse_port(port)?
        } else if after.is_empty() {
            80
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
    Ok((authority.to_string(), 80))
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
    Ok(format!("http://{}:{}", bracket_host(&url.host), url.port))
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
                "http://{}:{}{path}",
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
    let mut stream = TcpStream::connect((parsed.host.as_str(), parsed.port))
        .await
        .map_err(|_| format!("could not connect to {}", safe_target(url)))?;
    let host_header = if parsed.port == 80 {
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
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|err| err.to_string())?;
        stream
            .write_all(body)
            .await
            .map_err(|err| err.to_string())?;
    } else {
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|err| err.to_string())?;
    }
    stream.flush().await.map_err(|err| err.to_string())?;

    let mut reader = BufReader::new(stream);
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

async fn read_exact_len(
    reader: &mut BufReader<TcpStream>,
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
    reader: &mut BufReader<TcpStream>,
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
    }
}
