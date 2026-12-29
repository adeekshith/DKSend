#!/bin/sh
# Renders the app icons from the favicon mark in templates/base.html, so the
# installed app and the browser tab show the same thing. Needs rsvg-convert;
# without it, from the repo root:
#   docker run --rm -u "$(id -u)" -v "$PWD":/w -w /w alpine:3 \
#     sh -c 'apk add -q rsvg-convert && static/icons/generate.sh'
# (apk needs root: drop -u and chown the PNGs afterwards.)
set -eu
cd "$(dirname "$0")"

mark=$(grep -o "data:image/svg+xml,[^\"]*" ../../templates/base.html |
  sed 's|^data:image/svg+xml,||; s/%3C/</g; s/%3E/>/g; s/%23/#/g')
case $mark in
  '' | *%*) echo "generate.sh: could not decode the favicon in base.html" >&2; exit 1 ;;
esac
# Android's maskable icons and iOS home-screen icons get the OS's own shape,
# so they fill the square instead of carrying the favicon's rounded corners.
full_bleed=$(printf '%s' "$mark" | sed "s/ rx='7'//")

render() { printf '%s' "$2" | rsvg-convert -w "$1" -h "$1" -o "$3"; }
render 192 "$mark" icon-192.png
render 512 "$mark" icon-512.png
render 512 "$full_bleed" icon-maskable-512.png
render 180 "$full_bleed" apple-touch-icon.png
