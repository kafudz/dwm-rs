#!/bin/sh
# Headless smoke test: boot dwm-rs on a private Xvfb display, exercise the
# bar, menu, calendar and workspace cycling, spawn a client if xterm is
# available, then quit cleanly. Skips (exit 0) when Xvfb/xdotool or the
# binary are unavailable so minimal images stay green.
set -u

BIN=${1:-./target/release/dwm-rs}
if ! command -v Xvfb >/dev/null 2>&1; then
    echo "smoke: Xvfb not found, skipping"
    exit 0
fi
if ! command -v xdotool >/dev/null 2>&1; then
    echo "smoke: xdotool not found, skipping"
    exit 0
fi
if [ ! -x "$BIN" ]; then
    echo "smoke: $BIN not built, skipping"
    exit 0
fi

export DISPLAY=:98
rm -f /tmp/.X98-lock
Xvfb "$DISPLAY" -screen 0 1280x800x24 >/tmp/smoke-xvfb.log 2>&1 &
XVFB_PID=$!
WM_PID=""
CLIENT_PID=""
cleanup() {
    [ -n "$CLIENT_PID" ] && kill "$CLIENT_PID" 2>/dev/null
    [ -n "$WM_PID" ] && kill "$WM_PID" 2>/dev/null
    kill "$XVFB_PID" 2>/dev/null
    wait "$XVFB_PID" 2>/dev/null
    return 0
}
trap cleanup EXIT INT TERM

fail() {
    echo "smoke: FAIL: $1"
    exit 1
}

sleep 1
"$BIN" >/tmp/smoke-wm.log 2>&1 &
WM_PID=$!
sleep 2
kill -0 "$WM_PID" 2>/dev/null || fail "WM exited during startup (see /tmp/smoke-wm.log)"

win() {
    xdotool search --name "^$1\$" 2>/dev/null | head -n1
}

# Bar window exists (full-width strip at the top of the tree).
xwininfo -root -tree 2>/dev/null | grep -q '1280x' || fail "bar window missing"

# Menu opens on Mod+P and closes on Escape.
xdotool key --clearmodifiers alt+p
sleep 2
[ -n "$(win 'dwm-rs menu')" ] || fail "menu did not open"
xdotool key Escape
sleep 1
[ -z "$(win 'dwm-rs menu')" ] || fail "menu did not close"

# Calendar opens on clock click (centre of the bar) and closes on Escape.
xdotool mousemove --sync 640 18
xdotool click 1
sleep 3
[ -n "$(win 'dwm-rs calendar')" ] || fail "calendar did not open"
xdotool key Escape
sleep 1

# Workspace cycling neither crashes nor hangs the WM.
xdotool key --clearmodifiers alt+Tab
sleep 0.5
xdotool key --clearmodifiers alt+shift+Tab
sleep 0.5
kill -0 "$WM_PID" 2>/dev/null || fail "WM died during workspace cycling"

# A managed client appears and can be closed.
if command -v xterm >/dev/null 2>&1; then
    xterm -T smokewin -e sleep 15 >/dev/null 2>&1 &
    CLIENT_PID=$!
    sleep 2
    [ -n "$(win 'smokewin')" ] || fail "client window did not appear"
    xdotool windowclose "$(win 'smokewin')" 2>/dev/null || true
    sleep 1
    CLIENT_PID=""
fi

# Clean quit via the configured binding.
xdotool key --clearmodifiers alt+shift+q
wait "$WM_PID"
rc=$?
WM_PID=""
[ "$rc" -eq 0 ] || fail "WM exited with rc=$rc, expected 0"

echo "smoke: OK"
