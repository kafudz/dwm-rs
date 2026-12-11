#!/bin/sh
# Manual runtime checks for dwm-rs on a live X session (run from a terminal
# inside it). Nothing here is destructive; it reports PASS/FAIL per check.
# Needs: xdotool, xrandr, journalctl (or set DWM_RS_LOG to a log file).
set -u
fail=0
pass() { printf 'PASS  %s\n' "$1"; }
bad()  { printf 'FAIL  %s\n' "$1"; fail=1; }
log() { if [ -n "${DWM_RS_LOG:-}" ]; then cat "$DWM_RS_LOG"; else journalctl --user -b --no-pager 2>/dev/null; fi; }

pid=$(pgrep -x dwm-rs | head -n1)
[ -n "$pid" ] && pass "dwm-rs running (pid $pid)" || { bad "dwm-rs not running"; exit 1; }

# 1. zombie cleanup: no defunct direct children of dwm-rs after launching and
#    closing a few short-lived programs.
for _ in 1 2 3 4 5; do (setsid true >/dev/null 2>&1 &) ; done
sh -c 'exit 0' & wait
sleep 1
z=$(ps -o stat= --ppid "$pid" | grep -c '^Z')
[ "$z" -eq 0 ] && pass "no zombie children of dwm-rs" || bad "$z zombie children of dwm-rs"

# 2. resize: drag-resize the active window with the keyboard-free xdotool path
#    and confirm the compositor did not disable itself.
if command -v xdotool >/dev/null 2>&1; then
    w=$(xdotool getactivewindow 2>/dev/null)
    if [ -n "$w" ]; then
        for s in 600 900 700 1000 640; do xdotool windowsize "$w" "$s" "$s"; sleep 0.1; done
        pass "resized active window five times (look for border trails)"
    fi
fi
log | tail -n 300 | grep -q "compositor stopped" \
    && bad "compositor stopped during the checks (see log)" \
    || pass "compositor still running"

# 3. RandR: re-apply the current mode, which fires a screen-change event.
if command -v xrandr >/dev/null 2>&1; then
    out=$(xrandr --query | awk '/ connected/{print $1; exit}')
    if [ -n "$out" ]; then
        xrandr --output "$out" --auto && sleep 1 && pass "RandR re-apply on $out"
    fi
fi

# 4. suspend: manual. Suspend, wake, then re-run this script; the log must
#    contain 'system resume detected' and no 'compositor stopped' afterwards.
log | grep -q "system resume detected" \
    && pass "a resume was detected earlier this boot" \
    || printf 'INFO  no suspend/resume seen yet this boot; suspend and re-run\n'

exit "$fail"
