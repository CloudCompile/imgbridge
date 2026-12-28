use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;
use std::time::Duration;

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{Html, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine as _;
use percent_encoding::percent_decode_str;
use regex::Regex;
use serde_json::{json, Map, Value};
use url::Url;

pub const MAX_PROMPT_LEN: usize = 4000;
pub const MAX_URL_LEN: usize = 8192;
pub const MIN_DIM: u32 = 64;
pub const MAX_DIM: u32 = 4096;
pub const DEFAULT_DIM: u32 = 1024;
pub const MAX_REF_IMAGES: usize = 5;
pub const MAX_REF_URL_LEN: usize = 2048;
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(55);
pub const MAX_REDIRECTS: usize = 4;

const MAX_SEED: f64 = 9_007_199_254_740_991.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
    pub ssrf: bool,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            ssrf: false,
        }
    }

    pub fn ssrf(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            message: message.into(),
            ssrf: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchedResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestParams {
    pub prompt: String,
    pub api: String,
    pub key: String,
    pub api_url: Url,
    pub width: u32,
    pub height: u32,
    pub model: String,
    pub quality: String,
    pub seed: Option<u64>,
    pub ref_images: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageResponse {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

#[derive(Clone)]
pub struct AppState {
    pub client: reqwest::Client,
    pub allow_localhost: bool,
    pub timeout: Duration,
    pub max_redirects: usize,
}

impl AppState {
    pub fn new(allow_localhost: bool, timeout: Duration) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("imgbridge")
            .build()
            .expect("failed to build HTTP client");
        Self {
            client,
            allow_localhost,
            timeout,
            max_redirects: MAX_REDIRECTS,
        }
    }

    pub fn from_env() -> Self {
        let allow_localhost = std::env::var("IMGBRIDGE_ALLOW_LOCALHOST")
            .map(|value| value == "1")
            .unwrap_or(false);
        Self::new(allow_localhost, UPSTREAM_TIMEOUT)
    }
}

fn get_param(pairs: &[(String, String)], name: &str) -> Option<String> {
    pairs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

fn parse_dim(raw: Option<String>, fallback: u32) -> Result<u32, ApiError> {
    match raw.as_deref() {
        None | Some("") => Ok(fallback),
        Some(value) => {
            let invalid = || ApiError::new(400, format!("Invalid dimension: {value}"));
            let number: f64 = value.trim().parse().map_err(|_| invalid())?;
            if !number.is_finite()
                || number.fract() != 0.0
                || number < f64::from(MIN_DIM)
                || number > f64::from(MAX_DIM)
            {
                return Err(invalid());
            }
            Ok(number as u32)
        }
    }
}

fn parse_seed(raw: Option<String>) -> Result<Option<u64>, ApiError> {
    match raw.as_deref() {
        None | Some("") => Ok(None),
        Some(value) => {
            let invalid = || ApiError::new(400, "Invalid seed");
            let number: f64 = value.trim().parse().map_err(|_| invalid())?;
            if !number.is_finite() || number.fract() != 0.0 || number < 0.0 || number > MAX_SEED {
                return Err(invalid());
            }
            Ok(Some(number as u64))
        }
    }
}

pub fn parse_request(url: &Url) -> Result<RequestParams, ApiError> {
    let path = url.path();
    let search = url
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    if path.len() + search.len() > MAX_URL_LEN {
        return Err(ApiError::new(400, "URL too long"));
    }

    let prompt_raw = path
        .strip_prefix("/image/")
        .or_else(|| path.strip_prefix("/api/image/"))
        .filter(|prompt| !prompt.is_empty())
        .ok_or_else(|| ApiError::new(404, "Not found"))?;

    let prompt = percent_decode_str(prompt_raw)
        .decode_utf8()
        .map_err(|_| ApiError::new(400, "Prompt is not valid URL-encoded UTF-8"))?
        .into_owned();
    if prompt.is_empty() {
        return Err(ApiError::new(400, "Missing prompt"));
    }
    if prompt.encode_utf16().count() > MAX_PROMPT_LEN {
        return Err(ApiError::new(400, "Prompt too long"));
    }

    let pairs: Vec<(String, String)> =
        url::form_urlencoded::parse(url.query().unwrap_or("").as_bytes())
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();

    let api = get_param(&pairs, "api").unwrap_or_default();
    let key = get_param(&pairs, "key").unwrap_or_default();
    if api.is_empty() {
        return Err(ApiError::new(400, "Missing api parameter"));
    }
    if key.is_empty() {
        return Err(ApiError::new(400, "Missing key parameter"));
    }

    let api_url = Url::parse(&api).map_err(|_| ApiError::new(400, "Invalid api URL"))?;
    if api_url.scheme() != "http" && api_url.scheme() != "https" {
        return Err(ApiError::new(400, "Invalid api URL scheme"));
    }

    let width = parse_dim(get_param(&pairs, "width"), DEFAULT_DIM)?;
    let height = parse_dim(get_param(&pairs, "height"), DEFAULT_DIM)?;
    let model = get_param(&pairs, "model").unwrap_or_default();
    let quality = get_param(&pairs, "quality").unwrap_or_default();
    let seed = parse_seed(get_param(&pairs, "seed"))?;

    let image_param = get_param(&pairs, "image").unwrap_or_default();
    let ref_images: Vec<String> = if image_param.is_empty() {
        Vec::new()
    } else {
        image_param
            .split('|')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect()
    };
    if ref_images.len() > MAX_REF_IMAGES {
        return Err(ApiError::new(
            400,
            format!("Too many reference images (max {MAX_REF_IMAGES})"),
        ));
    }
    for reference in &ref_images {
        if reference.len() > MAX_REF_URL_LEN {
            return Err(ApiError::new(400, "Reference image URL too long"));
        }
        let parsed = Url::parse(reference)
            .ok()
            .filter(|parsed| parsed.scheme() == "http" || parsed.scheme() == "https")
            .ok_or_else(|| ApiError::new(400, "Invalid reference image URL"))?;
        let _ = parsed;
    }

    Ok(RequestParams {
        prompt,
        api,
        key,
        api_url,
        width,
        height,
        model,
        quality,
        seed,
        ref_images,
    })
}

pub fn build_request_body(params: &RequestParams) -> Value {
    let mut body = Map::new();
    body.insert("prompt".to_string(), json!(params.prompt));
    body.insert(
        "size".to_string(),
        json!(format!("{}x{}", params.width, params.height)),
    );
    if !params.model.is_empty() {
        body.insert("model".to_string(), json!(params.model));
    }
    if !params.quality.is_empty() {
        body.insert("quality".to_string(), json!(params.quality));
    }
    if let Some(seed) = params.seed {
        body.insert("seed".to_string(), json!(seed));
    }
    if !params.ref_images.is_empty() {
        body.insert("image".to_string(), json!(params.ref_images[0]));
        body.insert("images".to_string(), json!(params.ref_images));
    }
    Value::Object(body)
}

pub fn build_upstream_url(api_url: &Url) -> String {
    let href = api_url.as_str();
    let base = href.strip_suffix('/').unwrap_or(href);
    format!("{base}/images/generations")
}

fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    const RANGES: &[(Ipv4Addr, u32)] = &[
        (Ipv4Addr::new(0, 0, 0, 0), 8),
        (Ipv4Addr::new(10, 0, 0, 0), 8),
        (Ipv4Addr::new(100, 64, 0, 0), 10),
        (Ipv4Addr::new(127, 0, 0, 0), 8),
        (Ipv4Addr::new(169, 254, 0, 0), 16),
        (Ipv4Addr::new(172, 16, 0, 0), 12),
        (Ipv4Addr::new(192, 0, 0, 0), 24),
        (Ipv4Addr::new(192, 0, 2, 0), 24),
        (Ipv4Addr::new(192, 168, 0, 0), 16),
        (Ipv4Addr::new(198, 18, 0, 0), 15),
        (Ipv4Addr::new(198, 51, 100, 0), 24),
        (Ipv4Addr::new(203, 0, 113, 0), 24),
        (Ipv4Addr::new(224, 0, 0, 0), 4),
        (Ipv4Addr::new(240, 0, 0, 0), 4),
    ];
    let value = u32::from(ip);
    RANGES.iter().any(|(base, bits)| {
        let mask = if *bits == 0 {
            0
        } else {
            u32::MAX << (32 - bits)
        };
        (value & mask) == (u32::from(*base) & mask)
    })
}

fn is_private_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    let segments = ip.segments();
    if segments[0] & 0xfe00 == 0xfc00 {
        return true;
    }
    if segments[0] & 0xffc0 == 0xfe80 {
        return true;
    }
    if segments[0] == 0x2002 {
        return true;
    }
    if segments[0] == 0x0064 && segments[1] == 0xff9b {
        return true;
    }
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_private_ipv4(mapped);
    }
    if let Some(compatible) = ip.to_ipv4() {
        return is_private_ipv4(compatible);
    }
    false
}

pub fn is_private_host(host: &str) -> bool {
    if host.is_empty() {
        return true;
    }
    let normalized = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    if let Ok(ipv4) = normalized.parse::<Ipv4Addr>() {
        return is_private_ipv4(ipv4);
    }
    if normalized.contains(':') {
        if let Ok(ipv6) = normalized.parse::<Ipv6Addr>() {
            return is_private_ipv6(ipv6);
        }
    }
    false
}

pub async fn assert_public_host(host: &str, allow_localhost: bool) -> Result<(), ApiError> {
    if allow_localhost {
        return Ok(());
    }
    if is_private_host(host) {
        return Err(ApiError::ssrf("Blocked private/internal host"));
    }
    let lookup_host = host.trim_start_matches('[').trim_end_matches(']');
    let resolved = tokio::net::lookup_host((lookup_host, 0))
        .await
        .map_err(|_| ApiError::ssrf("DNS resolution failed"))?;
    let mut found = false;
    for address in resolved {
        found = true;
        if is_private_host(&address.ip().to_string()) {
            return Err(ApiError::ssrf("Resolved to private/internal address"));
        }
    }
    if !found {
        return Err(ApiError::ssrf("DNS returned no results"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn safe_fetch(
    client: &reqwest::Client,
    raw_url: &str,
    method: Method,
    headers: HeaderMap,
    body: Option<String>,
    allow_localhost: bool,
    max_redirects: usize,
    timeout: Duration,
) -> Result<FetchedResponse, ApiError> {
    let mut current_url = raw_url.to_string();
    let mut current_headers = headers;
    let mut current_method = method;
    let mut current_body = body;
    let mut visited = HashSet::new();

    for _ in 0..=max_redirects {
        let url = Url::parse(&current_url).map_err(|_| ApiError::new(400, "Invalid URL"))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err(ApiError::ssrf("Blocked non-http(s) scheme"));
        }
        let host = url
            .host_str()
            .ok_or_else(|| ApiError::new(400, "Invalid URL"))?;
        assert_public_host(host, allow_localhost).await?;

        let query_suffix = url
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default();
        let key = format!(
            "{}{}{}",
            url.origin().ascii_serialization(),
            url.path(),
            query_suffix
        );
        if !visited.insert(key) {
            return Err(ApiError::new(400, "Redirect loop"));
        }

        let mut request = client.request(current_method.clone(), url.clone());
        request = request.headers(current_headers.clone());
        if let Some(body) = &current_body {
            request = request.body(body.clone());
        }
        let response = match tokio::time::timeout(timeout, request.send()).await {
            Err(_) => return Err(ApiError::new(504, "Upstream timeout")),
            Ok(Err(_)) => return Err(ApiError::new(504, "Upstream connection failed")),
            Ok(Ok(response)) => response,
        };

        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
                .ok_or_else(|| ApiError::new(400, "Redirect without Location header"))?;
            let next_url = url
                .join(&location)
                .map_err(|_| ApiError::new(400, "Invalid URL"))?;
            if next_url.scheme() != url.scheme()
                || next_url.host_str() != url.host_str()
                || next_url.port_or_known_default() != url.port_or_known_default()
            {
                current_headers.remove(header::AUTHORIZATION);
            }
            if status == 303 || ((status == 301 || status == 302) && current_method == Method::POST)
            {
                current_method = Method::GET;
                current_body = None;
                current_headers.remove(header::CONTENT_TYPE);
                current_headers.remove(header::CONTENT_LENGTH);
            }
            current_url = next_url.to_string();
            continue;
        }

        let headers = response.headers().clone();
        let body = match tokio::time::timeout(timeout, response.bytes()).await {
            Err(_) => return Err(ApiError::new(504, "Upstream timeout")),
            Ok(Err(_)) => return Err(ApiError::new(504, "Upstream connection failed")),
            Ok(Ok(bytes)) => bytes.to_vec(),
        };
        return Ok(FetchedResponse {
            status,
            headers,
            body,
        });
    }
    Err(ApiError::new(400, "Too many redirects"))
}

pub fn detect_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 4 {
        return None;
    }
    if bytes[0] == 0x89 && bytes[1] == 0x50 && bytes[2] == 0x4e && bytes[3] == 0x47 {
        return Some("image/png");
    }
    if bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12
        && bytes[0] == 0x52
        && bytes[1] == 0x49
        && bytes[2] == 0x46
        && bytes[3] == 0x46
        && bytes[8] == 0x57
        && bytes[9] == 0x45
        && bytes[10] == 0x42
        && bytes[11] == 0x50
    {
        return Some("image/webp");
    }
    if bytes[0] == 0x47 && bytes[1] == 0x49 && bytes[2] == 0x46 && bytes[3] == 0x38 {
        return Some("image/gif");
    }
    None
}

fn normalize_image_content_type(raw: &str, bytes: &[u8]) -> String {
    let candidate = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    const ALLOWED: &[&str] = &[
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "image/avif",
        "image/bmp",
        "image/x-icon",
        "image/tiff",
    ];
    if ALLOWED.contains(&candidate.as_str()) {
        candidate
    } else {
        detect_mime(bytes).unwrap_or("image/png").to_string()
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn regex_sk() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(sk-[A-Za-z0-9_\-]{6,})[A-Za-z0-9_\-]*").unwrap())
}

fn regex_bearer() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(Bearer\s+)[A-Za-z0-9_\-\.]+").unwrap())
}

fn regex_password() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)(password=)[^&\s"']+"#).unwrap())
}

fn regex_key() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)(key=)[^&\s"']+"#).unwrap())
}

fn regex_stack() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"at\s+[^\n]+").unwrap())
}

pub fn sanitize_upstream_error(text: &str) -> String {
    if text.is_empty() {
        return "Upstream error".to_string();
    }
    let mut sanitized = truncate_chars(text, 500);
    sanitized = regex_sk().replace_all(&sanitized, "sk-***").into_owned();
    sanitized = regex_bearer()
        .replace_all(&sanitized, "${1}***")
        .into_owned();
    sanitized = regex_password()
        .replace_all(&sanitized, "${1}***")
        .into_owned();
    sanitized = regex_key().replace_all(&sanitized, "${1}***").into_owned();
    sanitized = regex_stack().replace_all(&sanitized, "").into_owned();
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        return "Upstream error".to_string();
    }
    truncate_chars(trimmed, 300)
}

pub async fn handle_request(state: &AppState, raw_url: &str) -> Result<ImageResponse, ApiError> {
    let full_url = if raw_url.starts_with('/') {
        format!("http://localhost{raw_url}")
    } else {
        raw_url.to_string()
    };
    let url = Url::parse(&full_url).map_err(|_| ApiError::new(400, "Invalid URL"))?;
    let params = parse_request(&url)?;
    let upstream_url = build_upstream_url(&params.api_url);
    let body = build_request_body(&params).to_string();

    let mut headers = HeaderMap::new();
    let auth = HeaderValue::from_str(&format!("Bearer {}", params.key))
        .map_err(|_| ApiError::new(504, "Upstream connection failed"))?;
    headers.insert(header::AUTHORIZATION, auth);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));

    let upstream_res = safe_fetch(
        &state.client,
        &upstream_url,
        Method::POST,
        headers,
        Some(body),
        state.allow_localhost,
        state.max_redirects,
        state.timeout,
    )
    .await?;

    let status = upstream_res.status;
    match status {
        401 => return Err(ApiError::new(401, "Upstream authentication failed")),
        403 => return Err(ApiError::new(403, "Upstream authorization failed")),
        429 => return Err(ApiError::new(429, "Upstream rate limit")),
        500..=599 => return Err(ApiError::new(502, "Upstream server error")),
        _ if !(200..300).contains(&status) => {
            let text = String::from_utf8_lossy(&upstream_res.body);
            let message = sanitize_upstream_error(&text);
            let message = if message.is_empty() {
                "Upstream rejected request".to_string()
            } else {
                message
            };
            return Err(ApiError::new(502, message));
        }
        _ => {}
    }

    let json: Value = serde_json::from_slice(&upstream_res.body)
        .map_err(|_| ApiError::new(502, "Upstream returned non-JSON response"))?;
    let item = json
        .get("data")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .filter(|item| !item.is_null())
        .ok_or_else(|| ApiError::new(502, "Upstream returned no image data"))?;

    if let Some(image_url) = item
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
    {
        let image_response = safe_fetch(
            &state.client,
            image_url,
            Method::GET,
            HeaderMap::new(),
            None,
            state.allow_localhost,
            state.max_redirects,
            state.timeout,
        )
        .await;
        let image_response = match image_response {
            Ok(response) => response,
            Err(error) if error.ssrf => {
                return Err(ApiError::new(502, "Image URL blocked by SSRF protection"))
            }
            Err(_) => return Err(ApiError::new(502, "Failed to fetch generated image")),
        };
        if !(200..300).contains(&image_response.status) {
            return Err(ApiError::new(
                502,
                format!("Image fetch failed ({})", image_response.status),
            ));
        }
        let header_content_type = image_response
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let bytes = image_response.body;
        let content_type = normalize_image_content_type(header_content_type, &bytes);
        return Ok(ImageResponse {
            bytes,
            content_type,
        });
    }

    if let Some(encoded) = item
        .get("b64_json")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| ApiError::new(502, "Failed to decode base64 image"))?;
        let raw_content_type = item
            .get("content_type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                item.get("mime_type")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or("");
        let content_type = normalize_image_content_type(raw_content_type, &bytes);
        return Ok(ImageResponse {
            bytes,
            content_type,
        });
    }

    Err(ApiError::new(502, "Upstream returned no usable image"))
}

pub fn error_response(error: &ApiError) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = json!({"error": {"code": error.status, "message": error.message}}).to_string();
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    response
}

pub fn image_response(image: &ImageResponse) -> Response {
    let mut response = Response::new(axum::body::Body::from(image.bytes.clone()));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&image.content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    if let Ok(value) = HeaderValue::from_str(&image.bytes.len().to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600, s-maxage=86400, immutable"),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    response
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../public/index.html"))
}

async fn proxy_handler(State(state): State<AppState>, uri: Uri) -> Response {
    let raw_url = uri
        .path_and_query()
        .map(|path| path.as_str())
        .unwrap_or("/");
    match handle_request(&state, raw_url).await {
        Ok(image) => image_response(&image),
        Err(error) => error_response(&error),
    }
}

pub fn app(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .fallback(proxy_handler)
        .with_state(state)
}

pub mod limits {
    pub use super::{
        DEFAULT_DIM, MAX_DIM, MAX_PROMPT_LEN, MAX_REDIRECTS, MAX_REF_IMAGES, MAX_REF_URL_LEN,
        MAX_URL_LEN, MIN_DIM, UPSTREAM_TIMEOUT,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(url: &str) -> Result<RequestParams, ApiError> {
        parse_request(&Url::parse(&format!("https://h.test{url}")).unwrap())
    }

    #[test]
    fn parses_basic_request() {
        let params =
            parse("/image/a%20cat%20in%20space?api=https://x.test/v1&key=sk-test").unwrap();
        assert_eq!(params.prompt, "a cat in space");
        assert_eq!(params.api, "https://x.test/v1");
        assert_eq!(params.key, "sk-test");
    }

    #[test]
    fn decodes_utf8_prompt() {
        let params =
            parse("/image/%E7%8C%AB%E5%9C%A8%E5%A4%AA%E7%A9%BA?api=https://x.test/v1&key=k")
                .unwrap();
        assert_eq!(params.prompt, "猫在太空");
    }

    #[test]
    fn accepts_api_image_path() {
        let params = parse("/api/image/hello?api=https://x.test/v1&key=k").unwrap();
        assert_eq!(params.prompt, "hello");
    }

    #[test]
    fn rejects_missing_prompt() {
        assert_eq!(
            parse("/image/?api=https://x.test/v1&key=k")
                .unwrap_err()
                .status,
            404
        );
    }

    #[test]
    fn rejects_missing_api_and_key() {
        assert_eq!(parse("/image/cat?key=k").unwrap_err().status, 400);
        assert_eq!(
            parse("/image/cat?api=https://x.test/v1")
                .unwrap_err()
                .status,
            400
        );
    }

    #[test]
    fn rejects_long_prompt() {
        let huge = "a".repeat(MAX_PROMPT_LEN + 1);
        let error = parse(&format!("/image/{huge}?api=https://x.test/v1&key=k")).unwrap_err();
        assert_eq!(error.status, 400);
    }

    #[test]
    fn rejects_bad_api_schemes() {
        for api in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/plain,hi",
            "ftp://example.com",
            "not-a-url",
        ] {
            let encoded: String = url::form_urlencoded::byte_serialize(api.as_bytes()).collect();
            let error = parse(&format!("/image/cat?api={encoded}&key=k")).unwrap_err();
            assert_eq!(error.status, 400, "scheme {api}");
        }
    }

    #[test]
    fn validates_dimensions_and_seed() {
        for query in [
            "width=10",
            "width=99999",
            "width=abc",
            "height=63",
            "height=4097",
        ] {
            let error =
                parse(&format!("/image/cat?api=https://x.test/v1&key=k&{query}")).unwrap_err();
            assert_eq!(error.status, 400, "{query}");
        }
        assert_eq!(
            parse("/image/cat?api=https://x.test/v1&key=k&seed=-1")
                .unwrap_err()
                .status,
            400
        );
        let params =
            parse("/image/cat?api=https://x.test/v1&key=k&width=768&height=1280&seed=42").unwrap();
        assert_eq!((params.width, params.height), (768, 1280));
        assert_eq!(params.seed, Some(42));
    }

    #[test]
    fn parses_reference_images() {
        let refs =
            url::form_urlencoded::byte_serialize(b"https://a.test/1.png|https://a.test/2.png")
                .collect::<String>();
        let params = parse(&format!(
            "/image/cat?api=https://x.test/v1&key=k&image={refs}"
        ))
        .unwrap();
        assert_eq!(
            params.ref_images,
            vec!["https://a.test/1.png", "https://a.test/2.png"]
        );
        let empty = parse("/image/cat?api=https://x.test/v1&key=k&image=").unwrap();
        assert!(empty.ref_images.is_empty());
        let bad =
            parse("/image/cat?api=https://x.test/v1&key=k&image=javascript:alert(1)").unwrap_err();
        assert_eq!(bad.status, 400);
        let too_many_refs = (0..=MAX_REF_IMAGES)
            .map(|i| format!("https://r.test/{i}.png"))
            .collect::<Vec<_>>()
            .join("|");
        let encoded =
            url::form_urlencoded::byte_serialize(too_many_refs.as_bytes()).collect::<String>();
        let error = parse(&format!(
            "/image/cat?api=https://x.test/v1&key=k&image={encoded}"
        ))
        .unwrap_err();
        assert_eq!(error.status, 400);
    }

    #[test]
    fn builds_request_body() {
        let mut params = parse("/image/p?api=https://x.test/v1&key=k").unwrap();
        let body = build_request_body(&params);
        assert_eq!(body["size"], "1024x1024");
        assert!(body.get("seed").is_none());
        assert!(body.get("image").is_none());
        params.width = 768;
        params.height = 1280;
        params.model = "dall-e-3".to_string();
        params.quality = "hd".to_string();
        params.seed = Some(42);
        params.ref_images = vec!["https://a.test/1.png".to_string()];
        let body = build_request_body(&params);
        assert_eq!(body["size"], "768x1280");
        assert_eq!(body["model"], "dall-e-3");
        assert_eq!(body["quality"], "hd");
        assert_eq!(body["seed"], 42);
        assert_eq!(body["image"], "https://a.test/1.png");
        assert_eq!(body["images"], json!(["https://a.test/1.png"]));
    }

    #[test]
    fn builds_upstream_url() {
        assert_eq!(
            build_upstream_url(&Url::parse("https://x.test/v1").unwrap()),
            "https://x.test/v1/images/generations"
        );
        assert_eq!(
            build_upstream_url(&Url::parse("https://x.test/v1/").unwrap()),
            "https://x.test/v1/images/generations"
        );
    }

    #[test]
    fn detects_private_hosts() {
        for host in [
            "localhost",
            "foo.localhost",
            "127.0.0.1",
            "169.254.169.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:5ff",
            "2002::1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            assert!(is_private_host(host), "{host} should be private");
        }
        for host in [
            "172.15.0.1",
            "172.32.0.1",
            "8.8.8.8",
            "2606:4700::1",
            "example.com",
        ] {
            assert!(!is_private_host(host), "{host} should be public");
        }
    }

    #[test]
    fn detects_mime_magic() {
        assert_eq!(
            detect_mime(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
            Some("image/png")
        );
        assert_eq!(
            detect_mime(&[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46]),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_mime(&[0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x57, 0x45, 0x42, 0x50]),
            Some("image/webp")
        );
        assert_eq!(detect_mime(&[0x47, 0x49, 0x46, 0x38]), Some("image/gif"));
        assert_eq!(detect_mime(&[1, 2, 3, 4, 5]), None);
    }

    #[test]
    fn sanitizes_upstream_errors() {
        let sanitized = sanitize_upstream_error("error: invalid key sk-1234567890abcdef");
        assert!(!sanitized.contains("sk-1234567890abcdef"));
        assert!(sanitized.contains("sk-***"));
        let sanitized = sanitize_upstream_error("Authorization: Bearer abc123def456");
        assert!(!sanitized.contains("abc123def456"));
        assert!(sanitized.contains("Bearer ***"));
        let long = "x".repeat(2000);
        assert!(sanitize_upstream_error(&long).chars().count() <= 300);
        assert_eq!(sanitize_upstream_error(""), "Upstream error");
    }
}
