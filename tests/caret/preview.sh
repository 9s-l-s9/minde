#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# The nested RGB recording has a bottom-left origin. Show the real browser
# field at native resolution. Keep presentation timestamps for both clips.
set -eu
dir=${1:?pass the capture directory}
case "${2:-zen}" in
    zen) crop=640:216:204:112 ;;
    chromium) crop=640:216:20:226 ;;
    cross) crop=1280:320:0:0 ;;
    *) exit 2 ;;
esac
ffmpeg -v error -y -filter_complex_threads 1 -threads 1 -i "$dir/trail.mkv" \
    -filter_complex "vflip,crop=$crop,split=2[a][b];[a]fps=60[normal];[b]setpts=4*PTS,fps=60[slow]" \
    -map '[normal]' -threads 1 -pix_fmt yuv420p -crf 12 -movflags +faststart "$dir/trail.mp4" \
    -map '[slow]' -threads 1 -pix_fmt yuv420p -crf 12 -movflags +faststart "$dir/trail-slow.mp4"
