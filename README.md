# DKSend

DKSend is a small, self-hostable temporary file sharing server with a clean CLI + web UX. Upload a file, get a short link, and it expires on its own.

- Upload via `curl` or the web UI (drag & drop, paste a screenshot, multiple files, live progress bar)
- Installs as an app that appears in the phone's Share menu
- Short share codes, QR codes, SHA-256 integrity hashes, per-upload delete links
- Optional upload token, total storage cap, per-IP rate limits, access log, admin page
- Single static binary, SQLite storage, ~4 MB non-root Docker image, no external services

## Quick start

Docker:

```bash
docker run --rm -p 3000:3000 -v dksend-data:/data ghcr.io/adeekshith/dksend:latest
```

From source:

```bash
cargo run
```

Server listens on `http://localhost:3000`. For a production setup see [Docker Compose](#docker-compose) and [Configuration](#configuration).

## Upload (CLI)

```bash
curl --upload-file ./hello.txt http://localhost:3000
curl --upload-file ./hello.txt http://localhost:3000/hello.txt
curl --upload-file ./hello.txt "http://localhost:3000/?expires=1h"
curl --upload-file ./hello.txt "http://localhost:3000/?name=hello.txt"
curl -H "Accept: text/plain" --upload-file ./hello.txt http://localhost:3000/hello.txt
curl --upload-file ./hello.txt "http://localhost:3000/hello.txt?output=plain"
tar c ./photos | curl --upload-file - http://localhost:3000/photos.tar
```

Piped uploads (`--upload-file -`) stream without a `Content-Length`; `MAX_FILE_SIZE` and `MAX_TOTAL_STORAGE` are then enforced on the bytes as they arrive, and an upload that crosses either limit is cut off with 413 or 507 and nothing is kept.

Responses are JSON (pretty-printed) by default. Use `Accept: text/plain` or `output=plain` for the share URL followed by `sha256:<hex>` on the next line.

The JSON response includes a `sha256` field with the hex-encoded SHA-256 digest of the uploaded bytes:

```json
{
  "success": true,
  "code": "abc123",
  "filename": "hello.txt",
  "size_bytes": 12,
  "sha256": "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9",
  "expires_at": "...",
  "download_page_url": "...",
  "raw_download_url": "...",
  "delete_token": "...",
  "delete_url": "..."
}
```

Plain responses add a third `delete:<url>` line after the share URL and `sha256:` lines.

## Authentication

Uploads are open to anyone by default. Set `UPLOAD_TOKEN` to require a shared token for uploads — recommended for instances reachable from the internet. Both header spellings work:

```bash
UPLOAD_TOKEN=change-me cargo run
curl -H "X-Upload-Token: change-me" --upload-file ./hello.txt http://localhost:3000
curl -H "Authorization: Bearer change-me" --upload-file ./hello.txt http://localhost:3000
```

Prefer `X-Upload-Token` when DKSend sits behind a reverse proxy: proxy auth middleware (basic auth, Authelia, oauth2-proxy, ...) often intercepts the `Authorization` header and rejects the request before it reaches DKSend. The web UI uses `X-Upload-Token` for this reason.

The web UI shows an "Upload token" field when a token is configured. Downloads stay public; anyone with a share link can fetch the file.

## Collections

One link for many files. In the web UI, pick or drop more than one file and leave **One link for all files** ticked: the page creates a collection, uploads the files into it one by one, and shows one result card with the collection's link, its QR code and a Delete all link. Its list of files has a Delete link for each one. Untick it for a separate link per file.

The collection's page at `/{code}` shows every file as a tile (images as thumbnails, everything else by kind and size), each linking to its own download page, and **Download all (.zip)**. The zip is built while it is sent, uncompressed, so a large collection needs no extra disk or memory on the server; past 4 GiB it uses ZIP64. An interrupted Download all resumes like any download (`curl -fL -C - -o all.zip <zip_url>`, or a browser's resume). Entry names unpack on any system: the files' names in Unicode NFC, with `/ \ : < > " | ? *` replaced by `_`, trailing dots and spaces trimmed, Windows device names like `CON` prefixed with `_`, and repeats, ignoring case, numbered `a.jpg`, `a (2).jpg`. Each entry carries its upload time in UTC, so unzippers show it in local time.

From the command line, create a collection, then upload into it with its `delete_token` as `X-Collection-Token` (`--url-query` needs curl 7.87 or later; it keeps the file's name in the URL path, which a `?collection=` written into the URL would drop):

```bash
c=$(curl -s -X POST "http://localhost:3000/collections?expires=1d")
code=$(echo "$c" | jq -r .code); token=$(echo "$c" | jq -r .delete_token)
for f in photos/*.jpg; do
  curl -H "X-Collection-Token: $token" --upload-file "$f" --url-query "collection=$code" http://localhost:3000/
done
echo "$c" | jq -r .page_url                                # share this
curl -fLOJ "http://localhost:3000/zip/$code"                # all files as <code>.zip
```

- `POST /collections` takes `expires` like an upload and needs `UPLOAD_TOKEN` when the server has one. It replies with `code`, `page_url`, `zip_url`, `expires_at`, `delete_token` and `delete_url`, always as JSON.
- Each file keeps its own code, page and delete token, and expires with its collection; `?expires=` on a file that joins one is ignored. One rejected file doesn't affect the others.
- `GET /{code}` with `Accept: application/json` returns the collection and each file's info. `GET /zip/{code}` downloads the zip.
- The collection's delete token deletes every file in it, through `delete_url` or `DELETE /{code}` just like a file's. Deleting one file with its own token removes it from the collection. Cleanup removes expired collections, and collections left empty for an hour after they were created.

## Share text

The web UI has a **File / Text** toggle. Switch to **Text**, paste or type into the box, and share the link — the snippet is stored as a `text/plain` upload and rides the same expiry, delete, and size limits as a file. Recipients see it rendered inline on the download page (see below), with a copy button.

## Download

- Web page: `GET /{code}/{filename}` — shows filename, size, expiry, a QR code of the share link (handy for phone-to-laptop transfers), and the SHA-256 hash with a copy button so recipients can verify with `shasum -a 256 file`. The upload result panel shows the same QR code.
- Raw file: `GET /raw/{code}/{filename}` — responses carry the exact `Content-Length`, so browsers and `curl` show real download progress, and honour `Range`, so an interrupted download resumes where it stopped: re-run `curl -fL -C - -o <file> <url>`, or use a browser's resume. `Content-Disposition` carries the real filename: browsers save it exactly, and `curl -fLOJ <url>` saves an ASCII-safe version of it (curl won't combine `-J` with `-C -`, hence `-o` for resuming).

Text uploads (anything that is valid UTF-8 and under 256 KB — pasted notes, configs, `.log`/`.csv` files) render inline on the download page with a copy button, so recipients can read them without downloading.

Code and config files up to 100 KB and 5,000 lines are syntax-coloured in the browser, picked by name: JavaScript, TypeScript, JSON, Python, Rust, Go, Java, C, C++, C#, shell, YAML, TOML, INI, SQL, HTML/XML, CSS, Markdown, diffs, Dockerfiles, Makefiles and `.log` files. The server still sends plain text; the page loads the highlighter only when a grammar applies, tokenizes in a Web Worker, and colours the text through the CSS Custom Highlight API without changing it, so Copy and selection are unaffected. A file that takes the worker more than 2 seconds stays plain, so a crafted one can't freeze the page, and a very long line is coloured only at its start, so minified code keeps the page quick. Browsers without the API, or without JavaScript, show plain text.

Images (PNG, JPEG, GIF, WebP, AVIF), video (MP4, WebM), audio (MP3, M4A, AAC, Ogg, WAV, FLAC) and PDFs show on the page too; a PDF, or an image over 25 MB, through an Open in browser link. Their type is read from the file's first bytes, never from its name: the page names it beside the size and says so when the name's extension claims something else. The page shows them from `GET /raw/{code}/{filename}?inline=1`, which serves only those types as themselves, with `X-Content-Type-Options: nosniff` and a sandboxing `Content-Security-Policy`; anything else, HTML and SVG included, still downloads. Other files keep the download-only view.

## Delete

Every upload gets its own secret delete token, returned as `delete_token`/`delete_url` and shown in the web UI. Either:

- Open the `delete_url` in a browser and confirm on the page (opening it never deletes on its own, so link previews are safe), or
- `curl -X DELETE "$delete_url"` (`DELETE /{code}?token=<delete_token>` works too), or
- `curl -X DELETE -H "Authorization: Bearer $delete_token" http://localhost:3000/{code}`, which keeps the token out of URLs and proxy logs. If a request sends both, a non-empty `?token=` is used and the header is ignored, so a `delete_url` keeps working behind a proxy that adds its own bearer token.

Deleting removes the file and its metadata immediately. A second delete returns 404. Uploads created before this feature have no delete token and can only expire. A collection's delete token works the same way and deletes every file in the collection.

## API

The HTTP API is described in OpenAPI 3.1 at `GET /openapi.json` (source: [src/openapi.json](src/openapi.json)). A contract test checks every route and real responses against it, so it stays accurate.

- File info as JSON: `GET /{code}` with `Accept: application/json` returns the upload's metadata, using the upload reply's field names without `success`, `delete_token`, `delete_url` and `warning`; for a collection, its `page_url`, `zip_url`, expiry and `files`, each in that shape. Unknown codes get 404 and expired uploads 410, both as JSON errors. Browsers still get the download page.

  ```bash
  curl -H "Accept: application/json" http://localhost:3000/abc123
  ```

- Errors: a client that prefers `application/json` over `text/html` gets errors from raw downloads, download pages and unknown paths in the same shape as upload errors, `{"success": false, "error": {"code": "...", "message": "..."}}`. curl's default `Accept: */*` and browsers keep plain-text errors on raw downloads and HTML error pages. Uploads keep their own rule: JSON unless `Accept: text/plain` or `?output=plain`.
- The upload's 201 reply carries `Location: <download_page_url>`.
- Raw downloads send the stored SHA-256 as a strong `ETag: "<hex>"` and as `Repr-Digest: sha-256=:<base64>:` (RFC 9530, whole-file digest even on partial responses). `If-Range` resumes, `If-None-Match` (304) and `If-Match` (412) are checked against it.

## Admin

When `UPLOAD_TOKEN` is set, `GET /admin` shows a token form; entering the token lists all active uploads (code, filename, size, upload time, expiry) with a per-file Delete button. A file in a collection shows the collection's code beside its own. Without `UPLOAD_TOKEN` the admin endpoints return 404.

Note that `UPLOAD_TOKEN` is therefore a full admin credential: anyone holding it can list and delete every upload, including ones created before delete tokens existed. Token attempts are slowed by the lookup rate limit, so a busy admin session can hit HTTP 429 — raise `RATE_LIMIT_LOOKUPS_PER_MIN` if that bites.

## Configuration

All configuration is via environment variables; every one is optional.

| Variable | Default | Description |
|---|---|---|
| `UPLOAD_TOKEN` | unset (open uploads) | Require `Authorization: Bearer <token>` for uploads; also enables `/admin`. Recommended for internet-facing instances. |
| `BASE_URL` | unset | Public URL used in share links, e.g. `https://files.example.com`. When unset, URLs are derived from the `Host` header. |
| `MAX_FILE_SIZE` | `209715200` (200 MB) | Per-upload size limit in bytes. |
| `MAX_TOTAL_STORAGE` | unset (unlimited) | Cap on total stored bytes across all uploads; uploads beyond it get HTTP 507. |
| `DEFAULT_EXPIRY` | `1d` | Lifetime applied when the uploader doesn't pick one. |
| `MAX_EXPIRY` | `7d` | Longest allowed lifetime. |
| `RATE_LIMIT_UPLOADS_PER_MIN` | `20` (`0` disables) | Per-IP upload requests per minute. |
| `RATE_LIMIT_LOOKUPS_PER_MIN` | `60` (`0` disables) | Per-IP lookups that find nothing (404 or 410) per minute; slows share-code guessing, while opening, downloading and resuming what exists costs nothing. |
| `TRUSTED_PROXIES` | unset (no proxy trusted) | Comma-separated IPs/CIDRs of your reverse proxies, e.g. `172.16.0.0/12` in Docker. Only requests from these may name the client IP in `X-Forwarded-For`; see [Limits](#limits). An invalid entry stops startup. |
| `DATA_DIR` | `./data` (`/data` in Docker) | Storage path for the database and files. Files are located from it at runtime, so the directory can be moved, or the server started from another working directory, without breaking links. |
| `HOST` / `PORT` | `0.0.0.0` / `3000` | Bind address and listen port. |
| `CLEANUP_INTERVAL` | `1h` (minimum `1m`) | How often expired uploads and collections are purged, collections empty for an hour removed, and orphaned files (no metadata row and untouched for a day, e.g. after a crash mid-upload) deleted. |
| `ACCESS_LOG` | on (`0`/`false`/`off` disables) | Per-request log lines on stderr. |
| `BRAND_TITLE` | `Send Files` | HTML title and page heading. |
| `BRAND_DESCRIPTION` | empty | Optional tagline below the heading. |

Durations use `30m`, `1h`, `2d`.

The web UI follows this configuration: the client-side size check uses `MAX_FILE_SIZE`, and the expiry dropdown is rendered from `DEFAULT_EXPIRY`/`MAX_EXPIRY`.

## Web UI

- Uploads show a live progress bar with transferred/total bytes.
- Select or drop multiple files: they upload one after another into one collection with one link (see [Collections](#collections)), or, with **One link for all files** unticked, each with its own result card, links and QR code. The filename override applies only when a single file is selected.
- When the server's rate limit refuses an upload, the page waits as long as its `Retry-After` says, shows "Waiting for the server…", and sends the file again. A dropped connection is tried again after 1, 2 and 4 seconds.
- Paste a file or screenshot (Ctrl/Cmd+V) anywhere on the upload page to select it; pasted files get a generated name like `pasted-2026-06-10-181203.png`. Pasting text into the token or filename fields works as usual.

## Install and Share-to

The web UI installs as an app: Chrome and Edge offer Install in the address bar or menu, and Android's Chrome offers Add to Home screen. The installed app appears in the system Share menu, so a photo goes from the gallery in two taps: Share, then the app. It opens with the shared files selected (several go up under one link, as a [collection](#collections)), or with shared text and links in Text mode; pick the expiry, enter the token if the server needs one, and press Upload. Nothing uploads on its own. Text that comes along with files, such as a caption or a page's link, is left out, and the page says so.

- Each share is held in the browser's own storage (by a service worker at `/sw.js`) until its page picks it up, then deleted; one nobody opens is dropped after an hour. A share bigger than the storage the browser grants the site, which can happen with a long video on a nearly full phone, opens the app with a message instead; choose the file in the page.
- The manifest is `/manifest.webmanifest`, named after `BRAND_TITLE`. The service worker handles only the share: every other request goes to the server as before, so nothing works offline.
- Service workers need HTTPS (or `localhost`): over plain HTTP on a LAN address the app can still be bookmarked to the home screen but doesn't appear in the Share menu.
- iOS and iPadOS don't support share targets for web apps: Add to Home Screen in Safari works, with its own icon, but the app won't appear in the iOS Share sheet. Firefox doesn't support them either.
- If a share reaches the server with no service worker to take it (the app's site data was cleared, say), `POST /share` redirects to the upload page, which says to share again. Nothing is stored.
- Behind a reverse proxy's basic auth on `/` (Caddy's `basic_auth`, for one), the installed app asks for the password when it opens, and again after a share if the browser has forgotten it, since both land on `/`. The page fetches the manifest with credentials, so gating it too is fine.

## Access log

One line per request is written to stderr (where `docker logs` collects it):

```
2026-06-10T18:21:03Z event=upload ip=1.2.3.4 status=201 code=ab3x9k size=11 file=report.pdf
2026-06-10T18:21:05Z event=collection ip=1.2.3.4 status=201 code=kq7r2m
2026-06-10T18:21:06Z event=upload ip=1.2.3.4 status=201 code=t4hw8n size=20480 file=a.jpg collection=kq7r2m
2026-06-10T18:22:41Z event=page ip=5.6.7.8 status=200 code=ab3x9k
2026-06-10T18:22:44Z event=download ip=5.6.7.8 status=200 code=ab3x9k
2026-06-10T18:25:02Z event=delete ip=1.2.3.4 status=200 code=ab3x9k outcome=deleted
```

Events: `upload` (201/401/403/404/410/429/507), `collection` (201/401/429), `page`, `download` and `zip` (200/404/410/429 — 404s are what share-code guessing looks like), `delete` (with `outcome=`). Lines are grep-friendly: `grep 'status=404'`, `grep 'code=ab3x9k'`. Set `ACCESS_LOG=0` to disable.

## Health check

`GET /healthz` returns `{"status":"ok"}` with HTTP 200 when the server and its database are reachable (503 otherwise). The Docker image deliberately ships no built-in `HEALTHCHECK` — the periodic check process keeps page-cache pages active, which inflates `docker stats` by a few MB. Opt in by uncommenting the `healthcheck` block in [docker-compose.yml](docker-compose.yml) or pointing your monitoring at `/healthz`. The server also shuts down cleanly on SIGTERM/SIGINT, finishing in-flight requests, so `docker stop` is fast.

## Docker / Podman

The container runs as an unprivileged user (uid 1000). When bind-mounting a data directory, make sure uid 1000 can write to it:

```bash
mkdir -p data && sudo chown -R 1000:1000 data
```

**Upgrading from an older (root) image:** an existing data directory is likely root-owned, so the new image refuses to start — `docker logs` shows `DKSend error: data directory /data/files is not writable by the server process` with the fix spelled out. Run the one-time `chown` above (or temporarily run with `--user 0:0` while migrating).

Build:

```bash
docker build -t dksend .
```

Run:

```bash
docker run --rm -p 3000:3000 -v $(pwd)/data:/data dksend
```

Podman:

```bash
podman build -t dksend .
podman run --rm -p 3000:3000 -v $(pwd)/data:/data dksend
```

## Docker Compose

A production example lives in [docker-compose.yml](docker-compose.yml):

```bash
docker compose up -d
```

All common settings are documented inline as comments — uncomment what you need. Remember to pre-create the data directory writable by uid 1000 (see above).

## Deploy from GHCR

The GitHub Actions workflow publishes images (currently linux/amd64) to:

`ghcr.io/adeekshith/dksend`

Pull and run:

```bash
docker pull ghcr.io/adeekshith/dksend:latest
docker run --rm -p 3000:3000 -v $(pwd)/data:/data ghcr.io/adeekshith/dksend:latest
```

Example with the settings most internet-facing instances want:

```bash
docker run --rm -p 3000:3000 -v $(pwd)/data:/data \
  -e BASE_URL=https://files.example.com \
  -e UPLOAD_TOKEN=change-me \
  -e MAX_FILE_SIZE=209715200 \
  -e MAX_TOTAL_STORAGE=10737418240 \
  -e DEFAULT_EXPIRY=1d \
  -e MAX_EXPIRY=7d \
  -e BRAND_TITLE="My Share" \
  -e BRAND_DESCRIPTION="Fast, friendly file drops." \
  ghcr.io/adeekshith/dksend:latest
```

`DATA_DIR` defaults to `/data` inside the image, so only the volume mount is needed. See [Configuration](#configuration) for the full list.

## Testing

### In Docker (recommended)

Unit tests (Rust + JS):

```bash
docker build -f Dockerfile.test -t dksend-unit-tests .
docker run --rm dksend-unit-tests
```

Playwright end-to-end tests, on Chromium, Firefox, WebKit and an emulated Pixel 7, plus the axe accessibility scans (`a11y`); add `--project=<name>` after the image name to run one:

```bash
docker build -f tests/e2e/Dockerfile -t dksend-e2e .
docker run --rm dksend-e2e
docker run --rm dksend-e2e npx playwright test --project=firefox
```

Smoke test of the release image (needs `curl`, `jq`, `sha256sum` and `python3`):

```bash
docker build -t dksend:smoke .
tests/smoke.sh dksend:smoke
```

Run both with Docker Compose:

```bash
docker compose -f docker-compose.test.yml up --build
```

### Locally

Rust (backend + integration tests):

```bash
cargo test
```

JavaScript (frontend unit tests):

```bash
node --test "tests/unit/*.test.mjs"
```

Playwright (end-to-end browser tests):

```bash
cd tests/e2e
npm install
npx playwright install --with-deps
npx playwright test
```

The Playwright tests automatically start the Rust server via `cargo run`. Set `DATA_DIR` to a temp directory to avoid polluting local data:

```bash
DATA_DIR=/tmp/dksend-test cd tests/e2e && npx playwright test
```

CI also runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `npx tsc -p .` and `npx validate-api ../../src/openapi.json` (both from `tests/e2e`), and `cargo deny check`, which reads [deny.toml](deny.toml).

## Behavior notes

- Expiry is clamped to a minimum of 5 minutes and a maximum of `MAX_EXPIRY` (default 7 days).
- Filenames in URLs are cosmetic; mismatches redirect to the canonical name.
- Expired uploads return HTTP 410.
- Share codes are 6 random characters from lowercase letters and digits without `o`/`0` (about 1.5 billion combinations), longer if a collision forces it. Codes from older versions, which started at 3 characters, keep working. Files and collections draw from the same codes, so a code names one or the other.

## Limits

- When `MAX_TOTAL_STORAGE` is set, uploads that would exceed it are rejected with HTTP 507. Usage counts all uploads still on disk, including expired ones awaiting cleanup. Concurrent uploads are checked individually, so the cap can briefly overshoot by up to one `MAX_FILE_SIZE` per in-flight upload.
- Rate-limited requests get HTTP 429 with a `Retry-After` header: the whole seconds until the client's limit has a request to spare, e.g. 3 at the default 20 uploads a minute. Lookup limits slow share-code guessing, which only ever finds nothing: any request answered 404 or 410 spends from the client's lookup bucket, and while it is empty download pages, raw downloads and zips get 429, so a page with 25 thumbnails or a resumed download costs nothing. Creating a collection counts as an upload.
- A refused upload's body is read, up to `MAX_FILE_SIZE`, before the reply goes out: Firefox and Safari, still sending, would otherwise see a dropped connection instead of the 429, 401 or 413. curl sends `Expect: 100-continue` and gets the reply before sending anything.
- Limits, and the access log's `ip=`, are keyed by client IP: by default the address of the connection itself. `X-Forwarded-For` is ignored, since any client can send it. Behind a reverse proxy, set `TRUSTED_PROXIES` to the proxy's address: for requests from it, DKSend reads `X-Forwarded-For` from the right, skips addresses in `TRUSTED_PROXIES`, and takes the first one that isn't — the address your proxy saw. The proxy must append to the header, not pass the client's copy through (Caddy and Traefik do; nginx needs `proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;`).
- In Docker, a proxy on the host reaching a published port shows up as the bridge gateway (e.g. `172.17.0.1`), and a proxy container as its address on the shared network; `TRUSTED_PROXIES=172.16.0.0/12` covers Docker's default networks (`docker network inspect` shows yours). Trust only addresses nothing but your proxy connects from: with a proxy on the host, publish the port on localhost only (`-p 127.0.0.1:3000:3000`); with a proxy container, don't publish DKSend's port at all.
- **Upgrading:** earlier versions trusted `X-Forwarded-For` from anyone, so rotating the header got around the rate limits. Behind a reverse proxy without `TRUSTED_PROXIES`, every request now comes from the proxy: all clients share one rate-limit bucket and the access log shows the proxy's IP. Set `TRUSTED_PROXIES` when you upgrade.

## Database

SQLite with migrations in `migrations/`. Metadata is stored in `uploads.db` under `DATA_DIR`.

## Vendored assets

- `static/qr.js` — [qrcode-generator](https://github.com/kazuhikoarase/qrcode-generator) v2.0.4 by Kazuhiko Arase, MIT license (header retained in the file).
- `static/prism.js` — [Prism](https://github.com/PrismJS/prism) v1.30.0 by Lea Verou and contributors, MIT license (license in the file's header): the core and 25 grammars, used only to tokenize, in a worker. 65 KB, 23 KB gzipped.
