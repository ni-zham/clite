#!/usr/bin/env bash
# Run the computer tool's real-screen tests (crates/clite-computer/tests/real_screen.rs) on a
# virtual X server: Xvfb with the openbox window manager, driven with xmessage, xsetroot and
# xdotool. Needs those programs and the X11 build dependencies (see README).
#
#   scripts/uji-layar-x11.sh
set -euo pipefail
cd "$(dirname "$0")/.."
for tool in Xvfb openbox xmessage xsetroot xdotool; do
    command -v "$tool" >/dev/null || { echo "missing: $tool" >&2; exit 2; }
done
screen=":$((90 + RANDOM % 9))"
Xvfb "$screen" -screen 0 1280x800x24 >/dev/null 2>&1 &
xvfb=$!
trap 'kill $wm $xvfb 2>/dev/null || true' EXIT
sleep 1
DISPLAY="$screen" openbox >/dev/null 2>&1 &
wm=$!
sleep 1
DISPLAY="$screen" cargo test -p clite-computer --features x11 --test real_screen -- --ignored --test-threads=1 --nocapture
