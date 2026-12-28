use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, Uri};
use axum::response::Response;
use axum::Router;
use base64::Engine as _;
use imgbridge::{app, handle_request, safe_fetch, ApiError, AppState, ImageResponse};
use serde_json::{json, Value};

const PNG_MAGIC: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
const JPEG_MAGIC: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46];

fn png_b64() -> String {
    base64::engine::general_purpose::STANDARD.encode(PNG_MAGIC)
}

fn jpeg_b64() -> String {
    base64::engine::general_purpose::STANDARD.encode(JPEG_MAGIC)
}

fn enc(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[derive(Clone)]
struct MockState {
    status: u16,
    response: Value,
    delay_ms: u64,
    echo_body: Value,
    received_auth: Option<String>,
    received_path: String,
    received_method: String,
    image_status: u16,
    image_bytes: Vec<u8>,
    image_content_type: String,
    redirect_chain: Vec<String>,
    non_json: bool,
    requests: u32,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            status: 200,
            response: json!({"data": [{"url": null, "b64_json": null}]}),
            delay_ms: 0,
            echo_body: Value::Null,
            received_auth: None,
            received_path: String::new(),
            received_method: String::new(),
            image_status: 200,
            image_bytes: PNG_MAGIC.to_vec(),
            image_content_type: "image/png".to_string(),
            redirect_chain: Vec::new(),
            non_json: false,
            requests: 0,
        }
    }
}

#[derive(Clone)]
struct MockControl {
    inner: Arc<Mutex<MockState>>,
}

impl MockControl {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MockState::default())),
        }
    }

    fn set_response(&self, status: u16, response: Value) {
        let mut state = self.inner.lock().unwrap();
        state.status = status;
        state.response = response;
    }

    fn set_image(&self, status: u16, bytes: Vec<u8>, content_type: &str) {
        let mut state = self.inner.lock().unwrap();
        state.image_status = status;
        state.image_bytes = bytes;
        state.image_content_type = content_type.to_string();
    }

    fn set_delay(&self, delay_ms: u64) {
        self.inner.lock().unwrap().delay_ms = delay_ms;
    }

    fn set_non_json(&self, non_json: bool) {
        self.inner.lock().unwrap().non_json = non_json;
    }

    fn set_redirect_chain(&self, chain: Vec<String>) {
        self.inner.lock().unwrap().redirect_chain = chain;
    }

    fn echo_body(&self) -> Value {
        self.inner.lock().unwrap().echo_body.clone()
    }

    fn received_auth(&self) -> Option<String> {
        self.inner.lock().unwrap().received_auth.clone()
    }

    fn received_path(&self) -> String {
        self.inner.lock().unwrap().received_path.clone()
    }

    fn received_method(&self) -> String {
        self.inner.lock().unwrap().received_method.clone()
    }
}

async fn mock_handler(
    State(control): State<MockControl>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    enum Action {
        Response(Response),
        Delayed {
            status: u16,
            response: Value,
            delay_ms: u64,
            non_json: bool,
        },
    }

    let action = {
        let mut state = control.inner.lock().unwrap();
        state.requests += 1;
        state.echo_body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        state.received_auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        state.received_path = uri.to_string();
        state.received_method = method.to_string();
        let path = uri.path().to_string();

        if !state.redirect_chain.is_empty() && path.starts_with("/redirect/") {
            let hop: usize = path
                .rsplit('/')
                .next()
                .unwrap_or("")
                .parse()
                .unwrap_or(usize::MAX);
            if hop < state.redirect_chain.len() {
                let location = state.redirect_chain[hop].clone();
                Action::Response(
                    Response::builder()
                        .status(302)
                        .header(header::LOCATION, location)
                        .body(Body::empty())
                        .unwrap(),
                )
            } else {
                Action::Delayed {
                    status: state.status,
                    response: state.response.clone(),
                    delay_ms: state.delay_ms,
                    non_json: state.non_json,
                }
            }
        } else if path.starts_with("/image/") {
            let response = if state.image_status != 200 {
                Response::builder()
                    .status(state.image_status)
                    .body(Body::from("image fetch error"))
                    .unwrap()
            } else {
                Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, state.image_content_type.clone())
                    .header(header::CONTENT_LENGTH, state.image_bytes.len().to_string())
                    .body(Body::from(state.image_bytes.clone()))
                    .unwrap()
            };
            Action::Response(response)
        } else {
            Action::Delayed {
                status: state.status,
                response: state.response.clone(),
                delay_ms: state.delay_ms,
                non_json: state.non_json,
            }
        }
    };

    match action {
        Action::Response(response) => response,
        Action::Delayed {
            status,
            response,
            delay_ms,
            non_json,
        } => {
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            if non_json {
                Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from("this is not JSON"))
                    .unwrap()
            } else {
                Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(response.to_string()))
                    .unwrap()
            }
        }
    }
}

async fn start_mock() -> (String, MockControl) {
    let control = MockControl::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .fallback(mock_handler)
        .with_state(control.clone());
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://127.0.0.1:{}", addr.port()), control)
}

fn state() -> AppState {
    AppState::new(true, Duration::from_secs(5))
}

async fn call(state: &AppState, path: &str) -> Result<ImageResponse, ApiError> {
    handle_request(state, path).await
}

fn api_query(mock_base: &str) -> String {
    format!("api={}&key=k", enc(&format!("{mock_base}/v1")))
}

#[tokio::test]
async fn handler_rejects_private_apis() {
    let state = AppState::new(false, Duration::from_secs(5));
    for api in [
        "http://127.0.0.1:9/v1",
        "http://169.254.169.254/latest",
        "http://10.0.0.5/v1",
        "http://localhost:9/v1",
    ] {
        let error = call(&state, &format!("/image/cat?api={}&key=k", enc(api)))
            .await
            .unwrap_err();
        assert_eq!(error.status, 400, "{api}");
        assert!(
            error.message.to_lowercase().contains("private")
                || error.message.to_lowercase().contains("blocked")
                || error.message.to_lowercase().contains("internal"),
            "{api}: {}",
            error.message
        );
    }
}

#[tokio::test]
async fn safe_fetch_blocks_unsafe_urls() {
    let state = state();
    for url in [
        "http://127.0.0.1:9/v1/images/generations",
        "http://169.254.169.254/latest/meta-data/",
        "javascript:alert(1)",
    ] {
        let error = safe_fetch(
            &state.client,
            url,
            Method::GET,
            HeaderMap::new(),
            None,
            false,
            4,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, 400, "{url}");
    }
}

#[tokio::test]
async fn forwards_request_and_returns_b64_image() {
    let (base, mock) = start_mock().await;
    mock.set_response(200, json!({"data": [{"b64_json": png_b64()}]}));
    let api = enc(&format!("{base}/v1"));
    let path = format!(
        "/image/cat?api={api}&key=sk-mykey-123&model=dall-e-3&width=768&height=1280&seed=7"
    );
    let image = call(&state(), &path).await.unwrap();
    assert_eq!(image.bytes, PNG_MAGIC);
    assert_eq!(image.content_type, "image/png");
    assert_eq!(mock.received_auth().as_deref(), Some("Bearer sk-mykey-123"));
    assert_eq!(mock.received_path(), "/v1/images/generations");
    let body = mock.echo_body();
    assert_eq!(body["prompt"], "cat");
    assert_eq!(body["size"], "768x1280");
    assert_eq!(body["seed"], 7);
    assert_eq!(body["model"], "dall-e-3");
}

#[tokio::test]
async fn proxies_url_response_bytes() {
    let (base, mock) = start_mock().await;
    mock.set_image(200, PNG_MAGIC.to_vec(), "image/png");
    mock.set_response(
        200,
        json!({"data": [{"url": format!("{base}/image/x.png")}]}),
    );
    let image = call(&state(), &format!("/image/cat?{}", api_query(&base)))
        .await
        .unwrap();
    assert_eq!(image.bytes, PNG_MAGIC);
    assert_eq!(image.content_type, "image/png");
}

#[tokio::test]
async fn detects_mime_when_upstream_omits_content_type() {
    let (base, mock) = start_mock().await;
    mock.set_response(200, json!({"data": [{"b64_json": jpeg_b64()}]}));
    let image = call(&state(), &format!("/image/cat?{}", api_query(&base)))
        .await
        .unwrap();
    assert_eq!(image.content_type, "image/jpeg");
}

#[tokio::test]
async fn respects_explicit_upstream_content_type() {
    let (base, mock) = start_mock().await;
    mock.set_response(
        200,
        json!({"data": [{"b64_json": png_b64(), "content_type": "image/webp; charset=binary"}]}),
    );
    let image = call(&state(), &format!("/image/cat?{}", api_query(&base)))
        .await
        .unwrap();
    assert_eq!(image.content_type, "image/webp");
}

#[tokio::test]
async fn rejects_active_content_types_from_upstream() {
    let (base, mock) = start_mock().await;
    mock.set_response(
        200,
        json!({"data": [{"b64_json": png_b64(), "content_type": "text/html"}]}),
    );
    let image = call(&state(), &format!("/image/cat?{}", api_query(&base)))
        .await
        .unwrap();
    assert_eq!(image.content_type, "image/png");
}

#[tokio::test]
async fn maps_upstream_errors() {
    let (base, mock) = start_mock().await;
    for (upstream, expected) in [(401, 401), (403, 403), (429, 429), (500, 502)] {
        mock.set_response(upstream, json!({"error": "bad"}));
        let error = call(&state(), &format!("/image/cat?{}", api_query(&base)))
            .await
            .unwrap_err();
        assert_eq!(error.status, expected, "upstream {upstream}");
    }

    mock.set_response(
        400,
        json!({"error": {"message": "bad request: unknown field \"foo\""}}),
    );
    let error = call(&state(), &format!("/image/cat?{}", api_query(&base)))
        .await
        .unwrap_err();
    assert_eq!(error.status, 502);
    assert!(error.message.contains("bad request"));

    mock.set_response(200, json!({}));
    mock.set_non_json(true);
    let error = call(&state(), &format!("/image/cat?{}", api_query(&base)))
        .await
        .unwrap_err();
    assert_eq!(error.status, 502);
    assert!(error.message.contains("non-JSON"));
}

#[tokio::test]
async fn handles_missing_or_unusable_upstream_data() {
    let (base, mock) = start_mock().await;
    for response in [
        json!({}),
        json!({"data": []}),
        json!({"data": [{}]}),
        json!({"data": [null]}),
    ] {
        mock.set_response(200, response);
        let error = call(&state(), &format!("/image/cat?{}", api_query(&base)))
            .await
            .unwrap_err();
        assert_eq!(error.status, 502);
    }
}

#[tokio::test]
async fn forwards_reference_images() {
    let (base, mock) = start_mock().await;
    mock.set_response(200, json!({"data": [{"b64_json": png_b64()}]}));
    let refs = enc("https://a.test/1.png|https://a.test/2.png");
    let api = enc(&format!("{base}/v1"));
    let path = format!("/image/cat?api={api}&key=k&image={refs}");
    call(&state(), &path).await.unwrap();
    let body = mock.echo_body();
    assert_eq!(body["image"], "https://a.test/1.png");
    assert_eq!(
        body["images"],
        json!(["https://a.test/1.png", "https://a.test/2.png"])
    );
}

#[tokio::test]
async fn does_not_expose_key_in_errors() {
    let (base, mock) = start_mock().await;
    mock.set_response(400, json!({"error": "sk-mykey-123 leaked somewhere"}));
    let path = format!(
        "/image/cat?api={}&key=sk-mykey-123",
        enc(&format!("{base}/v1"))
    );
    let error = call(&state(), &path).await.unwrap_err();
    assert_eq!(error.status, 502);
    assert!(!error.message.contains("sk-mykey-123"));
}

#[tokio::test]
async fn times_out_upstream_requests() {
    let (base, mock) = start_mock().await;
    mock.set_delay(300);
    mock.set_response(200, json!({"data": [{"b64_json": png_b64()}]}));
    let short = AppState::new(true, Duration::from_millis(80));
    let error = call(&short, &format!("/image/cat?{}", api_query(&base)))
        .await
        .unwrap_err();
    assert_eq!(error.status, 504);
    assert_eq!(error.message, "Upstream timeout");
}

#[tokio::test]
async fn follows_same_origin_redirects() {
    let (base, mock) = start_mock().await;
    mock.set_redirect_chain(vec![
        "/redirect/1".to_string(),
        "/v1/images/generations".to_string(),
    ]);
    mock.set_response(200, json!({"data": [{"b64_json": png_b64()}]}));
    let state = state();
    let response = safe_fetch(
        &state.client,
        &format!("{base}/redirect/0"),
        Method::GET,
        HeaderMap::new(),
        None,
        true,
        4,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
}

#[tokio::test]
async fn redirects_post_to_get_on_302() {
    let (base, mock) = start_mock().await;
    mock.set_redirect_chain(vec![
        "/redirect/1".to_string(),
        "/v1/images/generations".to_string(),
    ]);
    mock.set_response(200, json!({"data": [{"b64_json": png_b64()}]}));
    let state = state();
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let response = safe_fetch(
        &state.client,
        &format!("{base}/redirect/0"),
        Method::POST,
        headers,
        Some("{\"prompt\":\"cat\"}".to_string()),
        true,
        4,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(mock.received_method(), "GET");
    assert!(mock.echo_body().is_null());
}

#[tokio::test]
async fn drops_authorization_on_cross_origin_redirects() {
    let (base, mock) = start_mock().await;
    let port = base.rsplit(':').next().unwrap();
    mock.set_redirect_chain(vec![format!(
        "http://localhost:{port}/v1/images/generations"
    )]);
    mock.set_response(200, json!({"data": [{"b64_json": png_b64()}]}));
    let state = state();
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
    let response = safe_fetch(
        &state.client,
        &format!("{base}/redirect/0"),
        Method::GET,
        headers,
        None,
        true,
        4,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(mock.received_auth(), None);
}

#[tokio::test]
async fn rejects_redirect_loops_and_long_chains() {
    let (base, mock) = start_mock().await;
    mock.set_redirect_chain(vec!["/redirect/0".to_string()]);
    let state = state();
    let error = safe_fetch(
        &state.client,
        &format!("{base}/redirect/0"),
        Method::GET,
        HeaderMap::new(),
        None,
        true,
        4,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, 400);
    assert_eq!(error.message, "Redirect loop");

    mock.set_redirect_chain(
        (1..=10)
            .map(|hop| format!("/redirect/{hop}"))
            .collect::<Vec<_>>(),
    );
    let error = safe_fetch(
        &state.client,
        &format!("{base}/redirect/0"),
        Method::GET,
        HeaderMap::new(),
        None,
        true,
        4,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, 400);
    assert_eq!(error.message, "Too many redirects");
}

#[tokio::test]
async fn router_serves_home_and_sets_response_headers() {
    let (base, mock) = start_mock().await;
    mock.set_response(200, json!({"data": [{"b64_json": png_b64()}]}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app(state())).await.unwrap();
    });
    let client = reqwest::Client::new();

    let home = client.get(format!("http://{addr}/")).send().await.unwrap();
    assert_eq!(home.status(), 200);
    assert!(home.text().await.unwrap().contains("imgbridge"));

    let invalid = client
        .get(format!("http://{addr}/image/cat"))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    assert!(invalid
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("application/json"));
    assert_eq!(
        invalid
            .headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap(),
        "no-store"
    );
    assert_eq!(
        invalid
            .headers()
            .get("x-content-type-options")
            .unwrap()
            .to_str()
            .unwrap(),
        "nosniff"
    );

    let ok = client
        .get(format!("http://{addr}/image/cat?{}", api_query(&base)))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(
        ok.headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "image/png"
    );
    assert!(ok
        .headers()
        .get(header::CACHE_CONTROL)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("public"));
    assert_eq!(ok.bytes().await.unwrap().as_ref(), PNG_MAGIC);
}
