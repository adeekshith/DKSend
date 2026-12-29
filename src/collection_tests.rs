// Collections as a client sees them: creating one, joining files to it with
// its delete token, its page, JSON and zip, deleting it, expiry and cleanup,
// the shared code namespace and the rate limit's Retry-After.

use super::api_tests::{BROWSER, CURL, JSON, Reply, expire, get, put, request, send, share};
use super::media::tests::{PNG_1X1, inline_samples};
use super::tests::{stored_file_count, test_app, test_config, test_state};
use super::*;
use axum::body::Bytes;
use serde_json::Value;
use std::io::Read as _;

const ELF: &[u8] = b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x03\x00\x3e\x00";

// Creates a collection with `query` (e.g. "?expires=1h") and returns its code
// and delete token
pub(crate) async fn collect(app: &Router, query: &str) -> (String, String) {
    let reply = send(
        app,
        request(Method::POST, &format!("/collections{query}"), &[], ""),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text());
    let created = reply.json();
    (text(&created["code"]), text(&created["delete_token"]))
}

pub(crate) async fn expire_collection(state: &AppState, code: &str) {
    let past = (Utc::now() - ChronoDuration::minutes(1)).to_rfc3339();
    for table in ["collections", "uploads"] {
        let column = if table == "collections" {
            "code"
        } else {
            "collection"
        };
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE {table} SET expires_at = ? WHERE {column} = ?"
        )))
        .bind(&past)
        .bind(code)
        .execute(&state.pool)
        .await
        .unwrap();
    }
}

fn text(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or_else(|| panic!("{value} is not a string"))
        .to_string()
}

fn join_request(collection: &str, token: Option<&str>, name: &str, body: &[u8]) -> Request<Body> {
    let mut request = Request::put(format!(
        "/?name={}&collection={collection}",
        urlencoding::encode(name)
    ))
    .header("content-length", body.len().to_string());
    if let Some(token) = token {
        request = request.header("x-collection-token", token);
    }
    request.body(Body::from(body.to_vec())).unwrap()
}

// Uploads `body` as `name` into the collection and returns the upload reply
pub(crate) async fn join(
    app: &Router,
    collection: &str,
    token: &str,
    name: &str,
    body: &[u8],
) -> Value {
    let reply = send(app, join_request(collection, Some(token), name, body)).await;
    assert_eq!(
        reply.status,
        StatusCode::CREATED,
        "{name}: {}",
        reply.text()
    );
    reply.json()
}

async fn listing(app: &Router, code: &str) -> Value {
    let reply = send(app, get(&format!("/{code}"), JSON)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply.json()
}

fn names(listing: &Value) -> Vec<String> {
    listing["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| text(&file["filename"]))
        .collect()
}

async fn download_all(app: &Router, code: &str) -> Reply {
    let reply = send(app, get(&format!("/zip/{code}"), CURL)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply
}

fn unzip(reply: &Reply) -> ::zip::ZipArchive<std::io::Cursor<Bytes>> {
    ::zip::ZipArchive::new(std::io::Cursor::new(reply.body.clone()))
        .expect("a zip the zip crate reads")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn locked(state: &AppState) -> Router {
    let mut locked = state.clone();
    locked.config.upload_token = Some("secret".to_string());
    test_app(locked)
}

// ── Creating ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_collection_is_created_with_links_a_token_and_the_default_expiry() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);

    let reply = send(&app, request(Method::POST, "/collections", &[], "")).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text());
    let created = reply.json();
    let code = text(&created["code"]);
    let token = text(&created["delete_token"]);
    assert_eq!(created["success"], true);
    assert!((6..=8).contains(&code.len()), "{code}");
    assert_eq!(created["page_url"], format!("http://localhost:3000/{code}"));
    assert_eq!(
        created["zip_url"],
        format!("http://localhost:3000/zip/{code}")
    );
    assert_eq!(
        created["delete_url"],
        format!("http://localhost:3000/delete/{code}?token={token}")
    );
    assert!(
        token.len() == 32 && token.chars().all(|ch| ch.is_ascii_alphanumeric()),
        "{token}"
    );
    assert_eq!(created["warning"], Value::Null);
    let lifetime = created["expires_in_seconds"].as_i64().unwrap();
    assert!(
        (3595..=3600).contains(&lifetime),
        "DEFAULT_EXPIRY is 1h in tests: {lifetime}"
    );
    assert_eq!(reply.header(header::LOCATION), created["page_url"].as_str());

    let info = listing(&app, &code).await;
    assert_eq!(info["code"], code);
    assert_eq!(info["files"], serde_json::json!([]));
    assert_eq!(info["expires_at"], created["expires_at"]);
}

#[tokio::test]
async fn a_collections_expiry_is_parsed_and_clamped_like_an_uploads() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);

    // The test server allows 5 minutes to 1 day
    for (expires, lifetime, warning) in [
        ("10m", 600, None),
        ("2h", 7200, None),
        ("1m", 300, Some("Expiry was below minimum; adjusted to 5m.")),
        (
            "30d",
            86400,
            Some("Expiry exceeded maximum; adjusted to 1d."),
        ),
    ] {
        let reply = send(
            &app,
            request(
                Method::POST,
                &format!("/collections?expires={expires}"),
                &[],
                "",
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{expires}");
        let created = reply.json();
        let seconds = created["expires_in_seconds"].as_i64().unwrap();
        assert!(
            (lifetime - 5..=lifetime).contains(&seconds),
            "{expires}: {seconds}"
        );
        assert_eq!(created["warning"].as_str(), warning, "{expires}");
    }
    for expires in ["soon", "5w", "%E2%80%AE1h"] {
        let reply = send(
            &app,
            request(
                Method::POST,
                &format!("/collections?expires={expires}"),
                &[],
                "",
            ),
        )
        .await;
        reply.assert_json_error(StatusCode::BAD_REQUEST, "EXPIRY_INVALID");
    }
}

#[tokio::test]
async fn creating_a_collection_needs_the_upload_token_when_the_server_has_one() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = locked(&state);

    for headers in [
        vec![],
        vec![("x-upload-token", "wrong")],
        vec![("authorization", "Bearer wrong")],
    ] {
        let reply = send(&app, request(Method::POST, "/collections", &headers, "")).await;
        reply.assert_json_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
    }
    for headers in [
        vec![("x-upload-token", "secret")],
        vec![("authorization", "Bearer secret")],
    ] {
        let reply = send(&app, request(Method::POST, "/collections", &headers, "")).await;
        assert_eq!(
            reply.status,
            StatusCode::CREATED,
            "{headers:?}: {}",
            reply.text()
        );
    }
}

// ── Joining ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn only_the_collections_own_delete_token_adds_a_file_to_it() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let (code, token) = collect(&app, "").await;
    let (_, other_token) = collect(&app, "").await;
    let (_, file_token) = upload_for_delete_token(&app).await;

    for proof in [
        None,
        Some("wrong"),
        Some(other_token.as_str()),
        Some(file_token.as_str()),
        Some(""),
    ] {
        let reply = send(&app, join_request(&code, proof, "a.txt", b"hello")).await;
        reply.assert_json_error(StatusCode::FORBIDDEN, "FORBIDDEN");
    }
    let plain = Request::put(format!("/?name=a.txt&output=plain&collection={code}"))
        .header("content-length", "5")
        .body(Body::from("hello"))
        .unwrap();
    let reply = send(&app, plain).await;
    reply.assert_not_json_error(StatusCode::FORBIDDEN, Some("text/plain"));
    let reply = send(
        &app,
        join_request("nope42", Some(&token), "a.txt", b"hello"),
    )
    .await;
    reply.assert_json_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    assert_eq!(
        stored_file_count(&state),
        1,
        "only the standalone file was stored"
    );
    assert_eq!(names(&listing(&app, &code).await), Vec::<String>::new());

    let joined = join(&app, &code, &token, "a.txt", b"hello").await;
    assert_eq!(joined["filename"], "a.txt");
    assert_ne!(joined["code"], code, "a file keeps a code of its own");
    assert_eq!(names(&listing(&app, &code).await), ["a.txt"]);
}

async fn upload_for_delete_token(app: &Router) -> (String, String) {
    let reply = send(app, put("/?name=alone.txt", "alone")).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    (
        text(&reply.json()["code"]),
        text(&reply.json()["delete_token"]),
    )
}

#[tokio::test]
async fn a_file_in_a_collection_expires_with_it_whatever_it_asks() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "?expires=2h").await;
    let expires_at = listing(&app, &code).await["expires_at"].clone();

    let plain = join(&app, &code, &token, "a.txt", b"one").await;
    assert_eq!(plain["expires_at"], expires_at);
    let request = Request::put(format!("/?name=b.txt&expires=5m&collection={code}"))
        .header("content-length", "3")
        .header("x-collection-token", &token)
        .body(Body::from("two"))
        .unwrap();
    let reply = send(&app, request).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    assert_eq!(
        reply.json()["expires_at"],
        expires_at,
        "?expires= is not read for a member"
    );
    assert_eq!(reply.json()["warning"], Value::Null);
}

#[tokio::test]
async fn joining_still_needs_the_upload_token_when_the_server_has_one() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let (code, token) = collect(&test_app(state.clone()), "").await;
    let app = locked(&state);

    let reply = send(&app, join_request(&code, Some(&token), "a.txt", b"hello")).await;
    reply.assert_json_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
    let mut request = join_request(&code, Some(&token), "a.txt", b"hello");
    request
        .headers_mut()
        .insert("x-upload-token", "secret".parse().unwrap());
    assert_eq!(send(&app, request).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_failed_file_does_not_block_the_next() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "").await;

    join(&app, &code, &token, "first.txt", b"first").await;
    let reply = send(&app, join_request(&code, Some(&token), "empty.txt", b"")).await;
    reply.assert_json_error(StatusCode::BAD_REQUEST, "FILE_EMPTY");
    let too_large = vec![0; 1024 * 1024 + 1];
    let reply = send(
        &app,
        join_request(&code, Some(&token), "huge.bin", &too_large),
    )
    .await;
    reply.assert_json_error(StatusCode::PAYLOAD_TOO_LARGE, "FILE_TOO_LARGE");
    join(&app, &code, &token, "last.txt", b"last").await;
    assert_eq!(
        names(&listing(&app, &code).await),
        ["first.txt", "last.txt"]
    );
}

#[tokio::test]
async fn nothing_joins_an_expired_collection() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let (code, token) = collect(&app, "").await;
    join(&app, &code, &token, "a.txt", b"hello").await;
    expire_collection(&state, &code).await;

    let reply = send(&app, join_request(&code, Some(&token), "b.txt", b"hello")).await;
    reply.assert_json_error(StatusCode::GONE, "EXPIRED");
    assert_eq!(stored_file_count(&state), 1);
}

// The check before the body is read passes, then the collection goes while
// the file streams in: its insert must refuse it, not leave it behind
#[tokio::test]
async fn a_collection_deleted_while_a_file_streams_in_refuses_it() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let (code, token) = collect(&app, "").await;

    let (chunks, received) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
    let body = futures_util::stream::unfold(received, |mut received| async {
        received.recv().await.map(|chunk| (chunk, received))
    });
    let streaming = Request::put(format!("/?name=late.txt&collection={code}"))
        .header("x-collection-token", &token)
        .body(Body::from_stream(body))
        .unwrap();
    let upload = tokio::spawn({
        let app = app.clone();
        async move { send(&app, streaming).await }
    });
    // With room for one chunk, the second send returns once the handler has
    // taken the first: it is past the check and streaming
    for chunk in ["first ", "second"] {
        chunks.send(Ok(Bytes::from(chunk))).await.unwrap();
    }
    let delete = format!("/{code}?token={token}");
    assert_eq!(
        send(&app, request(Method::DELETE, &delete, &[], ""))
            .await
            .status,
        StatusCode::OK
    );
    drop(chunks);

    let reply = upload.await.unwrap();
    reply.assert_json_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    assert_eq!(stored_file_count(&state), 0, "the refused file is not kept");
}

// ── Its page and JSON ───────────────────────────────────────────────────────

#[tokio::test]
async fn the_collection_page_shows_each_file_as_a_tile() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "").await;
    let pdf = inline_samples()
        .into_iter()
        .find(|(name, _, _)| *name == "doc.pdf")
        .unwrap()
        .1;
    let mut files = Vec::new();
    for (name, body) in [
        ("pixel.png", PNG_1X1),
        ("doc.pdf", pdf),
        ("notes.txt", b"hello".as_slice()),
        ("tool", ELF),
        ("<b>bold</b>.md", b"# hi".as_slice()),
    ] {
        files.push((
            name,
            text(&join(&app, &code, &token, name, body).await["code"]),
        ));
    }

    let reply = send(&app, get(&format!("/{code}"), BROWSER)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.media_type(), Some("text/html"));
    let html = reply.text();
    let total = human_size((PNG_1X1.len() + pdf.len() + 5 + ELF.len() + 4) as u64);
    assert!(html.contains("<h2>5 files</h2>"), "{html}");
    assert!(
        html.contains(&format!(
            r#"<span class="meta-fact">{total}</span>&nbsp;· "#
        )),
        "{html}"
    );
    assert!(
        html.contains("<span class=\"meta-fact expiry\">expires in 59 minutes</span>"),
        "{html}"
    );
    let zip_url = format!("http://localhost:3000/zip/{code}");
    assert!(html.contains(&format!(
        r#"<a class="btn btn-primary" href="{zip_url}">Download all (.zip)</a>"#
    )));
    assert_eq!(html.matches("<li>").count(), 5);

    let png = &files[0].1;
    let thumbnail = tile(&html, &format!("/{png}/pixel.png"));
    let img = format!(
        r#"<img class="tile-face" src="/raw/{png}/pixel.png?inline=1" alt="" width="160" height="160" loading="lazy" decoding="async">"#
    );
    assert!(thumbnail.contains(&img), "{thumbnail}");
    assert!(
        thumbnail.contains(r#"<span class="tile-name">pixel.png</span>"#),
        "{thumbnail}"
    );
    let size = format!(
        r#"<span class="tile-size">{}</span>"#,
        human_size(PNG_1X1.len() as u64)
    );
    assert!(thumbnail.contains(&size), "{thumbnail}");
    assert_eq!(
        html.matches("<img").count(),
        1,
        "only the image gets a thumbnail"
    );
    for ((_, file), (path, kind)) in files[1..].iter().zip([
        ("doc.pdf", "PDF document"),
        ("notes.txt", "TXT file"),
        ("tool", "Linux program"),
        ("%3Cb%3Ebold%3C%2Fb%3E.md", "MD file"),
    ]) {
        let tile = tile(&html, &format!("/{file}/{path}"));
        assert!(
            tile.contains(&format!(
                r#"<span class="tile-face tile-kind">{kind}</span>"#
            )),
            "{tile}"
        );
    }
    assert!(
        html.contains(r#"<span class="tile-name">&#60;b&#62;bold&#60;/b&#62;.md</span>"#),
        "{html}"
    );
    assert!(!html.contains("<b>bold"), "names are escaped");

    assert!(html.contains(r#"<details class="share">"#), "folded away");
    assert!(html.contains(&format!(r#"data-qr="http://localhost:3000/{code}""#)));
    let page_link = format!(
        r#"<input type="text" readonly aria-label="Page link" value="http://localhost:3000/{code}">"#
    );
    assert!(html.contains(&page_link), "{html}");
    assert!(
        html.contains(&format!(
            "<pre id=\"curl-command\" tabindex=\"0\">curl -fLOJ '{zip_url}'</pre>"
        )),
        "{html}"
    );
    assert!(html.contains(r#"<meta property="og:title" content="5 files">"#));
    for script in ["<script>", " style=\"", "<iframe"] {
        assert!(
            !html.contains(script),
            "no inline {script}, for a strict CSP"
        );
    }
}

// The grid item that links to `href`
fn tile<'a>(html: &'a str, href: &str) -> &'a str {
    let link = format!(r#"<a class="tile" href="{href}" title="#);
    let start = html
        .find(&link)
        .unwrap_or_else(|| panic!("no tile links to {href}"));
    &html[start..start + html[start..].find("</li>").unwrap()]
}

#[tokio::test]
async fn a_collections_code_with_a_name_after_it_redirects_to_its_page() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "").await;
    join(&app, &code, &token, "a.txt", b"hello").await;

    let reply = send(&app, get(&format!("/{code}/whatever.txt"), BROWSER)).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        reply.header(header::LOCATION),
        Some(format!("http://localhost:3000/{code}").as_str())
    );
    let reply = send(&app, get(&format!("/{code}/whatever.txt"), JSON)).await;
    assert_eq!(
        names(&reply.json()),
        ["a.txt"],
        "JSON clients get no redirect"
    );
}

#[tokio::test]
async fn the_collection_json_lists_each_file_as_its_own_lookup_does() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "?expires=2h").await;
    let mut codes = Vec::new();
    for name in ["b.txt", "a.txt", "c d.txt"] {
        codes.push(text(
            &join(&app, &code, &token, name, name.as_bytes()).await["code"],
        ));
    }

    let info = listing(&app, &code).await;
    assert_eq!(
        names(&info),
        ["b.txt", "a.txt", "c d.txt"],
        "in the order they joined"
    );
    assert_eq!(info["page_url"], format!("http://localhost:3000/{code}"));
    assert_eq!(info["zip_url"], format!("http://localhost:3000/zip/{code}"));
    let without_countdown = |mut value: Value| {
        value.as_object_mut().unwrap().remove("expires_in_seconds");
        value
    };
    for (file, code) in info["files"].as_array().unwrap().iter().zip(&codes) {
        let own = send(&app, get(&format!("/{code}"), JSON)).await.json();
        assert_eq!(without_countdown(file.clone()), without_countdown(own));
    }
}

#[test]
fn images_over_the_preview_cap_get_no_thumbnail() {
    let config = test_config(PathBuf::from("./data"));
    let collection = CollectionRecord {
        code: "col123".to_string(),
        created_at: Utc::now(),
        expires_at: Utc::now() + ChronoDuration::hours(1),
        delete_token: String::new(),
    };
    let png = media::sniff(PNG_1X1);
    for (size, thumbnail) in [
        (MAX_IMAGE_PREVIEW_BYTES, true),
        (MAX_IMAGE_PREVIEW_BYTES + 1, false),
    ] {
        let file = UploadRecord {
            code: "img123".to_string(),
            original_filename: "big.png".to_string(),
            size_bytes: size,
            sha256_hex: String::new(),
            crc32: Some(0),
            created_at: Utc::now(),
            expires_at: collection.expires_at,
            delete_token: String::new(),
            collection: Some(collection.code.clone()),
        };
        let html = render_collection_page(&collection, &[file], &[png], "http://x", &config);
        assert_eq!(html.contains("<img"), thumbnail, "{size} bytes");
        assert_eq!(
            html.contains(r#"<span class="tile-face tile-kind">PNG image</span>"#),
            !thumbnail
        );
    }
}

#[tokio::test]
async fn an_empty_collection_says_so_and_offers_no_download() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, _) = collect(&app, "").await;

    let html = page_of(&app, &code).await;
    assert!(html.contains("<h2>0 files</h2>"));
    assert!(html.contains("No files here yet."));
    assert!(!html.contains("Download all"));
    assert!(!html.contains("file-grid"));
}

async fn page_of(app: &Router, code: &str) -> String {
    let reply = send(app, get(&format!("/{code}"), BROWSER)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply.text()
}

// ── Download all ────────────────────────────────────────────────────────────

#[tokio::test]
async fn download_all_zips_every_file_under_a_safe_unique_name() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "").await;
    let big: Vec<u8> = (0..300_000u32)
        .map(|index| (index * 7 % 251) as u8)
        .collect();
    let uploads: [(&str, &[u8], &str); 8] = [
        ("a.jpg", b"one", "a.jpg"),
        ("a.jpg", b"two", "a (2).jpg"),
        ("A.JPG", b"three", "A (3).JPG"),
        ("dir/b.txt", b"slash", "dir_b.txt"),
        ("..\\..\\evil.sh", b"back", ".._.._evil.sh"),
        ("C:boot.ini", b"drive", "C_boot.ini"),
        ("..", b"dots", "file"),
        ("big.bin", &big, "big.bin"),
    ];
    let mut hashes = Vec::new();
    for (name, body, _) in uploads {
        hashes.push(text(&join(&app, &code, &token, name, body).await["sha256"]));
    }

    let reply = download_all(&app, &code).await;
    assert_eq!(reply.media_type(), Some("application/zip"));
    let disposition = format!("attachment; filename=\"{code}.zip\"; filename*=UTF-8''{code}.zip");
    assert_eq!(
        reply.header(header::CONTENT_DISPOSITION),
        Some(disposition.as_str())
    );
    assert_eq!(
        reply.header(header::CONTENT_LENGTH),
        Some(reply.body.len().to_string().as_str())
    );
    assert_eq!(
        reply.header(header::CACHE_CONTROL),
        Some("private, max-age=0")
    );

    let mut zip = unzip(&reply);
    assert_eq!(zip.len(), uploads.len());
    for (index, ((_, body, entry), hash)) in uploads.iter().zip(&hashes).enumerate() {
        let mut file = zip.by_index(index).unwrap();
        assert_eq!(file.name().unwrap(), *entry);
        assert_eq!(
            file.compression(),
            ::zip::CompressionMethod::Stored,
            "{entry}"
        );
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)
            .unwrap_or_else(|err| panic!("{entry}: {err} (CRC checked here)"));
        assert_eq!(&contents, body, "{entry}");
        assert_eq!(
            &sha256_hex(&contents),
            hash,
            "{entry} matches its upload's SHA-256"
        );
    }
}

#[tokio::test]
async fn download_all_answers_head_with_the_length_and_no_body() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "").await;
    join(&app, &code, &token, "a.txt", b"hello").await;
    let length = download_all(&app, &code).await.body.len();

    let reply = send(
        &app,
        request(Method::HEAD, &format!("/zip/{code}"), &[], ""),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.is_empty());
    assert_eq!(
        reply.header(header::CONTENT_LENGTH),
        Some(length.to_string().as_str())
    );
}

#[tokio::test]
async fn download_all_spends_no_lookup_but_waits_out_misses() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    let (code, token) = collect(&test_app(state.clone()), "").await;
    for index in 0..5 {
        join(
            &test_app(state.clone()),
            &code,
            &token,
            &format!("{index}.txt"),
            b"x",
        )
        .await;
    }
    state.lookup_limiter = RateLimiter::new(2);
    let app = test_app(state);

    for _ in 0..3 {
        assert_eq!(
            unzip(&download_all(&app, &code).await).len(),
            5,
            "more zips than the bucket holds"
        );
    }
    for _ in 0..2 {
        send(&app, get("/zip/nope42", CURL)).await;
    }
    let reply = send(&app, get(&format!("/zip/{code}"), CURL)).await;
    reply.assert_not_json_error(StatusCode::TOO_MANY_REQUESTS, Some("text/plain"));
    assert_eq!(reply.header(header::RETRY_AFTER), Some("30"));
}

#[tokio::test]
async fn only_a_collection_has_a_zip() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let file = share(&app, "a.txt", b"hello").await;
    let (deleted, token) = collect(&app, "").await;
    send(
        &app,
        request(
            Method::DELETE,
            &format!("/{deleted}?token={token}"),
            &[],
            "",
        ),
    )
    .await;

    for code in [file.as_str(), deleted.as_str(), "nope42"] {
        let reply = send(&app, get(&format!("/zip/{code}"), JSON)).await;
        reply.assert_json_error(StatusCode::NOT_FOUND, "NOT_FOUND");
        let reply = send(&app, get(&format!("/zip/{code}"), CURL)).await;
        reply.assert_not_json_error(StatusCode::NOT_FOUND, Some("text/plain"));
    }
}

fn ranged(code: &str, range: &str, extra: &[(&str, &str)]) -> Request<Body> {
    let mut headers = vec![("range", range)];
    headers.extend_from_slice(extra);
    request(Method::GET, &format!("/zip/{code}"), &headers, "")
}

#[tokio::test]
async fn download_all_resumes_from_where_it_stopped() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "").await;
    let big: Vec<u8> = (0..300_000u32)
        .map(|index| (index * 13 % 251) as u8)
        .collect();
    join(&app, &code, &token, "small.txt", b"small").await;
    let (doomed, doomed_token) = {
        let joined = join(&app, &code, &token, "big.bin", &big).await;
        (text(&joined["code"]), text(&joined["delete_token"]))
    };
    let full = download_all(&app, &code).await;
    let len = full.body.len();
    let etag = full
        .header(header::ETAG)
        .expect("an ETag to resume against")
        .to_string();
    assert_eq!(full.header(header::ACCEPT_RANGES), Some("bytes"));

    for (range, start, end) in [
        ("bytes=1000-", 1000, len),
        ("bytes=10-99", 10, 100),
        ("bytes=-100", len - 100, len),
        (&*format!("bytes=200000-{}", len + 50), 200_000, len),
    ] {
        let reply = send(&app, ranged(&code, range, &[("if-range", etag.as_str())])).await;
        assert_eq!(reply.status, StatusCode::PARTIAL_CONTENT, "{range}");
        let content_range = format!("bytes {start}-{}/{len}", end - 1);
        assert_eq!(
            reply.header(header::CONTENT_RANGE),
            Some(content_range.as_str()),
            "{range}"
        );
        assert_eq!(
            reply.header(header::CONTENT_LENGTH),
            Some((end - start).to_string().as_str())
        );
        assert_eq!(reply.header(header::ETAG), Some(etag.as_str()));
        assert_eq!(reply.body, full.body.slice(start..end), "{range}");
    }

    // Several ranges, or a resume against another archive, get it all
    for reply in [
        send(&app, ranged(&code, "bytes=0-1,5-6", &[])).await,
        send(
            &app,
            ranged(&code, "bytes=1000-", &[("if-range", "\"other\"")]),
        )
        .await,
    ] {
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body, full.body);
    }

    let past_the_end = format!("bytes={len}-");
    let reply = send(&app, ranged(&code, &past_the_end, &[])).await;
    assert_eq!(reply.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert!(
        reply.body.is_empty(),
        "curl -C - reads an empty 416 as already complete"
    );
    let unsatisfied = format!("bytes */{len}");
    assert_eq!(
        reply.header(header::CONTENT_RANGE),
        Some(unsatisfied.as_str())
    );
    let reply = send(&app, ranged(&code, &past_the_end, &[("accept", JSON)])).await;
    reply.assert_json_error(StatusCode::RANGE_NOT_SATISFIABLE, "RANGE_NOT_SATISFIABLE");

    // A file gone since the download began: the old ETag no longer resumes
    send(
        &app,
        request(
            Method::DELETE,
            &format!("/{doomed}?token={doomed_token}"),
            &[],
            "",
        ),
    )
    .await;
    let reply = send(
        &app,
        ranged(&code, "bytes=1000-", &[("if-range", etag.as_str())]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_ne!(reply.header(header::ETAG), Some(etag.as_str()));
    assert_eq!(unzip(&reply).len(), 1);
}

#[tokio::test]
async fn zip_entries_unpack_on_windows_and_compare_in_nfc() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "").await;
    for name in [
        "caf\u{e9}.txt",
        "cafe\u{301}.txt",
        "CON.txt",
        "a<b>|c?.txt",
        "notes.txt. ",
        "lpt1",
    ] {
        join(&app, &code, &token, name, b"x").await;
    }
    let zip = unzip(&download_all(&app, &code).await);
    let entries: Vec<String> = zip
        .file_names()
        .map(|name| name.unwrap().into_owned())
        .collect();
    assert_eq!(
        entries,
        [
            "caf\u{e9}.txt",
            "caf\u{e9} (2).txt",
            "_CON.txt",
            "a_b__c_.txt",
            "notes.txt",
            "_lpt1"
        ]
    );
}

#[tokio::test]
async fn zip_entries_carry_their_upload_time_in_utc() {
    let tmp = tempfile::tempdir().unwrap();
    let app = test_app(test_state(tmp.path()).await);
    let (code, token) = collect(&app, "").await;
    let before = Utc::now().timestamp() as u32;
    join(&app, &code, &token, "a.txt", b"x").await;
    let after = Utc::now().timestamp() as u32;

    let mut zip = unzip(&download_all(&app, &code).await);
    let file = zip.by_index_raw(0).unwrap();
    let stamps: Vec<u32> = file
        .extra_data_fields()
        .filter_map(|field| match field {
            ::zip::extra_fields::ExtraField::ExtendedTimestamp(stamp) => stamp.mod_time(),
            _ => None,
        })
        .collect();
    assert_eq!(stamps.len(), 1, "one extended timestamp");
    assert!(
        (before..=after).contains(&stamps[0]),
        "{before} <= {} <= {after}",
        stamps[0]
    );
}

// ── Deleting and expiry ─────────────────────────────────────────────────────

async fn filled(app: &Router, count: usize) -> (String, String, Vec<(String, String)>) {
    let (code, token) = collect(app, "").await;
    let mut files = Vec::new();
    for index in 0..count {
        let joined = join(
            app,
            &code,
            &token,
            &format!("{index}.txt"),
            format!("file {index}").as_bytes(),
        )
        .await;
        files.push((text(&joined["code"]), text(&joined["delete_token"])));
    }
    (code, token, files)
}

async fn assert_gone(app: &Router, state: &AppState, code: &str, files: &[(String, String)]) {
    send(app, get(&format!("/{code}"), JSON))
        .await
        .assert_json_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    send(app, get(&format!("/zip/{code}"), JSON))
        .await
        .assert_json_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    for (file, _) in files {
        send(app, get(&format!("/{file}"), JSON))
            .await
            .assert_json_error(StatusCode::NOT_FOUND, "NOT_FOUND");
        assert!(
            !upload_file_path(&state.config, file).exists(),
            "{file} is off the disk"
        );
    }
}

#[tokio::test]
async fn the_collections_token_deletes_every_file_in_it() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let (_, standalone) = upload_for_delete_token(&app).await;

    for path in ["/{code}", "/delete/{code}"] {
        let (code, token, files) = filled(&app, 3).await;
        let uri = path.replace("{code}", &code);
        for wrong in ["wrong", files[0].1.as_str(), standalone.as_str()] {
            let reply = send(
                &app,
                request(Method::DELETE, &format!("{uri}?token={wrong}"), &[], ""),
            )
            .await;
            reply.assert_json_error(StatusCode::FORBIDDEN, "FORBIDDEN");
        }
        assert_eq!(
            names(&listing(&app, &code).await).len(),
            3,
            "nothing deleted yet"
        );

        let bearer = format!("Bearer {token}");
        let reply = send(
            &app,
            request(
                Method::DELETE,
                &uri,
                &[("authorization", bearer.as_str())],
                "",
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        assert_eq!(
            reply.json(),
            serde_json::json!({ "success": true, "code": code })
        );
        assert_gone(&app, &state, &code, &files).await;
        let again = send(
            &app,
            request(Method::DELETE, &format!("{uri}?token={token}"), &[], ""),
        )
        .await;
        again.assert_json_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    }
    assert_eq!(
        stored_file_count(&state),
        1,
        "the standalone file is untouched"
    );
}

#[tokio::test]
async fn the_delete_page_confirms_before_deleting_every_file() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let (code, token, files) = filled(&app, 3).await;

    let reply = send(&app, get(&format!("/delete/{code}?token=wrong"), BROWSER)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let reply = send(&app, get(&format!("/delete/{code}?token={token}"), BROWSER)).await;
    assert_eq!(reply.status, StatusCode::OK);
    let html = reply.text();
    assert!(html.contains("<h2>3 files</h2>"), "{html}");
    assert!(
        html.contains(&format!("<p>{}</p>", human_size(18))),
        "{html}"
    );
    assert!(html.contains("Deleting all of these files cannot be undone."));
    assert!(html.contains(">Delete all files</button>"));
    assert!(html.contains(&format!(
        r#"<input type="hidden" name="token" value="{token}">"#
    )));
    assert_eq!(
        names(&listing(&app, &code).await).len(),
        3,
        "opening the page deletes nothing"
    );

    let form = Request::post(format!("/delete/{code}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("token={token}")))
        .unwrap();
    let reply = send(&app, form).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.text().contains("All files deleted."));
    assert_gone(&app, &state, &code, &files).await;
}

#[tokio::test]
async fn deleting_one_file_drops_it_from_its_collection() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let (code, _, files) = filled(&app, 3).await;

    let (file, file_token) = &files[1];
    let reply = send(
        &app,
        request(
            Method::DELETE,
            &format!("/{file}?token={file_token}"),
            &[],
            "",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(names(&listing(&app, &code).await), ["0.txt", "2.txt"]);
    let html = page_of(&app, &code).await;
    assert!(
        html.contains("<h2>2 files</h2>") && !html.contains("1.txt"),
        "{html}"
    );
    let zip = unzip(&download_all(&app, &code).await);
    let entries: Vec<String> = zip
        .file_names()
        .map(|name| name.unwrap().into_owned())
        .collect();
    assert_eq!(entries, ["0.txt", "2.txt"]);
}

#[tokio::test]
async fn an_expired_collection_is_gone_like_an_expired_file() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let (code, _, files) = filled(&app, 2).await;
    let (file, _) = upload_for_delete_token(&app).await;
    expire_collection(&state, &code).await;
    expire(&state, &file).await;

    for target in [code.as_str(), file.as_str()] {
        send(&app, get(&format!("/{target}"), JSON))
            .await
            .assert_json_error(StatusCode::GONE, "EXPIRED");
        let reply = send(&app, get(&format!("/{target}"), BROWSER)).await;
        reply.assert_not_json_error(StatusCode::GONE, Some("text/html"));
    }
    assert!(
        send(&app, get(&format!("/{code}"), BROWSER))
            .await
            .text()
            .contains("These files are no longer available.")
    );
    send(&app, get(&format!("/zip/{code}"), JSON))
        .await
        .assert_json_error(StatusCode::GONE, "EXPIRED");
    let reply = send(&app, get(&format!("/zip/{code}"), CURL)).await;
    reply.assert_not_json_error(StatusCode::GONE, Some("text/plain"));
    for (member, _) in &files {
        send(&app, get(&format!("/{member}"), JSON))
            .await
            .assert_json_error(StatusCode::GONE, "EXPIRED");
    }
}

#[tokio::test]
async fn cleanup_removes_expired_collections_and_long_empty_ones_with_their_files() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let app = test_app(state.clone());
    let (live, _, live_files) = filled(&app, 2).await;
    let (expired, _, expired_files) = filled(&app, 2).await;
    expire_collection(&state, &expired).await;
    let (fresh_empty, _) = collect(&app, "").await;
    let (emptied, _, emptied_files) = filled(&app, 1).await;
    let (file, file_token) = &emptied_files[0];
    send(
        &app,
        request(
            Method::DELETE,
            &format!("/{file}?token={file_token}"),
            &[],
            "",
        ),
    )
    .await;
    let (never_filled, _) = collect(&app, "").await;
    let (old_but_full, _, old_files) = filled(&app, 1).await;
    for code in [
        emptied.as_str(),
        never_filled.as_str(),
        old_but_full.as_str(),
    ] {
        sqlx::query("UPDATE collections SET created_at = ? WHERE code = ?")
            .bind((Utc::now() - ChronoDuration::minutes(61)).to_rfc3339())
            .bind(code)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    sweep(&state).await;

    assert_gone(&app, &state, &expired, &expired_files).await;
    for gone in [emptied.as_str(), never_filled.as_str()] {
        send(&app, get(&format!("/{gone}"), JSON))
            .await
            .assert_json_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    }
    for (kept, files) in [
        (&live, &live_files),
        (&fresh_empty, &Vec::new()),
        (&old_but_full, &old_files),
    ] {
        assert_eq!(
            names(&listing(&app, kept).await).len(),
            files.len(),
            "{kept} stays"
        );
        for (file, _) in files {
            assert!(upload_file_path(&state.config, file).exists());
        }
    }
}

// ── The shared code namespace ───────────────────────────────────────────────

#[tokio::test]
async fn files_and_collections_never_share_a_code() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    // One-character codes, so the test can fill all but one of them
    state.config.code_min_len = 1;
    state.config.code_max_len = 1;
    state.config.code_retries = 2_000;
    let app = test_app(state.clone());
    let now = Utc::now().to_rfc3339();
    let later = (Utc::now() + ChronoDuration::hours(1)).to_rfc3339();
    let (free, taken) = CODE_ALPHABET.split_last().unwrap();
    for (index, code) in taken
        .iter()
        .map(|byte| (*byte as char).to_string())
        .enumerate()
    {
        let sql = if index % 2 == 0 {
            "INSERT INTO uploads (code, original_filename, stored_path, size_bytes, created_at, expires_at) VALUES (?1, 'x', '', 1, ?2, ?3)"
        } else {
            "INSERT INTO collections (code, created_at, expires_at, delete_token) VALUES (?1, ?2, ?3, 'token')"
        };
        sqlx::query(sql)
            .bind(code)
            .bind(&now)
            .bind(&later)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    let reply = send(&app, put("/?name=a.txt", "hello")).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    assert_eq!(
        reply.json()["code"],
        (*free as char).to_string(),
        "the one code neither table holds"
    );
    send(&app, request(Method::POST, "/collections", &[], ""))
        .await
        .assert_json_error(StatusCode::INTERNAL_SERVER_ERROR, "CODE_GENERATION_FAILED");
    send(&app, put("/?name=b.txt", "hello"))
        .await
        .assert_json_error(StatusCode::INTERNAL_SERVER_ERROR, "CODE_GENERATION_FAILED");
}

// The upload picks the last free code and streams; meanwhile a collection,
// checking before the upload's row exists, picks the same one
#[tokio::test]
async fn a_code_a_collection_takes_mid_upload_is_never_shared() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    state.config.code_min_len = 1;
    state.config.code_max_len = 1;
    state.config.code_retries = 2_000;
    let app = test_app(state.clone());
    let now = Utc::now().to_rfc3339();
    let later = (Utc::now() + ChronoDuration::hours(1)).to_rfc3339();
    let (free, taken) = CODE_ALPHABET.split_last().unwrap();
    for code in taken.iter().map(|byte| (*byte as char).to_string()) {
        sqlx::query("INSERT INTO uploads (code, original_filename, stored_path, size_bytes, created_at, expires_at) VALUES (?1, 'x', '', 1, ?2, ?3)")
            .bind(code)
            .bind(&now)
            .bind(&later)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    let (chunks, received) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
    let body = futures_util::stream::unfold(received, |mut received| async {
        received.recv().await.map(|chunk| (chunk, received))
    });
    let streaming = Request::put("/?name=late.txt")
        .body(Body::from_stream(body))
        .unwrap();
    let upload = tokio::spawn({
        let app = app.clone();
        async move { send(&app, streaming).await }
    });
    for chunk in ["first ", "second"] {
        chunks.send(Ok(Bytes::from(chunk))).await.unwrap();
    }
    let created = send(&app, request(Method::POST, "/collections", &[], "")).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let free = (*free as char).to_string();
    assert_eq!(created.json()["code"], free);
    drop(chunks);

    let reply = upload.await.unwrap();
    reply.assert_json_error(StatusCode::INTERNAL_SERVER_ERROR, "CODE_GENERATION_FAILED");
    let holders = sqlx::query_scalar::<_, i64>(
        "SELECT (SELECT COUNT(*) FROM uploads WHERE code = ?1) + (SELECT COUNT(*) FROM collections WHERE code = ?1)",
    )
    .bind(&free)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(holders, 1, "{free} names one thing");
    assert_eq!(
        listing(&app, &free).await["code"],
        free,
        "and it is the collection"
    );
    assert!(
        !upload_file_path(&state.config, &free).exists(),
        "the refused file is not kept"
    );
}

// ── Retry-After ─────────────────────────────────────────────────────────────

#[test]
fn the_wait_is_the_time_until_the_bucket_refills_one_request() {
    let limiter = RateLimiter::new(20).unwrap(); // one every 3 seconds
    let start = Instant::now();
    for _ in 0..20 {
        assert!(limiter.acquire_at("ip", start).is_ok());
    }
    let seconds = |at: Duration| {
        limiter
            .acquire_at("ip", start + at)
            .unwrap_err()
            .as_secs_f64()
    };
    assert!((seconds(Duration::ZERO) - 3.0).abs() < 1e-6);
    assert!((seconds(Duration::from_millis(1_500)) - 1.5).abs() < 1e-6);
    assert!(
        limiter
            .acquire_at("ip", start + Duration::from_secs(3))
            .is_ok()
    );
    assert!(limiter.acquire_at("other", start).is_ok(), "per key");
}

#[tokio::test]
async fn retry_after_says_when_a_request_will_be_allowed() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = test_state(tmp.path()).await;
    state.upload_limiter = emptied(20); // the default
    state.lookup_limiter = emptied(120);
    let app = test_app(state);

    for refused in [
        put("/?name=a.txt", "hello"),
        request(Method::POST, "/collections", &[], ""),
    ] {
        let refused = send(&app, from_client(refused)).await;
        refused.assert_json_error(StatusCode::TOO_MANY_REQUESTS, "RATE_LIMITED");
        assert_eq!(
            refused.header(header::RETRY_AFTER),
            Some("3"),
            "20 a minute is one every 3 seconds"
        );
    }
    let refused = send(&app, from_client(get("/nope42", CURL))).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        refused.header(header::RETRY_AFTER),
        Some("1"),
        "half a second rounds up to one"
    );
}

const CLIENT: &str = "1.2.3.4";

// A limiter with CLIENT's bucket already empty. Emptied in a tight loop, not
// by requests, so a loaded machine refills nothing meanwhile and the reply's
// wait is a whole refill.
fn emptied(per_min: u32) -> Option<RateLimiter> {
    let limiter = RateLimiter::new(per_min).unwrap();
    while limiter.acquire(CLIENT).is_ok() {}
    Some(limiter)
}

fn from_client(mut request: Request<Body>) -> Request<Body> {
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(CLIENT.parse().unwrap(), 4000)));
    request
}

// ── Admin ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_admin_list_names_the_collection_beside_its_files() {
    let tmp = tempfile::tempdir().unwrap();
    let state = test_state(tmp.path()).await;
    let (code, _, files) = filled(&test_app(state.clone()), 2).await;
    let (alone, _) = upload_for_delete_token(&test_app(state.clone())).await;
    let app = locked(&state);

    let form = Request::post("/admin")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("token=secret"))
        .unwrap();
    let html = send(&app, form).await.text();
    let in_collection =
        format!(r#" <span class="admin-collection">in <a href="/{code}">{code}</a></span>"#);
    assert_eq!(html.matches(&in_collection).count(), 2, "{html}");
    for (file, _) in &files {
        assert!(
            html.contains(&format!(
                r#"<td><a href="/{file}">{file}</a>{in_collection}</td>"#
            )),
            "{html}"
        );
    }
    assert!(
        html.contains(&format!(r#"<td><a href="/{alone}">{alone}</a></td>"#)),
        "{html}"
    );
}
