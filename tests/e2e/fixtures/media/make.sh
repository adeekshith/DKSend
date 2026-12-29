#!/bin/sh
# Regenerates the media fixtures: one second of test pattern and tone, kept
# tiny. Needs ffmpeg with libvpx, libwebp, libaom, libmp3lame and libopus, e.g.
#   docker run --rm -v "$PWD":/out -w /out alpine:3 sh -c 'apk add ffmpeg && sh make.sh'
# doc.pdf is written by hand: one page that says "Hello, PDF".
set -e
ff() { ffmpeg -hide_banner -loglevel error -y "$@"; }
V="-f lavfi -i testsrc2=size=96x64:rate=10:duration=1"
A="-f lavfi -i sine=frequency=440:duration=1:sample_rate=48000"
ff $V -frames:v 1 clip.png
ff $V -frames:v 1 -q:v 8 clip.jpg
ff $V -frames:v 1 clip.gif
ff $V -frames:v 1 -c:v libwebp -quality 40 clip.webp
ff $V -frames:v 1 -c:v libaom-av1 -still-picture 1 -crf 50 clip.avif
ff -f lavfi -i color=c=steelblue:size=2400x160 -frames:v 1 wide.png
ff -f lavfi -i color=c=seagreen:size=120x2400 -frames:v 1 tall.png
ff $V $A -c:v libx264 -b:v 40k -c:a aac -b:a 16k -shortest -movflags +faststart clip.mp4
ff $V $A -c:v libvpx -b:v 40k -c:a libopus -b:a 16k -shortest clip.webm
ff $A -c:a libmp3lame -b:a 16k clip.mp3
ff $A -c:a aac -b:a 16k clip.m4a
ff $A -c:a aac -b:a 16k -f adts clip.aac
ff $A -c:a libopus -b:a 12k clip.opus
ff $A -c:a libvorbis -q:a 0 clip.ogg
ff -f lavfi -i sine=frequency=440:duration=0.25:sample_rate=8000 -c:a pcm_u8 clip.wav
ff -f lavfi -i sine=frequency=440:duration=0.25:sample_rate=8000 -c:a flac clip.flac
