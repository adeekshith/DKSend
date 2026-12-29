#!/usr/bin/env bash
# Smoke-tests a built image: health, a token-protected upload and its raw
# download, page, JSON info and delete, and that it runs as non-root.
# Needs docker, curl, jq and sha256sum.
#
#   docker build -t dksend:smoke . && tests/smoke.sh dksend:smoke
set -euo pipefail

image=${1:?usage: tests/smoke.sh <image>}
token=smoke-upload-token
container=dksend-smoke-$$
work=$(mktemp -d)

cleanup() {
  local status=$?
  if ((status != 0)); then
    docker logs "$container" 2>&1 | tail -n 40 >&2 || true
  fi
  docker rm -fv "$container" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

ok() { echo "ok: $*"; }

status_of() { curl -s -o /dev/null -w '%{http_code}' "$@"; }

# An anonymous volume starts with the image's own /data, ownership included
docker run -d --name "$container" -p 127.0.0.1::3000 --mount type=volume,target=/data \
  -e UPLOAD_TOKEN="$token" "$image" >/dev/null
base="http://$(docker port "$container" 3000/tcp | head -n 1)"

for _ in $(seq 50); do
  curl -fs "$base/healthz" >"$work/health.json" 2>/dev/null && break
  sleep 0.2
done
jq -e '.status == "ok"' "$work/health.json" >/dev/null || fail "/healthz did not report ok"
ok "/healthz"

uid=$(docker exec "$container" awk '/^Uid:/ { print $2 }' /proc/1/status)
((uid != 0)) || fail "the server runs as root"
ok "runs as uid $uid"

curl -fs "$base/static/app.css" >/dev/null || fail "static assets are missing"
jq -e '.openapi' <(curl -fs "$base/openapi.json") >/dev/null || fail "/openapi.json"
ok "static assets and /openapi.json"

curl -fs -D "$work/manifest.headers" "$base/manifest.webmanifest" >"$work/manifest.json" || fail "/manifest.webmanifest"
grep -qi '^content-type: application/manifest+json' "$work/manifest.headers" || fail "the manifest's content type"
jq -e '.share_target.action == "/share" and (.icons | length) >= 3' "$work/manifest.json" >/dev/null ||
  fail "the manifest lacks its share target or icons"
for icon in $(jq -r '.icons[].src' "$work/manifest.json"); do
  [[ $(curl -fs -o /dev/null -w '%{content_type}' "$base$icon") == image/png ]] || fail "icon $icon"
done
[[ $(curl -fs -o /dev/null -w '%{content_type}' "$base/sw.js") == text/javascript* ]] || fail "/sw.js"
[[ $(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' -F files=@/dev/null "$base/share") == "303 $base/?shared=unavailable" ]] ||
  fail "a share with no worker running is not sent back to the upload page"
ok "manifest and its icons, /sw.js, and /share without a worker"

head -c 1048576 /dev/urandom >"$work/payload"
sha=$(sha256sum "$work/payload" | cut -d ' ' -f 1)

[[ $(status_of --upload-file "$work/payload" "$base/smoke.bin") == 401 ]] ||
  fail "an upload without the token was not refused"
curl -fs -H "X-Upload-Token: $token" --upload-file "$work/payload" "$base/smoke.bin" >"$work/upload.json" ||
  fail "upload with the token"
jq -e --arg sha "$sha" '.sha256 == $sha' "$work/upload.json" >/dev/null || fail "upload reported another SHA-256"
code=$(jq -r .code "$work/upload.json")
ok "upload $code, 401 without the token"

raw_url=$(jq -r .raw_download_url "$work/upload.json")
[[ $(curl -fs "$raw_url" | sha256sum | cut -d ' ' -f 1) == "$sha" ]] || fail "raw download differs"
ok "raw download matches SHA-256"

page_url=$(jq -r .download_page_url "$work/upload.json")
# The short page URL redirects to the one with the filename
curl -fsL -H 'Accept: text/html' "$page_url" >"$work/page.html" || fail "download page"
grep -q 'smoke.bin' "$work/page.html" || fail "the download page does not name the file"
curl -fsL -H 'Accept: application/json' "$base/$code" >"$work/info.json" || fail "JSON info"
jq -e --arg sha "$sha" '.filename == "smoke.bin" and .size_bytes == 1048576 and .sha256 == $sha' \
  "$work/info.json" >/dev/null || fail "JSON info does not describe the upload"
ok "download page and JSON info"

curl -fs -X DELETE "$(jq -r .delete_url "$work/upload.json")" >/dev/null || fail "delete with the token"
for url in "$raw_url" "$page_url"; do
  [[ $(status_of "$url") == 404 ]] || fail "$url still served after delete"
done
ok "deleted, then 404"
