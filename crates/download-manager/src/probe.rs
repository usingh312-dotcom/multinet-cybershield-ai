use crate::errors::{DownloadError, DownloadResult};
use crate::filename::{
    derive_filename, extract_extension, redact_url_for_log, redact_url_for_storage,
};
use crate::models::{
    DEFAULT_SEGMENT_SIZE_BYTES, MAX_PROBE_REDIRECTS, ONE_GIB_BYTES, ProbeResult,
};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED, LOCATION, RANGE};
use reqwest::{Client, Method, StatusCode, Url};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ProbeOptions {
    pub allow_private_hosts_for_tests: bool,
    pub allow_html_response: bool,
    pub max_redirects: usize,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub proxy_addr: Option<SocketAddr>,
    pub user_agent: String,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            allow_private_hosts_for_tests: false,
            allow_html_response: false,
            max_redirects: MAX_PROBE_REDIRECTS,
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(20),
            proxy_addr: None,
            user_agent: "MultiNet-DownloadManager/0.1".to_string(),
        }
    }
}

/// Validates that a URL is HTTP or HTTPS and blocks SSRF / metadata / localhost / private targets
/// unless `allow_private_hosts_for_tests` is explicitly enabled in unit/lab configs.
pub async fn validate_download_url(raw: &str, opts: &ProbeOptions) -> DownloadResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DownloadError::InvalidUrl("URL cannot be empty".into()));
    }
    let url = Url::parse(trimmed)
        .map_err(|e| DownloadError::InvalidUrl(format!("malformed URL: {e}")))?;

    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(DownloadError::BlockedUrl {
                message: format!("unsupported URL scheme `{other}`; only http and https are allowed"),
            });
        }
    }

    let host = url
        .host_str()
        .ok_or_else(|| DownloadError::InvalidUrl("URL is missing a host".into()))?;

    if !opts.allow_private_hosts_for_tests {
        check_host_not_private_literal(host)?;
        // Also resolve DNS so public-looking hostnames pointing to 127.0.0.1 / 169.254.169.254 / RFC1918 are blocked.
        let port = url.port_or_known_default().unwrap_or(443);
        if let Ok(addrs) = tokio::net::lookup_host((host, port)).await {
            for sock in addrs {
                if is_disallowed_ip(sock.ip()) {
                    return Err(DownloadError::BlockedUrl {
                        message: format!("resolved address for `{host}` is private/loopback/link-local"),
                    });
                }
            }
        }
    }

    Ok(url)
}

fn check_host_not_private_literal(host: &str) -> DownloadResult<()> {
    let lower = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "metadata.google.internal"
    {
        return Err(DownloadError::BlockedUrl {
            message: format!("hostname `{host}` is not allowed"),
        });
    }

    if let Ok(ip) = lower.parse::<IpAddr>() {
        if is_disallowed_ip(ip) {
            return Err(DownloadError::BlockedUrl {
                message: format!("IP address `{host}` is loopback, private, or link-local"),
            });
        }
    }
    Ok(())
}

pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_v4(v4),
        IpAddr::V6(v6) => is_disallowed_v6(v6),
    }
}

fn is_disallowed_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        // CGNAT 100.64.0.0/10
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        // This network 0.0.0.0/8
        || octets[0] == 0
}

fn is_disallowed_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_v4(v4);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local fc00::/7
        || (segs[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfe80
}

/// Parses `Content-Range: bytes start-end/total` (e.g. `bytes 0-0/1048576`).
pub fn parse_content_range_header(val: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = val.trim();
    let rest = trimmed.strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse::<u64>().ok()?)
    };
    let (start_s, end_s) = range_part.trim().split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    Some((start, end, total))
}

fn build_probe_client(opts: &ProbeOptions, scheme: &str) -> DownloadResult<Client> {
    let mut headers = HeaderMap::new();
    if let Ok(ua) = HeaderValue::from_str(&opts.user_agent) {
        headers.insert(reqwest::header::USER_AGENT, ua);
    }

    let mut builder = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .connect_timeout(opts.connect_timeout)
        .timeout(opts.request_timeout);

    // Note: LocalProxyServer speaks HTTP CONNECT + SOCKS5. For HTTPS targets, reqwest
    // sends HTTP CONNECT natively; plain HTTP targets connect directly unless proxied over HTTP CONNECT.
    if scheme == "https" {
        if let Some(addr) = opts.proxy_addr {
            let mut proxy_headers = HeaderMap::new();
            proxy_headers.insert("x-multinet-bulk", HeaderValue::from_static("1"));
            let proxy = reqwest::Proxy::https(format!("http://{addr}"))
                .map_err(|e| DownloadError::Network(format!("proxy setup failed: {e}")))?
                .headers(proxy_headers);
            builder = builder.proxy(proxy);
        }
    }

    builder
        .build()
        .map_err(|e| DownloadError::Network(format!("failed to build HTTP probe client: {e}")))
}

/// Probes a URL with SSRF protection, manual redirect following (`<= 10`),
/// HEAD inspection + strict `GET Range: bytes=0-0` HTTP 206 verification,
/// and HTML login/error page rejection.
pub async fn probe_download_url(raw_url: &str, opts: &ProbeOptions) -> DownloadResult<ProbeResult> {
    let initial_url = validate_download_url(raw_url, opts).await?;
    tracing::info!("Probing URL {}", redact_url_for_log(initial_url.as_str()));

    let final_after_head = resolve_redirects_and_probe(Method::HEAD, &initial_url, opts).await?;

    // If HEAD succeeded and reported Range/length OR failed with 405/501, verify actual byte-range support
    // via `GET Range: bytes=0-0` (dropped immediately after headers) to prove 206 + Content-Range.
    let target_url = final_after_head.final_url.clone();
    let verified = resolve_range_with_get(&target_url, opts).await;

    let merged = match verified {
        Ok(get_meta) => {
            let content_length = get_meta.content_length.or(final_after_head.content_length);
            let file_name = if !get_meta.file_name.is_empty() && get_meta.has_content_disposition {
                get_meta.file_name
            } else if final_after_head.has_content_disposition {
                final_after_head.file_name
            } else if !get_meta.file_name.is_empty() {
                get_meta.file_name
            } else {
                final_after_head.file_name
            };
            RawProbeMeta {
                final_url: get_meta.final_url,
                file_name,
                content_length,
                range_supported: get_meta.range_supported,
                etag: get_meta.etag.or(final_after_head.etag),
                last_modified: get_meta.last_modified.or(final_after_head.last_modified),
                content_type: get_meta.content_type.or(final_after_head.content_type),
                has_content_disposition: get_meta.has_content_disposition
                    || final_after_head.has_content_disposition,
                is_attachment_disposition: get_meta.is_attachment_disposition
                    || final_after_head.is_attachment_disposition,
            }
        }
        Err(DownloadError::UpstreamHttp { status, .. }) if final_after_head.ok_status => {
            if matches!(status, 401 | 403 | 404 | 410 | 429) {
                return Err(DownloadError::UpstreamHttp {
                    status,
                    message: "server rejected probe request".into(),
                });
            }
            final_after_head.into()
        }
        Err(DownloadError::BlockedUrl { message }) => return Err(DownloadError::BlockedUrl { message }),
        Err(DownloadError::TooManyRedirects(n)) => return Err(DownloadError::TooManyRedirects(n)),
        Err(DownloadError::UnexpectedHtmlResponse(m)) => {
            return Err(DownloadError::UnexpectedHtmlResponse(m));
        }
        Err(e) => {
            if final_after_head.ok_status {
                final_after_head.into()
            } else {
                return Err(e);
            }
        }
    };

    check_not_unexpected_html(
        &merged.final_url,
        &merged.file_name,
        merged.content_type.as_deref(),
        merged.is_attachment_disposition,
        opts.allow_html_response,
    )?;

    let ext = extract_extension(&merged.file_name);
    let est_segments = if merged.range_supported {
        merged
            .content_length
            .map(|len| len.div_ceil(DEFAULT_SEGMENT_SIZE_BYTES) as usize)
            .unwrap_or(1)
            .max(1)
    } else {
        1
    };

    Ok(ProbeResult {
        url_redacted: redact_url_for_storage(initial_url.as_str()),
        final_url_redacted: redact_url_for_storage(merged.final_url.as_str()),
        raw_original_url: initial_url.to_string(),
        raw_final_url: merged.final_url.to_string(),
        file_name: merged.file_name,
        file_ext: ext,
        content_length: merged.content_length,
        range_supported: merged.range_supported,
        etag: merged.etag,
        last_modified: merged.last_modified,
        content_type: merged.content_type,
        estimated_segments: est_segments,
        requires_over_1gb_confirm: merged
            .content_length
            .map(|len| len >= ONE_GIB_BYTES)
            .unwrap_or(false),
    })
}

struct RawProbeMeta {
    final_url: Url,
    file_name: String,
    content_length: Option<u64>,
    range_supported: bool,
    etag: Option<String>,
    last_modified: Option<String>,
    content_type: Option<String>,
    has_content_disposition: bool,
    is_attachment_disposition: bool,
}

struct RedirectProbeOutcome {
    final_url: Url,
    file_name: String,
    content_length: Option<u64>,
    range_supported: bool,
    etag: Option<String>,
    last_modified: Option<String>,
    content_type: Option<String>,
    has_content_disposition: bool,
    is_attachment_disposition: bool,
    ok_status: bool,
}

impl From<RedirectProbeOutcome> for RawProbeMeta {
    fn from(v: RedirectProbeOutcome) -> Self {
        Self {
            final_url: v.final_url,
            file_name: v.file_name,
            content_length: v.content_length,
            range_supported: v.range_supported,
            etag: v.etag,
            last_modified: v.last_modified,
            content_type: v.content_type,
            has_content_disposition: v.has_content_disposition,
            is_attachment_disposition: v.is_attachment_disposition,
        }
    }
}

async fn resolve_redirects_and_probe(
    method: Method,
    start_url: &Url,
    opts: &ProbeOptions,
) -> DownloadResult<RedirectProbeOutcome> {
    let mut current = start_url.clone();
    for hops in 0..=opts.max_redirects {
        let client = build_probe_client(opts, current.scheme())?;
        let resp = match client.request(method.clone(), current.clone()).send().await {
            Ok(r) => r,
            Err(e) => {
                return Err(DownloadError::Network(format!("HEAD probe failed: {e}")));
            }
        };

        let status = resp.status();
        if status.is_redirection() {
            if hops >= opts.max_redirects {
                return Err(DownloadError::TooManyRedirects(opts.max_redirects));
            }
            let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Err(DownloadError::UpstreamHttp {
                    status: status.as_u16(),
                    message: "redirect response missing Location header".into(),
                });
            };
            let next_url = current
                .join(loc)
                .map_err(|e| DownloadError::InvalidUrl(format!("invalid redirect URL: {e}")))?;
            validate_download_url(next_url.as_str(), opts).await?;
            // Auth is never persisted automatically across redirects because reqwest Client has no stored credentials.
            current = next_url;
            continue;
        }

        if status == StatusCode::METHOD_NOT_ALLOWED || status == StatusCode::NOT_IMPLEMENTED {
            return Ok(RedirectProbeOutcome {
                final_url: current.clone(),
                file_name: derive_filename(None, &current, None),
                content_length: None,
                range_supported: false,
                etag: None,
                last_modified: None,
                content_type: None,
                has_content_disposition: false,
                is_attachment_disposition: false,
                ok_status: false,
            });
        }

        if !status.is_success() {
            return Err(DownloadError::UpstreamHttp {
                status: status.as_u16(),
                message: format!("HEAD returned HTTP {}", status.as_u16()),
            });
        }

        let headers = resp.headers();
        let cd = header_str(headers, CONTENT_DISPOSITION);
        let ct = header_str(headers, CONTENT_TYPE);
        let etag = header_str(headers, ETAG);
        let lm = header_str(headers, LAST_MODIFIED);
        let len = header_str(headers, CONTENT_LENGTH).and_then(|s| s.parse::<u64>().ok());
        let accept_ranges = header_str(headers, ACCEPT_RANGES)
            .map(|s| s.eq_ignore_ascii_case("bytes"))
            .unwrap_or(false);

        return Ok(RedirectProbeOutcome {
            file_name: derive_filename(cd.as_deref(), &current, ct.as_deref()),
            final_url: current,
            content_length: len,
            range_supported: accept_ranges && len.unwrap_or(0) > 0,
            etag,
            last_modified: lm,
            content_type: ct,
            has_content_disposition: cd.is_some(),
            is_attachment_disposition: is_attachment_cd(cd.as_deref()),
            ok_status: true,
        });
    }

    Err(DownloadError::TooManyRedirects(opts.max_redirects))
}

async fn resolve_range_with_get(start_url: &Url, opts: &ProbeOptions) -> DownloadResult<RawProbeMeta> {
    let mut current = start_url.clone();
    for hops in 0..=opts.max_redirects {
        let client = build_probe_client(opts, current.scheme())?;
        let resp = client
            .get(current.clone())
            .header(RANGE, "bytes=0-0")
            .send()
            .await
            .map_err(|e| DownloadError::Network(format!("GET Range probe failed: {e}")))?;

        let status = resp.status();
        if status.is_redirection() {
            if hops >= opts.max_redirects {
                return Err(DownloadError::TooManyRedirects(opts.max_redirects));
            }
            let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Err(DownloadError::UpstreamHttp {
                    status: status.as_u16(),
                    message: "redirect response missing Location header".into(),
                });
            };
            let next_url = current
                .join(loc)
                .map_err(|e| DownloadError::InvalidUrl(format!("invalid redirect URL: {e}")))?;
            validate_download_url(next_url.as_str(), opts).await?;
            current = next_url;
            continue;
        }

        if status != StatusCode::PARTIAL_CONTENT && !status.is_success() {
            return Err(DownloadError::UpstreamHttp {
                status: status.as_u16(),
                message: format!("GET probe returned HTTP {}", status.as_u16()),
            });
        }

        let headers = resp.headers();
        let cd = header_str(headers, CONTENT_DISPOSITION);
        let ct = header_str(headers, CONTENT_TYPE);
        let etag = header_str(headers, ETAG);
        let lm = header_str(headers, LAST_MODIFIED);

        let (range_supported, content_length) = if status == StatusCode::PARTIAL_CONTENT {
            if let Some(cr) = header_str(headers, CONTENT_RANGE) {
                match parse_content_range_header(&cr) {
                    Some((0, 0, Some(total))) if total > 0 => (true, Some(total)),
                    Some((0, _, Some(total))) if total > 0 => (true, Some(total)),
                    _ => (false, header_str(headers, CONTENT_LENGTH).and_then(|s| s.parse().ok())),
                }
            } else {
                (false, header_str(headers, CONTENT_LENGTH).and_then(|s| s.parse().ok()))
            }
        } else {
            // 200 OK instead of 206 Partial Content: server ignored Range header.
            (
                false,
                header_str(headers, CONTENT_LENGTH).and_then(|s| s.parse::<u64>().ok()),
            )
        };

        // Drop response immediately without reading full body.
        drop(resp);

        return Ok(RawProbeMeta {
            file_name: derive_filename(cd.as_deref(), &current, ct.as_deref()),
            final_url: current,
            content_length,
            range_supported,
            etag,
            last_modified: lm,
            content_type: ct,
            has_content_disposition: cd.is_some(),
            is_attachment_disposition: is_attachment_cd(cd.as_deref()),
        });
    }

    Err(DownloadError::TooManyRedirects(opts.max_redirects))
}

fn is_attachment_cd(cd: Option<&str>) -> bool {
    let Some(raw) = cd else {
        return false;
    };
    raw.split(';')
        .next()
        .map(|disp| disp.trim().eq_ignore_ascii_case("attachment"))
        .unwrap_or(false)
}

fn check_not_unexpected_html(
    url: &Url,
    file_name: &str,
    content_type: Option<&str>,
    is_attachment_disposition: bool,
    allow_html_override: bool,
) -> DownloadResult<()> {
    if allow_html_override || is_attachment_disposition {
        return Ok(());
    }
    let Some(ct) = content_type else {
        return Ok(());
    };
    let mime = ct
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    if mime == "text/html" || mime == "application/xhtml+xml" {
        let url_ext = extract_extension(url.path()).unwrap_or_default();
        let file_ext = extract_extension(file_name).unwrap_or_default();
        let is_html_file = matches!(url_ext.as_str(), "html" | "htm")
            || matches!(file_ext.as_str(), "html" | "htm");
        if !is_html_file {
            return Err(DownloadError::UnexpectedHtmlResponse(format!(
                "URL returned `{mime}` without attachment disposition"
            )));
        }
    }
    Ok(())
}

fn header_str(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}
