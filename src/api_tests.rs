// Tests of the HTTP API as a client sees it: the OpenAPI contract, error
// negotiation, the delete-token header, JSON file info, download validators,
// inline previews and the upload's Location header. collection_tests.rs
// shares the helpers.

use super::collection_tests::{collect, expire_collection};
use super::media::tests::{HTML_PAGE, PNG_1X1, inline_samples, windows_exe};
use super::tests::{raw_request, test_app, test_state, upload_for_delete};
use super::*;
use axum::body::Bytes;
use axum::http::header::AsHeaderName;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeSet;
use tower::ServiceExt;

thread_local! {
    // Access-log lines written on this thread (see log_access); a
    // current-thread tokio test runs its handlers on its own thread.
    pub(crate) static LOGGED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

pub(crate) const JSON: &str = "application/json";
// axios's default: names JSON, reaches HTML only through */*
pub(crate) const AXIOS: &str = "application/json, text/plain, */*";
pub(crate) const CURL: &str = "*/*";
pub(crate) const BROWSER: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

// upload_for_delete stores "delete me"
const VICTIM_SHA256: &str = "bb99758d9f4dec9ecf3dc2651da1a2ccc1c7d311d37bf9ea06933886ef891691";
const VICTIM_REPR_DIGEST: &str = "sha-256=:u5l1jZ9N7J7PPcJlHaGizMHH0xHTe/nqBpM4hu+JFpE=:";

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

impl Reply {
    pub(crate) fn header(&self, name: impl AsHeaderName) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }

    pub(crate) fn media_type(&self) -> Option<&str> {
        self.header(header::CONTENT_TYPE)
            .map(|value| value.split(';').next().unwrap().trim())
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("{} is not JSON: {:?}", self.status, self.text()))
    }

    pub(crate) fn assert_json_error(&self, status: StatusCode, code: &str) {
        assert_eq!(self.status, status, "{:?}", self.text());
        assert_eq!(
            self.media_type(),
            Some("application/json"),
            "{status}: {:?}",
            self.text()
        );
        let body = self.json();
        assert_eq!(body["success"], false);
        assert_eq!(body["error"]["code"], code);
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty())
        );
    }

    pub(crate) fn assert_not_json_error(&self, status: StatusCode, media_type: Option<&str>) {
        assert_eq!(self.status, status, "{:?}", self.text());
        assert_eq!(self.media_type(), media_type, "{status}: {:?}", self.text());
        assert!(
            serde_json::from_slice::<Value>(&self.body).is_err(),
            "{status} must not be JSON"
        );
    }
}

pub(crate) async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        body,
    }
}

type Headers<'a> = Vec<(&'a str, &'a str)>;

pub(crate) fn request(
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: &'static str,
) -> Request<Body> {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::from(body)).unwrap()
}

pub(crate) fn get(uri: &str, accept: &str) -> Request<Body> {
    request(Method::GET, uri, &[("accept", accept)], "")
}

pub(crate) fn put(uri: &str, body: &'static str) -> Request<Body> {
    request(
        Method::PUT,
        uri,
        &[("content-length", body.len().to_string().as_str())],
        body,
    )
}

pub(crate) async fn expire(state: &AppState, code: &str) {
    sqlx::query("UPDATE uploads SET expires_at = ? WHERE code = ?")
        .bind((Utc::now() - ChronoDuration::minutes(1)).to_rfc3339())
        .bind(code)
        .execute(&state.pool)
        .await
        .unwrap();
}

pub(crate) fn fill(path: &str, code: &str) -> String {
    path.replace("{code}", code).replace("{filename}", "a.txt")
}

// ── Error negotiation ───────────────────────────────────────────────────────

#[tokio::test]
async fn raw_download_errors_are_json_for_json_clients_only() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let (expired, _) = upload_for_delete(&state).await;
    expire(&state, &expired).await;
    let app = test_app(state);

    let expired_uri = format!("/raw/{expired}/victim.txt");
    for (uri, status, code) in [
        ("/raw/nope42/f.txt", StatusCode::NOT_FOUND, "NOT_FOUND"),
        (expired_uri.as_str(), StatusCode::GONE, "EXPIRED"),
    ] {
        for accept in [JSON, AXIOS] {
            send(&app, get(uri, accept))
                .await
                .assert_json_error(status, code);
        }
        for accept in [CURL, BROWSER, "text/plain"] {
            send(&app, get(uri, accept))
                .await
                .assert_not_json_error(status, Some("text/plain"));
        }
        let reply = send(&app, request(Method::GET, uri, &[], "")).await;
        reply.assert_not_json_error(status, Some("text/plain"));
    }
}

#[tokio::test]
async fn download_page_errors_are_json_for_json_clients_only() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let (expired, _) = upload_for_delete(&state).await;
    expire(&state, &expired).await;
    let app = test_app(state);

    for code in ["nope42", expired.as_str()] {
        let status = if code == "nope42" {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::GONE
        };
        let error = if code == "nope42" {
            "NOT_FOUND"
        } else {
            "EXPIRED"
        };
        for uri in [format!("/{code}"), format!("/{code}/victim.txt")] {
            for accept in [JSON, AXIOS] {
                send(&app, get(&uri, accept))
                    .await
                    .assert_json_error(status, error);
            }
            for accept in [CURL, BROWSER] {
                send(&app, get(&uri, accept))
                    .await
                    .assert_not_json_error(status, Some("text/html"));
            }
        }
    }
}

#[tokio::test]
async fn rate_limited_lookups_are_json_for_json_clients_only() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    state.lookup_limiter = RateLimiter::new(1);
    let app = test_app(state);
    send(&app, get("/nope42", CURL)).await; // spends the one lookup

    for (uri, usual) in [
        ("/nope42", "text/html"),
        ("/raw/nope42/f.txt", "text/plain"),
    ] {
        let reply = send(&app, get(uri, JSON)).await;
        reply.assert_json_error(StatusCode::TOO_MANY_REQUESTS, "RATE_LIMITED");
        assert_eq!(reply.header(header::RETRY_AFTER), Some("60"));

        let reply = send(&app, get(uri, CURL)).await;
        reply.assert_not_json_error(StatusCode::TOO_MANY_REQUESTS, Some(usual));
        assert_eq!(reply.header(header::RETRY_AFTER), Some("60"));
    }
}

#[tokio::test]
async fn unsatisfiable_ranges_are_json_for_json_clients_only() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let (code, _) = upload_for_delete(&state).await;
    let app = test_app(state);

    let past_the_end = [(header::RANGE, "bytes=100-"), (header::ACCEPT, JSON)];
    let reply = send(&app, raw_request(&code, Method::GET, &past_the_end)).await;
    reply.assert_json_error(StatusCode::RANGE_NOT_SATISFIABLE, "RANGE_NOT_SATISFIABLE");
    assert_eq!(reply.header(header::CONTENT_RANGE), Some("bytes */9"));

    let reply = send(&app, raw_request(&code, Method::GET, &past_the_end[..1])).await;
    assert_eq!(reply.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert!(
        reply.body.is_empty(),
        "curl's resume keeps the bodiless 416"
    );
    assert_eq!(reply.header(header::CONTENT_RANGE), Some("bytes */9"));
}

#[tokio::test]
async fn unrouted_requests_are_json_for_json_clients_only() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);

    send(&app, get("/a/b/c", JSON))
        .await
        .assert_json_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    let reply = send(&app, get("/a/b/c", CURL)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(
        reply.body.is_empty(),
        "non-JSON clients keep axum's empty 404"
    );

    let post = |accept| request(Method::POST, "/abc123", &[("accept", accept)], "");
    let reply = send(&app, post(JSON)).await;
    reply.assert_json_error(StatusCode::METHOD_NOT_ALLOWED, "METHOD_NOT_ALLOWED");
    assert!(
        reply
            .header(header::ALLOW)
            .is_some_and(|allow| allow.contains("GET"))
    );
    let reply = send(&app, post(CURL)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(
        reply.body.is_empty(),
        "non-JSON clients keep axum's empty 405"
    );
    assert!(
        reply
            .header(header::ALLOW)
            .is_some_and(|allow| allow.contains("GET"))
    );
}

// ── Delete token in a header ────────────────────────────────────────────────

#[tokio::test]
async fn delete_takes_a_bearer_token_and_never_logs_it() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    state.config.access_log = true;
    let app = test_app(state.clone());
    LOGGED.with_borrow_mut(Vec::clear);

    let mut tokens = Vec::new();
    for path in ["/{code}", "/delete/{code}"] {
        let (code, token) = upload_for_delete(&state).await;
        let bearer = format!("Bearer {token}");
        let reply = send(
            &app,
            request(
                Method::DELETE,
                &fill(path, &code),
                &[("authorization", bearer.as_str())],
                "",
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {:?}", reply.text());
        assert_eq!(reply.json(), json!({ "success": true, "code": code }));
        assert!(!upload_file_path(&state.config, &code).exists());
        tokens.push(token);
    }

    let lines = LOGGED.take();
    let deletes = lines
        .iter()
        .filter(|line| line.contains("event=delete") && line.contains("status=200"))
        .count();
    assert_eq!(deletes, 2, "{lines:#?}");
    for token in tokens {
        assert!(
            lines.iter().all(|line| !line.contains(&token)),
            "token in {lines:#?}"
        );
    }
}

#[tokio::test]
async fn delete_prefers_a_non_empty_query_token_over_the_header() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let delete = |uri: String, token: &str| {
        let bearer = format!("Bearer {token}");
        request(
            Method::DELETE,
            &uri,
            &[("authorization", bearer.as_str())],
            "",
        )
    };

    let (code, token) = upload_for_delete(&state).await;
    let reply = send(&app, delete(format!("/{code}?token=wrong"), &token)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "the query token wins");
    let reply = send(&app, delete(format!("/{code}?token={token}"), "wrong")).await;
    assert_eq!(reply.status, StatusCode::OK, "the query token wins");

    let (code, token) = upload_for_delete(&state).await;
    let reply = send(&app, delete(format!("/delete/{code}?token="), &token)).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "an empty query token defers to the header"
    );
}

// ── JSON file info ──────────────────────────────────────────────────────────

#[tokio::test]
async fn file_info_is_json_for_json_clients_with_the_upload_field_names() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state);

    let reply = send(&app, put("/?name=my%20notes.txt&expires=2h", "hello")).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let mut expected = reply.json();
    let fields = expected.as_object_mut().unwrap();
    for upload_only in ["success", "delete_token", "delete_url", "warning"] {
        fields.remove(upload_only);
    }
    let expires_in = fields
        .remove("expires_in_seconds")
        .unwrap()
        .as_i64()
        .unwrap();
    let code = fields["code"].as_str().unwrap().to_string();

    // JSON clients get the same answer under any filename, without a redirect
    for uri in [
        format!("/{code}"),
        format!("/{code}/my%20notes.txt"),
        format!("/{code}/other.bin"),
    ] {
        for accept in [JSON, AXIOS] {
            let reply = send(&app, get(&uri, accept)).await;
            assert_eq!(reply.status, StatusCode::OK, "{uri}: {:?}", reply.text());
            assert_eq!(reply.media_type(), Some("application/json"));
            let mut info = reply.json();
            let remaining = info.as_object_mut().unwrap().remove("expires_in_seconds");
            let remaining = remaining.and_then(|value| value.as_i64()).unwrap();
            assert!(
                (expires_in - 5..=expires_in).contains(&remaining),
                "{remaining} of {expires_in}"
            );
            assert_eq!(info, expected, "{uri}");
        }
    }

    // Browsers and curl keep the redirect and the page
    for accept in [BROWSER, CURL] {
        let reply = send(&app, get(&format!("/{code}"), accept)).await;
        assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
        assert!(
            reply
                .header(header::LOCATION)
                .unwrap()
                .ends_with(&format!("/{code}/my%20notes.txt"))
        );
        let reply = send(&app, get(&format!("/{code}/my%20notes.txt"), accept)).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.media_type(), Some("text/html"));
    }
}

#[tokio::test]
async fn file_info_shares_the_page_rate_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    let (code, _) = upload_for_delete(&state).await;
    state.lookup_limiter = RateLimiter::new(1);
    let app = test_app(state);

    for _ in 0..3 {
        let reply = send(&app, get(&format!("/{code}"), JSON)).await;
        assert_eq!(reply.status, StatusCode::OK, "a hit spends nothing");
        assert_eq!(reply.json()["code"], code);
    }
    send(&app, get("/nope42", JSON)).await; // a miss spends the one lookup
    for uri in [format!("/{code}"), format!("/{code}/victim.txt")] {
        send(&app, get(&uri, JSON))
            .await
            .assert_json_error(StatusCode::TOO_MANY_REQUESTS, "RATE_LIMITED");
        let reply = send(&app, get(&uri, BROWSER)).await;
        reply.assert_not_json_error(StatusCode::TOO_MANY_REQUESTS, Some("text/html"));
    }
}

// ── Download validators ─────────────────────────────────────────────────────

#[tokio::test]
async fn raw_downloads_send_the_stored_hash_as_etag_and_repr_digest() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let (code, _) = upload_for_delete(&state).await;
    let app = test_app(state.clone());

    let etag = format!("\"{VICTIM_SHA256}\"");
    for (method, range, status) in [
        (Method::GET, None, StatusCode::OK),
        (Method::HEAD, None, StatusCode::OK),
        // The digest covers the whole file, so a range carries the same one
        (Method::GET, Some("bytes=7-"), StatusCode::PARTIAL_CONTENT),
    ] {
        let headers: Vec<_> = range
            .map(|range| (header::RANGE, range))
            .into_iter()
            .collect();
        let reply = send(&app, raw_request(&code, method.clone(), &headers)).await;
        assert_eq!(reply.status, status, "{method} {range:?}");
        assert_eq!(
            reply.header(header::ETAG),
            Some(etag.as_str()),
            "{method} {range:?}"
        );
        assert_eq!(
            reply.header("repr-digest"),
            Some(VICTIM_REPR_DIGEST),
            "{method} {range:?}"
        );
    }

    // A row from before hashes were stored keeps ServeFile's ETag, and has no digest
    let now = Utc::now();
    tokio::fs::write(upload_file_path(&state.config, "old123"), b"old")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO uploads (code, original_filename, stored_path, size_bytes, sha256_hex, created_at, expires_at, delete_token) VALUES ('old123', 'old.txt', '', 3, '', ?, ?, '')",
    )
    .bind(now.to_rfc3339())
    .bind((now + ChronoDuration::hours(1)).to_rfc3339())
    .execute(&state.pool)
    .await
    .unwrap();
    let reply = send(&app, raw_request("old123", Method::GET, &[])).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        reply
            .header(header::ETAG)
            .is_some_and(|etag| etag.starts_with('"'))
    );
    assert_eq!(reply.header("repr-digest"), None);
}

// #18's If-Range check compares against whatever ETag the response carries,
// which must now be the hash
#[tokio::test]
async fn if_range_resumes_only_against_the_current_validators() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let (code, _) = upload_for_delete(&state).await;
    let app = test_app(state);

    let full = send(&app, raw_request(&code, Method::GET, &[])).await;
    let last_modified = full.header(header::LAST_MODIFIED).unwrap().to_string();
    let etag = format!("\"{VICTIM_SHA256}\"");
    let weak = format!("W/{etag}");
    let stale = format!("\"{}\"", "0".repeat(64));
    for (if_range, resumed) in [
        (etag.as_str(), true),
        (last_modified.as_str(), true),
        (stale.as_str(), false),
        // If-Range compares strongly: a weak tag never matches
        (weak.as_str(), false),
    ] {
        let headers = [(header::RANGE, "bytes=7-"), (header::IF_RANGE, if_range)];
        let reply = send(&app, raw_request(&code, Method::GET, &headers)).await;
        if resumed {
            assert_eq!(reply.status, StatusCode::PARTIAL_CONTENT, "{if_range}");
            assert_eq!(reply.body.as_ref(), b"me");
        } else {
            assert_eq!(reply.status, StatusCode::OK, "{if_range}");
            assert_eq!(reply.header(header::CONTENT_RANGE), None);
            assert_eq!(reply.body.as_ref(), b"delete me");
        }
    }
}

#[tokio::test]
async fn conditional_downloads_compare_against_the_hash_etag() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let (code, _) = upload_for_delete(&state).await;
    let app = test_app(state);

    let etag = format!("\"{VICTIM_SHA256}\"");
    let weak = format!("W/{etag}");
    let listed = format!("\"other\", {etag}");
    let future = "Fri, 01 Jan 2100 00:00:00 GMT";
    for (headers, status) in [
        (
            vec![(header::IF_NONE_MATCH, etag.as_str())],
            StatusCode::NOT_MODIFIED,
        ),
        (
            vec![(header::IF_NONE_MATCH, weak.as_str())],
            StatusCode::NOT_MODIFIED,
        ),
        (
            vec![(header::IF_NONE_MATCH, listed.as_str())],
            StatusCode::NOT_MODIFIED,
        ),
        (vec![(header::IF_NONE_MATCH, "*")], StatusCode::NOT_MODIFIED),
        (vec![(header::IF_NONE_MATCH, "\"other\"")], StatusCode::OK),
        // A non-matching If-None-Match overrides If-Modified-Since
        (
            vec![
                (header::IF_NONE_MATCH, "\"other\""),
                (header::IF_MODIFIED_SINCE, future),
            ],
            StatusCode::OK,
        ),
        (vec![(header::IF_MATCH, etag.as_str())], StatusCode::OK),
        (vec![(header::IF_MATCH, "*")], StatusCode::OK),
        (
            vec![(header::IF_MATCH, weak.as_str())],
            StatusCode::PRECONDITION_FAILED,
        ),
        (
            vec![(header::IF_MATCH, "\"other\"")],
            StatusCode::PRECONDITION_FAILED,
        ),
    ] {
        let reply = send(&app, raw_request(&code, Method::GET, &headers)).await;
        assert_eq!(reply.status, status, "{headers:?}");
        if status == StatusCode::OK {
            assert_eq!(reply.body.as_ref(), b"delete me");
        } else {
            assert!(reply.body.is_empty(), "{headers:?}");
        }
        if status == StatusCode::NOT_MODIFIED {
            assert_eq!(reply.header(header::ETAG), Some(etag.as_str()));
        }
    }
}

// ── Inline previews ─────────────────────────────────────────────────────────

const ELF: &[u8] = b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x03\x00\x3e\x00";
const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"alert(1)\"/>";
const XML: &[u8] = b"<?xml version=\"1.0\"?><x:script xmlns:x=\"http://www.w3.org/1999/xhtml\">alert(1)</x:script>";
const OCTET: &str = "application/octet-stream";

// Uploads `body` under `name` and returns its code
pub(crate) async fn share(app: &Router, name: &str, body: &[u8]) -> String {
    let request = Request::put(format!("/?name={}", urlencoding::encode(name)))
        .header("content-length", body.len().to_string())
        .body(Body::from(body.to_vec()))
        .unwrap();
    let reply = send(app, request).await;
    assert_eq!(
        reply.status,
        StatusCode::CREATED,
        "{name}: {}",
        reply.text()
    );
    reply.json()["code"].as_str().unwrap().to_string()
}

pub(crate) async fn page(app: &Router, code: &str, name: &str) -> String {
    let reply = send(
        app,
        get(&format!("/{code}/{}", urlencoding::encode(name)), BROWSER),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{name}");
    reply.text()
}

fn assert_downloads_as_attachment(reply: &Reply, name: &str, context: &str) {
    assert_eq!(reply.status, StatusCode::OK, "{context}");
    assert_eq!(reply.header(header::CONTENT_TYPE), Some(OCTET), "{context}");
    let disposition = reply
        .header(header::CONTENT_DISPOSITION)
        .unwrap_or_default();
    assert!(
        disposition.starts_with(&format!("attachment; filename=\"{name}\"")),
        "{context}: {disposition}"
    );
    assert_eq!(
        reply.header(header::X_CONTENT_TYPE_OPTIONS),
        None,
        "{context}"
    );
    assert_eq!(
        reply.header(header::CONTENT_SECURITY_POLICY),
        None,
        "{context}"
    );
}

#[tokio::test]
async fn inline_serves_each_allowlisted_type_as_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    for (name, bytes, mime) in inline_samples() {
        let code = share(&app, name, bytes).await;
        for uri in [
            format!("/raw/{code}/{name}?inline=1"),
            format!("/raw/{code}?inline=1"),
        ] {
            let reply = send(&app, get(&uri, BROWSER)).await;
            assert_eq!(reply.status, StatusCode::OK, "{uri}");
            assert_eq!(reply.header(header::CONTENT_TYPE), Some(mime), "{uri}");
            let disposition = format!("inline; filename=\"{name}\"; filename*=UTF-8''{name}");
            assert_eq!(
                reply.header(header::CONTENT_DISPOSITION),
                Some(disposition.as_str()),
                "{uri}"
            );
            assert_eq!(
                reply.header(header::X_CONTENT_TYPE_OPTIONS),
                Some("nosniff"),
                "{uri}"
            );
            assert_eq!(
                reply.header(header::CONTENT_SECURITY_POLICY),
                Some("sandbox; default-src 'none'; frame-ancestors 'none'"),
                "{uri}"
            );
            assert_eq!(
                reply.header(header::CACHE_CONTROL),
                Some("private, max-age=0"),
                "{uri}"
            );
            assert_eq!(reply.body.as_ref(), bytes, "{uri}");
        }
    }
}

// Every header the default download sends, so a new one shows up here
#[tokio::test]
async fn without_inline_a_previewable_file_downloads_exactly_as_before() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let expected: BTreeSet<&str> = [
        "accept-ranges",
        "cache-control",
        "content-disposition",
        "content-length",
        "content-type",
        "etag",
        "last-modified",
        "repr-digest",
    ]
    .into();
    for (name, bytes, _) in inline_samples() {
        let code = share(&app, name, bytes).await;
        for query in ["", "?inline=0", "?inline=false", "?inline=", "?download=1"] {
            for uri in [
                format!("/raw/{code}/{name}{query}"),
                format!("/raw/{code}{query}"),
            ] {
                let reply = send(&app, get(&uri, BROWSER)).await;
                assert_downloads_as_attachment(&reply, name, &uri);
                let sent: BTreeSet<&str> = reply.headers.keys().map(|name| name.as_str()).collect();
                assert_eq!(sent, expected, "{uri}");
                assert_eq!(
                    reply.header(header::CACHE_CONTROL),
                    Some("private, max-age=0"),
                    "{uri}"
                );
                assert_eq!(reply.body.as_ref(), bytes, "{uri}");
            }
        }
    }
}

#[tokio::test]
async fn inline_never_applies_off_the_allowlist() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let exe = windows_exe();
    for (name, bytes) in [
        ("page.png", HTML_PAGE),
        ("page.html", HTML_PAGE),
        ("drawing.svg", SVG),
        ("feed.xml", XML),
        ("notes.txt", b"just text".as_slice()),
        ("setup.exe", exe.as_slice()),
        ("blob.bin", b"\x00\x01\x02\xff"),
    ] {
        let code = share(&app, name, bytes).await;
        let uri = format!("/raw/{code}/{name}?inline=1");
        let reply = send(&app, get(&uri, BROWSER)).await;
        assert_downloads_as_attachment(&reply, name, &uri);
        assert_eq!(reply.body.as_ref(), bytes, "{uri}");
    }
}

// The inline variant answers every request as the download does; only the
// type and disposition differ, and only where the response carries the file.
#[tokio::test]
async fn inline_keeps_ranges_head_and_validators() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (name, bytes, mime) = inline_samples()
        .into_iter()
        .find(|(name, ..)| *name == "clip.mp4")
        .unwrap();
    let code = share(&app, name, bytes).await;
    let plain_uri = format!("/raw/{code}/{name}");
    let inline_uri = format!("{plain_uri}?inline=1");

    let full = send(&app, get(&plain_uri, BROWSER)).await;
    let etag = full.header(header::ETAG).unwrap().to_string();
    let last_modified = full.header(header::LAST_MODIFIED).unwrap().to_string();
    let stale = format!("\"{}\"", "0".repeat(64));
    let cases: Vec<(Method, Headers, StatusCode)> = vec![
        (Method::GET, vec![], StatusCode::OK),
        (Method::HEAD, vec![], StatusCode::OK),
        (
            Method::GET,
            vec![("range", "bytes=4-")],
            StatusCode::PARTIAL_CONTENT,
        ),
        (
            Method::GET,
            vec![("range", "bytes=0-7")],
            StatusCode::PARTIAL_CONTENT,
        ),
        (
            Method::HEAD,
            vec![("range", "bytes=4-")],
            StatusCode::PARTIAL_CONTENT,
        ),
        (
            Method::GET,
            vec![("range", "bytes=4-"), ("if-range", &etag)],
            StatusCode::PARTIAL_CONTENT,
        ),
        (
            Method::GET,
            vec![("range", "bytes=4-"), ("if-range", &last_modified)],
            StatusCode::PARTIAL_CONTENT,
        ),
        (
            Method::GET,
            vec![("range", "bytes=4-"), ("if-range", &stale)],
            StatusCode::OK,
        ),
        (
            Method::GET,
            vec![("if-none-match", &etag)],
            StatusCode::NOT_MODIFIED,
        ),
        (Method::GET, vec![("if-match", &etag)], StatusCode::OK),
        (
            Method::GET,
            vec![("if-match", "\"other\"")],
            StatusCode::PRECONDITION_FAILED,
        ),
        (
            Method::GET,
            vec![("range", "bytes=999-")],
            StatusCode::RANGE_NOT_SATISFIABLE,
        ),
    ];
    for (method, headers, status) in cases {
        let context = format!("{method} {headers:?}");
        let plain = send(&app, request(method.clone(), &plain_uri, &headers, "")).await;
        let inline = send(&app, request(method.clone(), &inline_uri, &headers, "")).await;
        assert_eq!(plain.status, status, "{context}");
        assert_eq!(inline.status, status, "{context}");
        assert_eq!(inline.body, plain.body, "{context}");
        for name in [
            "content-length",
            "content-range",
            "accept-ranges",
            "etag",
            "repr-digest",
            "last-modified",
            "cache-control",
        ] {
            assert_eq!(inline.header(name), plain.header(name), "{context}: {name}");
        }
        assert_eq!(plain.header(header::CONTENT_TYPE), Some(OCTET), "{context}");
        let carries_the_file = status != StatusCode::PRECONDITION_FAILED
            && status != StatusCode::RANGE_NOT_SATISFIABLE;
        let (content_type, disposition) = if carries_the_file {
            (mime, "inline;")
        } else {
            (OCTET, "attachment;")
        };
        assert_eq!(
            inline.header(header::CONTENT_TYPE),
            Some(content_type),
            "{context}"
        );
        assert!(
            inline
                .header(header::CONTENT_DISPOSITION)
                .unwrap()
                .starts_with(disposition),
            "{context}"
        );
    }

    let tail = send(
        &app,
        request(Method::GET, &inline_uri, &[("range", "bytes=4-")], ""),
    )
    .await;
    assert_eq!(tail.body.as_ref(), &bytes[4..]);
    let range = format!("bytes 4-{}/{}", bytes.len() - 1, bytes.len());
    assert_eq!(tail.header(header::CONTENT_RANGE), Some(range.as_str()));
}

#[tokio::test]
async fn download_page_shows_each_type_with_its_own_element() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    for (name, bytes, mime) in inline_samples() {
        let code = share(&app, name, bytes).await;
        let html = page(&app, &code, name).await;
        let url = format!("/raw/{code}/{name}?inline=1");
        let element = match mime.split('/').next().unwrap() {
            "image" => format!(
                r#"<a href="{url}" target="_blank" rel="noopener" title="Open full size in a new tab"><img src="{url}" alt="{name}"></a>"#
            ),
            "video" => format!(r#"<video src="{url}" controls preload="metadata"></video>"#),
            "audio" => format!(r#"<audio src="{url}" controls preload="metadata"></audio>"#),
            _ => format!(
                r#"<a class="btn btn-secondary" href="{url}" target="_blank" rel="noopener">Open in browser</a>"#
            ),
        };
        assert!(html.contains(&element), "{name} should show {element}");
        let shown = ["<img", "<video", "<audio", "Open in browser"];
        assert_eq!(
            shown.iter().filter(|tag| html.contains(*tag)).count(),
            1,
            "{name}: one way to show it"
        );
        for frame in ["<iframe", "<embed", "<object"] {
            assert!(!html.contains(frame), "{name}: no {frame}");
        }
        assert!(
            html.contains(r#"<details class="share">"#),
            "{name}: the share section folds away"
        );
    }
}

#[tokio::test]
async fn download_page_previews_nothing_off_the_allowlist() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let exe = windows_exe();
    for (name, bytes, shown_as_text) in [
        ("blob.bin", b"\x00\x01\x02\xff".as_slice(), false),
        ("setup.exe", exe.as_slice(), false),
        ("tool", ELF, false),
        ("page.png", HTML_PAGE, true),
        ("drawing.svg", SVG, true),
        ("feed.xml", XML, true),
    ] {
        let code = share(&app, name, bytes).await;
        let html = page(&app, &code, name).await;
        for shown in [
            "?inline=1",
            "<img",
            "<video",
            "<audio",
            "Open in browser",
            "<iframe",
            "<embed",
            "<object",
        ] {
            assert!(!html.contains(shown), "{name}: {shown}");
        }
        assert_eq!(
            html.contains(r#"id="file-contents""#),
            shown_as_text,
            "{name}"
        );
        let open = html.contains(r#"<details class="share" open>"#);
        assert_eq!(
            open, !shown_as_text,
            "{name}: share section open only with nothing shown"
        );
    }
}

#[tokio::test]
async fn the_meta_line_names_the_kind_and_flags_a_name_that_hides_it() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let exe = windows_exe();
    for (name, bytes, kind, warning) in [
        ("pixel.png", PNG_1X1, Some("PNG image"), None),
        (
            "invoice.pdf",
            PNG_1X1,
            Some("PNG image"),
            Some("name says .pdf, but it is a PNG image."),
        ),
        (
            "report.pdf",
            ELF,
            Some("Linux program"),
            Some("name says .pdf, but it is a Linux program."),
        ),
        ("setup.exe", exe.as_slice(), Some("Windows program"), None),
        (
            "notes.txt",
            exe.as_slice(),
            Some("Windows program"),
            Some("name says .txt, but it is a Windows program."),
        ),
        ("blob.bin", b"\x00\x01".as_slice(), None, None),
        ("notes.md", b"# hello".as_slice(), None, None),
    ] {
        let code = share(&app, name, bytes).await;
        let html = page(&app, &code, name).await;
        let size = format!(
            r#"<span class="meta-fact">{}</span>"#,
            human_size(bytes.len() as u64)
        );
        let meta = match kind {
            Some(kind) => format!(r#"<p><span class="meta-fact">{kind}</span>&nbsp;· {size}"#),
            None => format!("<p>{size}"),
        };
        assert!(html.contains(&meta), "{name}: {meta}");
        match warning {
            Some(warning) => {
                let notice = format!(r#"<p class="notice-warn">This file&#39;s {warning}</p>"#);
                assert!(html.contains(&notice), "{name}: {notice}\n{html}");
            }
            None => assert!(!html.contains("notice-warn"), "{name}: no warning"),
        }
    }
}

// The right-to-left override shows "invoice\u{202E}fdp.exe" as "invoiceexe.pdf"
#[tokio::test]
async fn names_lose_their_spoofing_characters_at_upload() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    for (name, stored) in [
        ("invoice\u{202E}fdp.exe", "invoicefdp.exe"),
        ("\u{2067}photo\u{2069}.png\u{200F}", "photo.png"),
        ("\u{202E}\u{1}\u{85}", "file"),
    ] {
        let reply = send(
            &app,
            put(&format!("/?name={}", urlencoding::encode(name)), "x"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED);
        let info = reply.json();
        assert_eq!(info["filename"], stored, "{name:?}");
        let code = info["code"].as_str().unwrap();
        let html = page(&app, code, stored).await;
        assert!(html.contains(&format!("<h2>{stored}</h2>")), "{name:?}");
        let download = send(&app, get(&format!("/raw/{code}"), CURL)).await;
        let disposition = format!("attachment; filename=\"{stored}\"; filename*=UTF-8''{stored}");
        assert_eq!(
            download.header(header::CONTENT_DISPOSITION),
            Some(disposition.as_str())
        );
    }
}

#[tokio::test]
async fn names_stored_before_cleaning_display_cleaned() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let now = Utc::now();
    tokio::fs::write(upload_file_path(&state.config, "rlo123"), b"MZ")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO uploads (code, original_filename, stored_path, size_bytes, sha256_hex, created_at, expires_at, delete_token) VALUES ('rlo123', ?, '', 2, '', ?, ?, '')",
    )
    .bind("invoice\u{202E}fdp.exe")
    .bind(now.to_rfc3339())
    .bind((now + ChronoDuration::hours(1)).to_rfc3339())
    .execute(&state.pool)
    .await
    .unwrap();

    assert_eq!(
        send(&app, get("/rlo123", JSON)).await.json()["filename"],
        "invoicefdp.exe"
    );
    let redirect = send(&app, get("/rlo123", BROWSER)).await;
    assert_eq!(
        redirect
            .header(header::LOCATION)
            .map(|url| url.ends_with("/rlo123/invoicefdp.exe")),
        Some(true)
    );
    let html = page(&app, "rlo123", "invoicefdp.exe").await;
    assert!(html.contains("<h2>invoicefdp.exe</h2>"));
    assert!(
        !html.contains('\u{202E}'),
        "the override must not reach the page"
    );
    let download = send(&app, get("/raw/rlo123", CURL)).await;
    let disposition = "attachment; filename=\"invoicefdp.exe\"; filename*=UTF-8''invoicefdp.exe";
    assert_eq!(
        download.header(header::CONTENT_DISPOSITION),
        Some(disposition)
    );
}

// ── Location ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn upload_reply_points_location_at_the_download_page() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);

    let reply = send(&app, put("/?name=a.txt", "hello")).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let page = reply.json()["download_page_url"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(reply.header(header::LOCATION), Some(page.as_str()));

    let reply = send(&app, put("/a.txt?output=plain", "hello")).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let text = reply.text();
    assert_eq!(reply.header(header::LOCATION), text.lines().next());
}

// ── OpenAPI contract ────────────────────────────────────────────────────────

const SPEC_SOURCE: &str = include_str!("openapi.json");
const SERVER_SOURCE: &str = include_str!("main.rs");
const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "patch", "head", "options", "trace",
];
// Pages for people and the browser plumbing behind them, outside the API;
// /static serves their assets
const HTML_ONLY: [(&str, &str); 10] = [
    ("/", "get"),
    ("/admin", "get"),
    ("/admin", "post"),
    ("/admin/delete/{code}", "post"),
    ("/delete/{code}", "get"),
    ("/delete/{code}", "post"),
    ("/manifest.webmanifest", "get"),
    ("/share", "get"),
    ("/share", "post"),
    ("/sw.js", "get"),
];
// Fixed paths that shadow /{code}: a PUT to them is /{code}'s upload
const SHADOWING_PATHS: [&str; 4] = ["/collections", "/manifest.webmanifest", "/share", "/sw.js"];
// Server faults no test can provoke
const UNPROVOKABLE: [&str; 2] = ["500", "503"];

fn production_source() -> &'static str {
    SERVER_SOURCE
        .split_once("\n#[cfg(test)]\nmod tests {")
        .expect("main.rs has its test module")
        .0
}

fn spec() -> Value {
    let spec: Value = serde_json::from_str(SPEC_SOURCE).expect("openapi.json parses");
    assert_eq!(spec["openapi"], "3.1.0");
    assert_strict_objects(&spec, "#");
    spec
}

// A schema that lets a field go missing or slip in would let a changed
// response through
fn assert_strict_objects(value: &Value, at: &str) {
    match value {
        Value::Object(map) => {
            if let Some(Value::Object(properties)) = map.get("properties") {
                assert_eq!(
                    map.get("additionalProperties"),
                    Some(&Value::Bool(false)),
                    "{at}"
                );
                let required: BTreeSet<&str> = map["required"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{at} lists no required fields"))
                    .iter()
                    .map(|name| name.as_str().unwrap())
                    .collect();
                let declared: BTreeSet<&str> = properties.keys().map(String::as_str).collect();
                assert_eq!(required, declared, "{at}: every property must be required");
            }
            for (key, child) in map {
                assert_strict_objects(child, &format!("{at}/{key}"));
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                assert_strict_objects(item, &format!("{at}/{index}"));
            }
        }
        _ => {}
    }
}

fn documented_operations(spec: &Value) -> BTreeSet<(String, String)> {
    let mut operations = BTreeSet::new();
    for (path, item) in spec["paths"].as_object().unwrap() {
        for method in item.as_object().unwrap().keys() {
            if METHODS.contains(&method.as_str()) {
                operations.insert((path.clone(), method.clone()));
            }
        }
    }
    operations
}

// (path, method) for every route build_router adds, read from its source:
// axum cannot list a Router's routes
fn routed_operations() -> BTreeSet<(String, String)> {
    let server = production_source();
    let body = server
        .split_once("fn build_router(")
        .expect("build_router exists")
        .1;
    let body = &body[..body.find("\n}\n").expect("build_router ends")];
    assert_eq!(
        server.matches(".route(").count(),
        body.matches(".route(").count(),
        "every route must be added in build_router, where this check reads them"
    );
    for hidden in [".merge(", ".nest(", ".route_service("] {
        assert!(
            !body.contains(hidden),
            "{hidden} adds routes this check cannot read"
        );
    }
    for (start, _) in body.match_indices(".nest_service(") {
        let path = body[start..].split('"').nth(1).unwrap();
        assert!(path.starts_with("/static"), "nested service at {path}");
    }

    let mut operations = BTreeSet::new();
    for (start, _) in body.match_indices(".route(") {
        let args = parenthesized(&body[start + ".route".len()..]);
        let path = args.split('"').nth(1).expect("route path literal");
        let methods = method_calls(args);
        assert!(!methods.is_empty(), "no methods found for {path}");
        for method in methods {
            operations.insert((path.to_string(), method));
        }
    }
    assert!(operations.len() >= 10, "found only {operations:?}");
    operations
}

// The text inside the parentheses that open `text`
fn parenthesized(text: &str) -> &str {
    let mut depth = 0;
    for (index, ch) in text.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &text[1..index];
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced parentheses in build_router");
}

// HTTP methods among the calls in a route's MethodRouter expression,
// e.g. get(upload_page).put(upload_handler)
fn method_calls(expression: &str) -> Vec<String> {
    let mut methods = Vec::new();
    for (open, _) in expression.match_indices('(') {
        let before = &expression[..open];
        let start = before
            .rfind(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .map_or(0, |index| index + 1);
        let call = &before[start..];
        let method = call.strip_suffix("_service").unwrap_or(call);
        assert!(
            method != "any",
            "{call}() routes every method; list them so the spec check sees them"
        );
        if METHODS.contains(&method) {
            methods.push(method.to_string());
        }
    }
    methods
}

#[test]
fn every_route_is_in_the_openapi_spec() {
    let spec = spec();
    let documented = documented_operations(&spec);
    let html_only: BTreeSet<(String, String)> = HTML_ONLY
        .iter()
        .map(|(path, method)| (path.to_string(), method.to_string()))
        .collect();
    assert!(
        documented.is_disjoint(&html_only),
        "HTML_ONLY lists a documented operation"
    );

    let routed: BTreeSet<_> = routed_operations()
        .into_iter()
        .filter(|(path, _)| path != "/static" && !path.starts_with("/static/"))
        .map(|(path, method)| {
            if method == "put" && SHADOWING_PATHS.contains(&path.as_str()) {
                ("/{code}".to_string(), method)
            } else {
                (path, method)
            }
        })
        .collect();
    let expected: BTreeSet<_> = documented.union(&html_only).cloned().collect();
    assert!(
        routed == expected,
        "routed but not in openapi.json: {:?}\nin openapi.json but not routed: {:?}",
        routed.difference(&expected).collect::<Vec<_>>(),
        expected.difference(&routed).collect::<Vec<_>>(),
    );
}

// Every error goes through a helper called as (…, StatusCode::X, "CODE", "message")
fn emitted_error_codes() -> BTreeSet<String> {
    let source = production_source();
    let mut codes = BTreeSet::new();
    for (start, _) in source.match_indices("StatusCode::") {
        let rest = source[start + "StatusCode::".len()..]
            .trim_start_matches(|ch: char| ch.is_ascii_uppercase() || ch == '_');
        let Some(rest) = rest.trim_start().strip_prefix(',') else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let literal = &rest[..rest.find('"').unwrap()];
        if !literal.is_empty()
            && literal
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch == '_')
        {
            codes.insert(literal.to_string());
        }
    }
    assert!(
        codes.len() >= 15,
        "found only {codes:?}: did the error helpers' arguments move?"
    );
    codes
}

#[test]
fn the_spec_lists_every_error_code_the_server_sends() {
    let spec = spec();
    let documented: BTreeSet<String> = spec["components"]["schemas"]["ErrorCode"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|code| code.as_str().unwrap().to_string())
        .collect();
    let emitted = emitted_error_codes();
    assert!(
        emitted == documented,
        "sent but not in ErrorCode: {:?}\nin ErrorCode but never sent: {:?}",
        emitted.difference(&documented).collect::<Vec<_>>(),
        documented.difference(&emitted).collect::<Vec<_>>(),
    );
}

struct Contract {
    spec: Value,
    // "method path status [media type]" of every response checked so far
    checked: BTreeSet<String>,
}

impl Contract {
    fn new() -> Contract {
        Contract {
            spec: spec(),
            checked: BTreeSet::new(),
        }
    }

    fn resolve<'a>(&'a self, value: &'a Value) -> &'a Value {
        match value.get("$ref").and_then(Value::as_str) {
            Some(reference) => {
                let target = reference.strip_prefix('#').expect("local $ref");
                let target = self
                    .spec
                    .pointer(target)
                    .unwrap_or_else(|| panic!("{reference} resolves"));
                self.resolve(target)
            }
            None => value,
        }
    }

    fn documented(&self) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        for (path, method) in documented_operations(&self.spec) {
            let responses = self.spec["paths"][&path][&method]["responses"]
                .as_object()
                .unwrap();
            for (status, response) in responses {
                if UNPROVOKABLE.contains(&status.as_str()) {
                    continue;
                }
                match self
                    .resolve(response)
                    .get("content")
                    .and_then(Value::as_object)
                {
                    None => {
                        keys.insert(format!("{method} {path} {status}"));
                    }
                    Some(content) => {
                        for media_type in content.keys() {
                            keys.insert(format!("{method} {path} {status} {media_type}"));
                        }
                    }
                }
            }
        }
        keys
    }

    fn validate(&self, schema: &Value, instance: &Value, context: &str) {
        // The spec's components ride along so its $refs resolve
        let mut schema = schema.clone();
        if let Value::Object(map) = &mut schema {
            map.insert("components".to_string(), self.spec["components"].clone());
        }
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .should_validate_formats(true)
            .build(&schema)
            .unwrap_or_else(|error| panic!("{context}: invalid schema: {error}"));
        let errors: Vec<String> = validator
            .iter_errors(instance)
            .map(|error| error.to_string())
            .collect();
        assert!(
            errors.is_empty(),
            "{context}: {instance} breaks the spec: {errors:#?}"
        );
    }

    // Sends a request for the spec operation (path, its method) and checks
    // the reply's status, media type, body and headers against the spec
    async fn check(&mut self, app: &Router, path: &str, request: Request<Body>) -> Reply {
        let method = request.method().as_str().to_ascii_lowercase();
        let uri = request.uri().to_string();
        let reply = send(app, request).await;
        let status = reply.status.as_str();
        let mut key = format!("{method} {path} {status}");
        let documented = &self.spec["paths"][path][&method]["responses"][status];
        assert!(
            documented.is_object(),
            "{key} ({uri}) is not in the spec: {:?}",
            reply.text()
        );
        let documented = self.resolve(documented);

        match documented.get("content") {
            None => assert!(reply.body.is_empty(), "{key}: the spec gives it no body"),
            Some(content) => {
                let media_type = reply
                    .media_type()
                    .unwrap_or_else(|| panic!("{key}: no Content-Type"));
                let media = &content[media_type];
                assert!(media.is_object(), "{key}: {media_type} is not in the spec");
                if let Some(schema) = media.get("schema") {
                    let instance = match media_type {
                        "application/json" => reply.json(),
                        _ => Value::String(reply.text()),
                    };
                    self.validate(schema, &instance, &key);
                }
                key = format!("{key} {media_type}");
            }
        }

        if let Some(headers) = documented.get("headers").and_then(Value::as_object) {
            for (name, header) in headers {
                let header = self.resolve(header);
                match reply.header(name.as_str()) {
                    Some(value) => {
                        let context = format!("{key} {name}");
                        self.validate(
                            &header["schema"],
                            &Value::String(value.to_string()),
                            &context,
                        );
                    }
                    None => assert!(header["required"] != true, "{key}: no {name} header"),
                }
            }
        }
        self.checked.insert(key);
        reply
    }
}

#[tokio::test]
async fn responses_match_the_openapi_spec() {
    let mut contract = Contract::new();
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let mut locked = state.clone();
    locked.config.upload_token = Some("secret".to_string());
    let mut limited = state.clone();
    limited.upload_limiter = RateLimiter::new(1);
    limited.lookup_limiter = RateLimiter::new(1);
    let mut full = state.clone();
    full.config.max_total_storage = Some(1);
    let (locked, limited, full) = (test_app(locked), test_app(limited), test_app(full));
    send(&limited, put("/?name=a.txt", "x")).await; // spends the one upload
    send(&limited, get("/nope42", CURL)).await; // spends the one lookup

    let created = contract
        .check(
            &app,
            "/collections",
            request(Method::POST, "/collections", &[], ""),
        )
        .await;
    let collection = created.json()["code"].as_str().unwrap().to_string();
    let collection_token = created.json()["delete_token"].as_str().unwrap().to_string();
    let (lapsed, lapsed_token) = collect(&app, "").await;
    expire_collection(&state, &lapsed).await;
    contract
        .check(
            &app,
            "/collections",
            request(Method::POST, "/collections?expires=soon", &[], ""),
        )
        .await;
    contract
        .check(
            &locked,
            "/collections",
            request(Method::POST, "/collections", &[], ""),
        )
        .await;
    contract
        .check(
            &limited,
            "/collections",
            request(Method::POST, "/collections", &[], ""),
        )
        .await;

    let mut code = String::new();
    for (path, uri) in [("/", "/?name=a.txt"), ("/{code}", "/a.txt?name=")] {
        for output in ["", "&output=plain"] {
            let uri = format!("{uri}{output}");
            let reply = contract.check(&app, path, put(&uri, "hello")).await;
            assert_eq!(reply.status, StatusCode::CREATED);
            if output.is_empty() {
                code = reply.json()["code"].as_str().unwrap().to_string();
            }
            contract.check(&app, path, put(&uri, "")).await;
            let too_large = request(Method::PUT, &uri, &[("content-length", "99999999")], "x");
            contract.check(&app, path, too_large).await;
            contract.check(&locked, path, put(&uri, "hello")).await;
            contract.check(&limited, path, put(&uri, "hello")).await;
            contract.check(&full, path, put(&uri, "hello")).await;

            let join = |collection: &str, token: &str| {
                let headers = [("content-length", "5"), ("x-collection-token", token)];
                request(
                    Method::PUT,
                    &format!("{uri}&collection={collection}"),
                    &headers,
                    "hello",
                )
            };
            let joined = contract
                .check(&app, path, join(&collection, &collection_token))
                .await;
            assert_eq!(joined.status, StatusCode::CREATED);
            contract
                .check(&app, path, join("nope42", &collection_token))
                .await;
            contract
                .check(&app, path, join(&lapsed, &lapsed_token))
                .await;
            let unproven = format!("{uri}&collection={collection}");
            contract.check(&app, path, put(&unproven, "hello")).await;
        }
    }

    let (expired, _) = upload_for_delete(&state).await;
    expire(&state, &expired).await;
    for path in ["/raw/{code}", "/raw/{code}/{filename}"] {
        let uri = fill(path, &code);
        let reply = contract.check(&app, path, get(&uri, CURL)).await;
        let etag = reply.header(header::ETAG).unwrap().to_string();
        contract
            .check(
                &app,
                path,
                request(Method::GET, &uri, &[("range", "bytes=0-1")], ""),
            )
            .await;
        contract
            .check(
                &app,
                path,
                request(Method::GET, &uri, &[("if-none-match", etag.as_str())], ""),
            )
            .await;
        for accept in [JSON, CURL] {
            contract
                .check(&app, path, get(&fill(path, "nope42"), accept))
                .await;
            contract
                .check(&app, path, get(&fill(path, &expired), accept))
                .await;
            let mismatch = [("accept", accept), ("if-match", "\"nope\"")];
            contract
                .check(&app, path, request(Method::GET, &uri, &mismatch, ""))
                .await;
            let past_the_end = [("accept", accept), ("range", "bytes=100-")];
            contract
                .check(&app, path, request(Method::GET, &uri, &past_the_end, ""))
                .await;
            contract.check(&limited, path, get(&uri, accept)).await;
        }
    }

    for (name, bytes, _) in inline_samples() {
        let code = share(&app, name, bytes).await;
        for path in ["/raw/{code}", "/raw/{code}/{filename}"] {
            let uri = format!(
                "{}?inline=1",
                path.replace("{code}", &code).replace("{filename}", name)
            );
            contract.check(&app, path, get(&uri, BROWSER)).await;
            contract
                .check(
                    &app,
                    path,
                    request(Method::GET, &uri, &[("range", "bytes=0-1")], ""),
                )
                .await;
        }
    }

    contract
        .check(&app, "/{code}", get(&format!("/{collection}"), JSON))
        .await;
    contract
        .check(&app, "/{code}", get(&format!("/{collection}"), BROWSER))
        .await;
    contract
        .check(
            &app,
            "/{code}/{filename}",
            get(&format!("/{collection}/a.txt"), BROWSER),
        )
        .await;
    contract
        .check(
            &app,
            "/zip/{code}",
            get(&format!("/zip/{collection}"), CURL),
        )
        .await;
    let zip_uri = format!("/zip/{collection}");
    contract
        .check(
            &app,
            "/zip/{code}",
            request(Method::GET, &zip_uri, &[("range", "bytes=10-")], ""),
        )
        .await;
    for accept in [JSON, CURL] {
        let past_the_end = [("accept", accept), ("range", "bytes=99999999-")];
        contract
            .check(
                &app,
                "/zip/{code}",
                request(Method::GET, &zip_uri, &past_the_end, ""),
            )
            .await;
    }
    for accept in [JSON, CURL] {
        contract
            .check(&app, "/zip/{code}", get("/zip/nope42", accept))
            .await;
        contract
            .check(&app, "/zip/{code}", get(&format!("/zip/{lapsed}"), accept))
            .await;
        contract
            .check(
                &limited,
                "/zip/{code}",
                get(&format!("/zip/{collection}"), accept),
            )
            .await;
    }

    for path in ["/{code}", "/{code}/{filename}"] {
        contract
            .check(&app, path, get(&fill(path, &code), JSON))
            .await;
        // A redirect from /{code}; the page itself under the stored name
        contract
            .check(&app, path, get(&fill(path, &code), BROWSER))
            .await;
        if path == "/{code}/{filename}" {
            contract
                .check(&app, path, get(&format!("/{code}/wrong.txt"), BROWSER))
                .await;
        }
        for accept in [JSON, BROWSER] {
            contract
                .check(&app, path, get(&fill(path, "nope42"), accept))
                .await;
            contract
                .check(&app, path, get(&fill(path, &expired), accept))
                .await;
            contract
                .check(&limited, path, get(&fill(path, &code), accept))
                .await;
        }
    }

    for path in ["/{code}", "/delete/{code}"] {
        let (victim, token) = upload_for_delete(&state).await;
        let uri = fill(path, &victim);
        contract
            .check(&app, path, request(Method::DELETE, &uri, &[], ""))
            .await;
        let with_token = format!("{uri}?token={token}");
        contract
            .check(&app, path, request(Method::DELETE, &with_token, &[], ""))
            .await;
        contract
            .check(&app, path, request(Method::DELETE, &with_token, &[], ""))
            .await;
    }

    contract
        .check(&app, "/healthz", get("/healthz", CURL))
        .await;
    let reply = contract
        .check(&app, "/openapi.json", get("/openapi.json", CURL))
        .await;
    assert_eq!(
        reply.json(),
        contract.spec,
        "GET /openapi.json serves openapi.json"
    );

    let documented = contract.documented();
    assert!(
        contract.checked == documented,
        "documented but not exercised: {:#?}\nexercised but not documented: {:#?}",
        documented.difference(&contract.checked).collect::<Vec<_>>(),
        contract.checked.difference(&documented).collect::<Vec<_>>(),
    );
}
