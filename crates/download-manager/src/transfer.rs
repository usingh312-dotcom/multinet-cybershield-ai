use crate::errors::{DownloadError, DownloadResult};
use crate::probe::parse_content_range_header;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_LENGTH, CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE, RETRY_AFTER};
use reqwest::{Client, StatusCode, Url};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Clone)]
pub struct SegmentTransferRequest {
    pub url: String,
    pub resume_offset: u64,
    pub end_byte: Option<u64>,
    pub range_supported: bool,
    pub expected_etag: Option<String>,
    pub expected_last_modified: Option<String>,
    pub workload_hint_bytes: u64,
    pub interface_index: Option<u32>,
    pub proxy_addr: Option<SocketAddr>,
    pub connect_timeout: Duration,
    pub stall_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct SegmentResponseHeaders {
    pub status: u16,
    pub content_length: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// Abstract chunk stream across both `reqwest` HTTPS proxy and HTTP-over-CONNECT.
pub enum ChunkStream {
    Reqwest(reqwest::Response),
    HttpConnect(HttpConnectBodyStream),
}

pub struct HttpConnectBodyStream {
    stream: TcpStream,
    buffered: Vec<u8>,
    cursor: usize,
    chunked: bool,
    remaining_in_chunk: usize,
    chunk_done: bool,
    content_length: Option<u64>,
    bytes_read: u64,
    chunk_line_buf: Vec<u8>,
}

impl HttpConnectBodyStream {
    pub async fn next_chunk(&mut self, timeout: Duration) -> DownloadResult<Option<Vec<u8>>> {
        if self.chunked {
            self.next_chunked_piece(timeout).await
        } else {
            if let Some(total) = self.content_length {
                if self.bytes_read >= total {
                    return Ok(None);
                }
            }
            let data = if self.cursor < self.buffered.len() {
                let slice = self.buffered[self.cursor..].to_vec();
                self.cursor = self.buffered.len();
                slice
            } else {
                let mut buf = vec![0u8; 64 * 1024];
                let n = tokio::time::timeout(timeout, self.stream.read(&mut buf))
                    .await
                    .map_err(|_| DownloadError::Network("segment read stalled (timeout)".into()))?
                    .map_err(|e| DownloadError::Network(format!("stream read error: {e}")))?;
                if n == 0 {
                    return Ok(None);
                }
                buf.truncate(n);
                buf
            };

            let cap = if let Some(total) = self.content_length {
                let rem = (total - self.bytes_read) as usize;
                data.len().min(rem)
            } else {
                data.len()
            };
            self.bytes_read = self.bytes_read.saturating_add(cap as u64);
            Ok(Some(data[..cap].to_vec()))
        }
    }

    async fn read_raw_byte(&mut self, timeout: Duration) -> DownloadResult<Option<u8>> {
        if self.cursor < self.buffered.len() {
            let b = self.buffered[self.cursor];
            self.cursor += 1;
            return Ok(Some(b));
        }
        let mut buf = [0u8; 8192];
        let n = tokio::time::timeout(timeout, self.stream.read(&mut buf))
            .await
            .map_err(|_| DownloadError::Network("chunked read timed out".into()))?
            .map_err(|e| DownloadError::Network(format!("chunked read error: {e}")))?;
        if n == 0 {
            return Ok(None);
        }
        self.buffered.clear();
        self.buffered.extend_from_slice(&buf[1..n]);
        self.cursor = 0;
        Ok(Some(buf[0]))
    }

    async fn read_crlf_line(&mut self, timeout: Duration) -> DownloadResult<Option<String>> {
        self.chunk_line_buf.clear();
        loop {
            let Some(b) = self.read_raw_byte(timeout).await? else {
                return Ok(None);
            };
            self.chunk_line_buf.push(b);
            if self.chunk_line_buf.len() >= 2
                && &self.chunk_line_buf[self.chunk_line_buf.len() - 2..] == b"\r\n"
            {
                let line = String::from_utf8_lossy(
                    &self.chunk_line_buf[..self.chunk_line_buf.len() - 2],
                )
                .into_owned();
                return Ok(Some(line));
            }
            if self.chunk_line_buf.len() > 8192 {
                return Err(DownloadError::Network("chunk header line too long".into()));
            }
        }
    }

    async fn next_chunked_piece(&mut self, timeout: Duration) -> DownloadResult<Option<Vec<u8>>> {
        if self.chunk_done {
            return Ok(None);
        }
        if self.remaining_in_chunk == 0 {
            loop {
                let Some(line) = self.read_crlf_line(timeout).await? else {
                    self.chunk_done = true;
                    return Ok(None);
                };
                if line.is_empty() {
                    continue;
                }
                let size_hex = line.split(';').next().unwrap_or("").trim();
                let chunk_sz = usize::from_str_radix(size_hex, 16)
                    .map_err(|_| DownloadError::Network(format!("invalid HTTP chunk size `{line}`")))?;
                if chunk_sz == 0 {
                    // Consume trailing CRLF cleanly
                    let _ = self.read_crlf_line(timeout).await;
                    self.chunk_done = true;
                    return Ok(None);
                }
                self.remaining_in_chunk = chunk_sz;
                break;
            }
        }

        let want = self.remaining_in_chunk.min(64 * 1024);
        let mut out = if self.cursor < self.buffered.len() {
            let avail = (self.buffered.len() - self.cursor).min(want);
            let slice = self.buffered[self.cursor..self.cursor + avail].to_vec();
            self.cursor += avail;
            slice
        } else {
            let mut buf = vec![0u8; want];
            let n = tokio::time::timeout(timeout, self.stream.read(&mut buf))
                .await
                .map_err(|_| DownloadError::Network("chunk body read timed out".into()))?
                .map_err(|e| DownloadError::Network(format!("chunk body read error: {e}")))?;
            if n == 0 {
                return Err(DownloadError::Network("unexpected EOF in HTTP chunk".into()));
            }
            buf.truncate(n);
            buf
        };

        if out.is_empty() {
            return Ok(None);
        }

        self.remaining_in_chunk -= out.len();
        if self.remaining_in_chunk == 0 {
            // Drain terminating CRLF after chunk payload
            let _ = self.read_crlf_line(timeout).await?;
        }
        Ok(Some(std::mem::take(&mut out)))
    }
}

impl ChunkStream {
    pub async fn next_chunk(&mut self, stall_timeout: Duration) -> DownloadResult<Option<Vec<u8>>> {
        match self {
            Self::Reqwest(resp) => {
                let next = tokio::time::timeout(stall_timeout, resp.chunk())
                    .await
                    .map_err(|_| DownloadError::Network("segment read stalled (timeout)".into()))?
                    .map_err(|e| DownloadError::Network(format!("chunk stream error: {e}")))?;
                Ok(next.map(|b| b.to_vec()))
            }
            Self::HttpConnect(inner) => inner.next_chunk(stall_timeout).await,
        }
    }
}

/// Opens a segment download stream, validating HTTP status, `Content-Range`,
/// `ETag`, `Last-Modified`, and forwarding `X-Multinet-Bulk: 1`, `X-Workload-Bytes`,
/// and `X-Interface-Index` through `LocalProxyServer`.
pub async fn open_segment_stream(
    req: &SegmentTransferRequest,
) -> DownloadResult<(SegmentResponseHeaders, ChunkStream, Option<Duration>)> {
    let url = Url::parse(&req.url)
        .map_err(|e| DownloadError::InvalidUrl(format!("invalid segment URL: {e}")))?;

    if url.scheme() == "http" {
        if let Some(proxy_addr) = req.proxy_addr {
            return open_http_via_connect_proxy(&url, proxy_addr, req).await;
        }
    }

    open_via_reqwest(&url, req).await
}

async fn open_via_reqwest(
    url: &Url,
    req: &SegmentTransferRequest,
) -> DownloadResult<(SegmentResponseHeaders, ChunkStream, Option<Duration>)> {
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(req.connect_timeout)
        .user_agent("MultiNet-DownloadManager/0.1");

    if url.scheme() == "https" {
        if let Some(proxy_addr) = req.proxy_addr {
            let mut proxy_headers = HeaderMap::new();
            proxy_headers.insert("x-multinet-bulk", HeaderValue::from_static("1"));
            if req.workload_hint_bytes > 0 {
                if let Ok(v) = HeaderValue::from_str(&req.workload_hint_bytes.to_string()) {
                    proxy_headers.insert("x-workload-bytes", v);
                }
            }
            if let Some(idx) = req.interface_index {
                if let Ok(v) = HeaderValue::from_str(&idx.to_string()) {
                    proxy_headers.insert("x-interface-index", v);
                }
            }
            let proxy = reqwest::Proxy::https(format!("http://{proxy_addr}"))
                .map_err(|e| DownloadError::Network(format!("proxy configuration failed: {e}")))?
                .headers(proxy_headers);
            builder = builder.proxy(proxy);
        }
    }

    let client = builder
        .build()
        .map_err(|e| DownloadError::Network(format!("client build failed: {e}")))?;

    let mut request = client.get(url.clone());
    if req.range_supported {
        if let Some(end) = req.end_byte {
            request = request.header(RANGE, format!("bytes={}-{end}", req.resume_offset));
        }
    }

    let resp = request
        .send()
        .await
        .map_err(|e| DownloadError::Network(format!("HTTP request failed: {e}")))?;

    let status = resp.status();
    let retry_after = parse_retry_after(resp.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()));
    if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
        return Err(DownloadError::UpstreamHttp {
            status: status.as_u16(),
            message: format!("upstream returned HTTP {}", status.as_u16()),
        });
    }

    let hdrs = resp.headers();
    let etag = header_opt(hdrs, ETAG);
    let last_modified = header_opt(hdrs, LAST_MODIFIED);
    let content_range = header_opt(hdrs, CONTENT_RANGE);
    let content_length = header_opt(hdrs, CONTENT_LENGTH).and_then(|s| s.parse::<u64>().ok());

    validate_segment_headers(
        req,
        status.as_u16(),
        content_range.as_deref(),
        etag.as_deref(),
        last_modified.as_deref(),
    )?;

    Ok((
        SegmentResponseHeaders {
            status: status.as_u16(),
            content_length,
            etag,
            last_modified,
        },
        ChunkStream::Reqwest(resp),
        retry_after,
    ))
}

async fn open_http_via_connect_proxy(
    url: &Url,
    proxy_addr: SocketAddr,
    req: &SegmentTransferRequest,
) -> DownloadResult<(SegmentResponseHeaders, ChunkStream, Option<Duration>)> {
    let host = url
        .host_str()
        .ok_or_else(|| DownloadError::InvalidUrl("URL missing host".into()))?;
    let port = url.port_or_known_default().unwrap_or(80);
    let target_dest = format!("{host}:{port}");

    let mut stream = tokio::time::timeout(req.connect_timeout, TcpStream::connect(proxy_addr))
        .await
        .map_err(|_| DownloadError::Network("proxy connect timed out".into()))?
        .map_err(|e| DownloadError::Network(format!("proxy connect failed: {e}")))?;
    let _ = stream.set_nodelay(true);

    let mut connect_req = format!(
        "CONNECT {target_dest} HTTP/1.1\r\nHost: {target_dest}\r\nX-Multinet-Bulk: 1\r\n"
    );
    if req.workload_hint_bytes > 0 {
        connect_req.push_str(&format!("X-Workload-Bytes: {}\r\n", req.workload_hint_bytes));
    }
    if let Some(if_idx) = req.interface_index {
        connect_req.push_str(&format!("X-Interface-Index: {if_idx}\r\n"));
    }
    connect_req.push_str("\r\n");

    stream
        .write_all(connect_req.as_bytes())
        .await
        .map_err(|e| DownloadError::Network(format!("CONNECT write failed: {e}")))?;

    let (connect_head, _) = read_http_header_block(&mut stream, req.connect_timeout).await?;
    let connect_status = parse_status_code(&connect_head)?;
    if connect_status != 200 {
        return Err(DownloadError::Network(format!(
            "LocalProxyServer CONNECT rejected with HTTP {connect_status}"
        )));
    }

    let path_and_query = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };
    let host_hdr = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };

    let mut http_req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: MultiNet-DownloadManager/0.1\r\nConnection: close\r\n"
    );
    if req.range_supported {
        if let Some(end) = req.end_byte {
            http_req.push_str(&format!("Range: bytes={}-{end}\r\n", req.resume_offset));
        }
    }
    http_req.push_str("\r\n");

    stream
        .write_all(http_req.as_bytes())
        .await
        .map_err(|e| DownloadError::Network(format!("HTTP GET write failed: {e}")))?;

    let (resp_head, leftover) = read_http_header_block(&mut stream, req.stall_timeout).await?;
    let status = parse_status_code(&resp_head)?;

    let mut content_length: Option<u64> = None;
    let mut content_range: Option<String> = None;
    let mut etag: Option<String> = None;
    let mut last_modified: Option<String> = None;
    let mut retry_after: Option<Duration> = None;
    let mut chunked = false;

    for line in resp_head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match kl.as_str() {
                "content-length" => content_length = val.parse::<u64>().ok(),
                "content-range" => content_range = Some(val.to_string()),
                "etag" => etag = Some(val.to_string()),
                "last-modified" => last_modified = Some(val.to_string()),
                "retry-after" => retry_after = parse_retry_after(Some(val)),
                "transfer-encoding" if val.to_ascii_lowercase().contains("chunked") => {
                    chunked = true;
                }
                _ => {}
            }
        }
    }

    if !(200..300).contains(&status) {
        return Err(DownloadError::UpstreamHttp {
            status,
            message: format!("upstream returned HTTP {status}"),
        });
    }

    validate_segment_headers(
        req,
        status,
        content_range.as_deref(),
        etag.as_deref(),
        last_modified.as_deref(),
    )?;

    Ok((
        SegmentResponseHeaders {
            status,
            content_length,
            etag,
            last_modified,
        },
        ChunkStream::HttpConnect(HttpConnectBodyStream {
            stream,
            buffered: leftover,
            cursor: 0,
            chunked,
            remaining_in_chunk: 0,
            chunk_done: false,
            content_length,
            bytes_read: 0,
            chunk_line_buf: Vec::new(),
        }),
        retry_after,
    ))
}

fn validate_segment_headers(
    req: &SegmentTransferRequest,
    status: u16,
    content_range: Option<&str>,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> DownloadResult<()> {
    if let (Some(expected), Some(actual)) = (&req.expected_etag, etag) {
        if expected != actual {
            return Err(DownloadError::ServerFileModified);
        }
    }
    if req.expected_etag.is_none() {
        if let (Some(expected), Some(actual)) = (&req.expected_last_modified, last_modified) {
            if expected != actual {
                return Err(DownloadError::ServerFileModified);
            }
        }
    }

    if req.range_supported && req.end_byte.is_some() {
        if status != 206 {
            return Err(DownloadError::UnsupportedRange(format!(
                "expected HTTP 206 Partial Content for range request, got HTTP {status}"
            )));
        }
        let cr = content_range.ok_or_else(|| {
            DownloadError::UnsupportedRange("HTTP 206 missing Content-Range header".into())
        })?;
        let (start, _end, _total) = parse_content_range_header(cr).ok_or_else(|| {
            DownloadError::UnsupportedRange(format!("invalid Content-Range `{cr}`"))
        })?;
        if start != req.resume_offset {
            return Err(DownloadError::UnsupportedRange(format!(
                "Content-Range start {start} did not match requested offset {}",
                req.resume_offset
            )));
        }
    }

    Ok(())
}

async fn read_http_header_block(
    stream: &mut TcpStream,
    timeout: Duration,
) -> DownloadResult<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    loop {
        let n = tokio::time::timeout(timeout, stream.read(&mut tmp))
            .await
            .map_err(|_| DownloadError::Network("HTTP response header read timed out".into()))?
            .map_err(|e| DownloadError::Network(format!("HTTP header read error: {e}")))?;
        if n == 0 {
            return Err(DownloadError::Network(
                "unexpected EOF while reading HTTP response headers".into(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let rest = buf[pos + 4..].to_vec();
            return Ok((head, rest));
        }
        if buf.len() > 32 * 1024 {
            return Err(DownloadError::Network("HTTP headers exceeded 32 KiB".into()));
        }
    }
}

fn parse_status_code(head: &str) -> DownloadResult<u16> {
    let first = head.lines().next().unwrap_or("");
    let code_str = first.split_whitespace().nth(1).unwrap_or("");
    code_str
        .parse::<u16>()
        .map_err(|_| DownloadError::Network(format!("invalid HTTP status line `{first}`")))
}

fn parse_retry_after(val: Option<&str>) -> Option<Duration> {
    let s = val?.trim();
    if let Ok(secs) = s.parse::<u64>() {
        return Some(Duration::from_secs(secs.clamp(1, 60)));
    }
    None
}

fn header_opt(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}
