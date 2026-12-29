// The rate limits as a client meets them: only lookups that find nothing
// spend from the lookup bucket, and a refused upload's body is read before
// the reply so browsers see it.

use super::api_tests::{BROWSER, CURL, JSON, get, put, request, send};
use super::collection_tests::{collect, join};
use super::media::tests::PNG_1X1;
use super::tests::{test_app, test_state, upload_for_delete};
use super::*;
use axum::body::Bytes;
use std::sync::atomic::{AtomicU64, Ordering};

const DEFAULT_LOOKUPS_PER_MIN: u32 = 60;

#[tokio::test]
async fn finding_what_was_asked_for_spends_no_lookups() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    let (code, _) = upload_for_delete(&state).await;
    state.lookup_limiter = RateLimiter::new(2);
    let app = test_app(state);

    for round in 0..10 {
        for (uri, accept) in [
            (format!("/{code}"), JSON),
            (format!("/{code}/victim.txt"), BROWSER),
            (format!("/raw/{code}/victim.txt"), CURL),
        ] {
            assert_eq!(
                send(&app, get(&uri, accept)).await.status,
                StatusCode::OK,
                "round {round}: {uri}"
            );
        }
        let resume = request(
            Method::GET,
            &format!("/raw/{code}"),
            &[("range", "bytes=4-")],
            "",
        );
        assert_eq!(
            send(&app, resume).await.status,
            StatusCode::PARTIAL_CONTENT,
            "round {round}"
        );
    }
}

#[tokio::test]
async fn a_25_image_collection_viewed_three_times_at_the_default_limit_shows_every_thumbnail() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let (code, token) = collect(&app, "").await;
    for index in 0..25 {
        join(&app, &code, &token, &format!("photo-{index}.png"), PNG_1X1).await;
    }
    state.lookup_limiter = RateLimiter::new(DEFAULT_LOOKUPS_PER_MIN);
    let app = test_app(state);

    for view in 1..=3 {
        let page = send(&app, get(&format!("/{code}"), BROWSER)).await;
        assert_eq!(page.status, StatusCode::OK, "view {view}");
        let html = page.text();
        let thumbnails: Vec<&str> = html
            .match_indices(r#"<img class="tile-face" src=""#)
            .map(|(at, tag)| html[at + tag.len()..].split('"').next().unwrap())
            .collect();
        assert_eq!(thumbnails.len(), 25, "view {view}");
        for src in thumbnails {
            let reply = send(&app, get(src, BROWSER)).await;
            assert_eq!(reply.status, StatusCode::OK, "view {view}: {src}");
            assert_eq!(reply.media_type(), Some("image/png"));
        }
    }
}

#[tokio::test]
async fn misses_still_run_out_at_the_limit_and_then_hits_wait_too() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    let (code, _) = upload_for_delete(&state).await;
    let (expired, _) = upload_for_delete(&state).await;
    super::api_tests::expire(&state, &expired).await;
    state.lookup_limiter = RateLimiter::new(3);
    let app = test_app(state);

    // 404s and 410s spend alike, whichever lookup finds nothing
    let misses = [
        ("/nope42".to_string(), StatusCode::NOT_FOUND),
        (format!("/raw/{expired}"), StatusCode::GONE),
    ];
    for (uri, status) in misses.iter().chain(&misses[..1]) {
        assert_eq!(send(&app, get(uri, CURL)).await.status, *status, "{uri}");
    }
    for uri in [
        "/nope43".to_string(),
        format!("/{code}"),
        format!("/raw/{code}"),
        "/zip/nope44".to_string(),
    ] {
        let reply = send(&app, get(&uri, CURL)).await;
        assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS, "{uri}");
        assert_eq!(
            reply.header(header::RETRY_AFTER),
            Some("20"),
            "3 a minute is one every 20 seconds"
        );
    }
}

#[test]
fn checking_spends_nothing_and_a_burst_of_misses_runs_into_debt() {
    let limiter = RateLimiter::new(60).unwrap(); // one a second
    let start = Instant::now();
    for _ in 0..100 {
        assert!(limiter.check_at("ip", start).is_ok());
    }
    // Ten lookups that each passed the check, then all missed
    for _ in 0..10 {
        limiter.charge_at("ip", start);
    }
    assert!(limiter.check_at("ip", start).is_ok(), "50 left");
    for _ in 0..55 {
        limiter.charge_at("ip", start);
    }
    let wait = limiter.check_at("ip", start).unwrap_err();
    assert!(
        (wait.as_secs_f64() - 6.0).abs() < 1e-6,
        "5 in debt and 1 to spare is 6 seconds: {wait:?}"
    );
    assert!(
        limiter
            .check_at("ip", start + Duration::from_secs(6))
            .is_ok()
    );
}

// ── A refused upload's body ─────────────────────────────────────────────────

const BODY_CHUNKS: u64 = 64;
const CHUNK: usize = 16 * 1024;

// A body that counts the bytes the server pulls from it
fn counted_body() -> (Body, Arc<AtomicU64>) {
    let read = Arc::new(AtomicU64::new(0));
    let counter = read.clone();
    let chunks = futures_util::stream::iter(0..BODY_CHUNKS).map(move |_| {
        counter.fetch_add(CHUNK as u64, Ordering::SeqCst);
        Ok::<_, std::io::Error>(Bytes::from_static(&[0; CHUNK]))
    });
    (Body::from_stream(chunks), read)
}

fn with_1k_size_limit(state: &AppState) -> AppState {
    let mut small = state.clone();
    small.config.max_file_size = 1024;
    small
}

fn upload_of(uri: &str, body: Body, headers: &[(&str, &str)]) -> Request<Body> {
    let mut request =
        Request::put(uri).header("content-length", (BODY_CHUNKS * CHUNK as u64).to_string());
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(body).unwrap()
}

#[tokio::test]
async fn a_refused_upload_is_read_before_the_reply_so_browsers_see_it() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let (collection, _) = collect(&test_app(state.clone()), "").await;
    let mut limited = state.clone();
    limited.upload_limiter = RateLimiter::new(1);
    send(&test_app(limited.clone()), put("/?name=a.txt", "x")).await; // spends the one upload
    let mut locked = state.clone();
    locked.config.upload_token = Some("secret".to_string());
    let open = test_app(state.clone());
    let joining = format!("/?name=a.txt&collection={collection}");

    let size = BODY_CHUNKS * CHUNK as u64;
    for (app, uri, status, code, read) in [
        (
            &test_app(limited.clone()),
            "/?name=a.txt",
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            size,
        ),
        (
            &test_app(locked.clone()),
            "/?name=a.txt",
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            size,
        ),
        // Read only up to the size limit, so no refused body can hold the
        // connection: here the first chunk already passes it
        (
            &test_app(with_1k_size_limit(&state)),
            "/?name=a.txt",
            StatusCode::PAYLOAD_TOO_LARGE,
            "FILE_TOO_LARGE",
            CHUNK as u64,
        ),
        (
            &test_app(with_1k_size_limit(&limited)),
            "/?name=a.txt",
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            CHUNK as u64,
        ),
        (
            &test_app(with_1k_size_limit(&locked)),
            "/?name=a.txt",
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            CHUNK as u64,
        ),
        (
            &open,
            joining.as_str(),
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            size,
        ),
        (
            &open,
            "/?name=a.txt&collection=nope42",
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            size,
        ),
        (
            &open,
            "/?name=a.txt&expires=soon",
            StatusCode::BAD_REQUEST,
            "EXPIRY_INVALID",
            size,
        ),
    ] {
        let (body, pulled) = counted_body();
        send(app, upload_of(uri, body, &[]))
            .await
            .assert_json_error(status, code);
        assert_eq!(pulled.load(Ordering::SeqCst), read, "{status} {uri}");

        // curl's Expect: 100-continue waits for this reply before sending
        let (body, pulled) = counted_body();
        let waiting = upload_of(uri, body, &[("expect", "100-continue")]);
        send(app, waiting).await.assert_json_error(status, code);
        assert_eq!(
            pulled.load(Ordering::SeqCst),
            0,
            "{status} {uri}, Expect: 100-continue"
        );
    }
}

#[tokio::test]
async fn a_refused_upload_that_stops_arriving_is_answered_once_it_goes_quiet() {
    let tmp = tempfile::tempdir().unwrap();
    let mut locked = test_state(tmp.path()).await;
    locked.config.upload_token = Some("secret".to_string());
    let app = test_app(locked);
    let stalled = futures_util::stream::once(async {
        Ok::<_, std::io::Error>(Bytes::from_static(&[0; CHUNK]))
    })
    .chain(futures_util::stream::pending());
    tokio::time::pause(); // the idle wait then passes as soon as nothing else can run
    let started = tokio::time::Instant::now();
    let reply = tokio::time::timeout(
        DRAIN_IDLE * 2,
        send(
            &app,
            upload_of("/?name=a.txt", Body::from_stream(stalled), &[]),
        ),
    )
    .await
    .expect("lets a sender that went quiet go");
    reply.assert_json_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
    assert!(started.elapsed() >= DRAIN_IDLE);
}
