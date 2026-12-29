#!/usr/bin/env bash
# Smoke-tests a built image: health, a token-protected upload and its raw
# download, page, JSON info and delete, a collection, its resumable zip and
# deleting one of its files, and that it runs as non-root. Needs docker, curl, jq, sha256sum and python3.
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

curl -fs -X POST -H "X-Upload-Token: $token" "$base/collections" >"$work/collection.json" || fail "create a collection"
collection=$(jq -r .code "$work/collection.json")
head -c 4096 /dev/urandom >"$work/second.bin"
for file in payload second.bin; do
  curl -fs -H "X-Upload-Token: $token" -H "X-Collection-Token: $(jq -r .delete_token "$work/collection.json")" \
    --upload-file "$work/$file" "$base/?name=$file&collection=$collection" >"$work/$file.json" ||
    fail "upload $file into the collection"
done
collection_url=$(jq -r .page_url "$work/collection.json")
zip_url=$(jq -r .zip_url "$work/collection.json")
curl -fsL -H 'Accept: text/html' "$collection_url" >"$work/collection.html" || fail "collection page"
grep -q 'second.bin' "$work/collection.html" || fail "the collection page does not list its files"
curl -fs -D "$work/zip.headers" "$zip_url" >"$work/collection.zip" || fail "collection zip"
python3 -I -m zipfile -e "$work/collection.zip" "$work/unzipped" || fail "the zip does not open"
for file in payload second.bin; do
  cmp -s "$work/$file" "$work/unzipped/$file" || fail "$file in the zip differs"
done
ok "collection $collection: page, zip holds both files byte for byte"

etag=$(tr -d '\r' <"$work/zip.headers" | awk 'tolower($1) == "etag:" { print $2 }')
head -c 100000 "$work/collection.zip" >"$work/resumed.zip"
# curl -C - fails unless the reply is 206 from where the file stops
curl -fs -C - -H "If-Range: $etag" -o "$work/resumed.zip" "$zip_url" || fail "Download all does not resume"
cmp -s "$work/collection.zip" "$work/resumed.zip" || fail "the resumed zip differs"
[[ $(status_of -r 100000- -H 'If-Range: "stale"' "$zip_url") == 200 ]] || fail "a stale If-Range did not get the whole zip"
ok "Download all resumes from byte 100000, and restarts when the zip changed"

curl -fs -X DELETE "$(jq -r .delete_url "$work/second.bin.json")" >/dev/null || fail "delete one file of the collection"
jq -e '[.files[].filename] == ["payload"]' <(curl -fs -H 'Accept: application/json' "$collection_url") >/dev/null ||
  fail "the collection still lists the deleted file"
curl -fs "$zip_url" >"$work/after.zip" || fail "collection zip after deleting a file"
python3 -I -m zipfile -e "$work/after.zip" "$work/after" || fail "the zip does not open after deleting a file"
[[ $(ls "$work/after") == payload ]] || fail "the zip still holds the deleted file"
ok "one file deleted from the collection, the rest still listed and zipped"

curl -fs -X DELETE "$(jq -r .delete_url "$work/collection.json")" >/dev/null || fail "delete the collection"
[[ $(status_of "$zip_url") == 404 ]] || fail "the zip is still served after delete"
ok "collection deleted, then 404"
