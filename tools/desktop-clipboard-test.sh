#!/usr/bin/env bash
# The desktop clipboard between two programs, for real: a magnet link copied in
# one turns up in NanoTorrent's Add magnet box. Runs the two ignored tests in
# src/ui_slint/desktop_clipboard.rs inside a nested, off-screen KWin
# (--virtual): once on its Wayland, once on X11 through its Xwayland.
#
# Never on the session you are working in, whose clipboard the tests would
# read and replace. The nested KWin gets its own D-Bus, its own runtime folder
# and its own XDG folders, so it neither talks to the desktop you are on nor
# writes its output and shortcut settings over yours. Nothing appears on
# screen.
#
# Needs kwin_wayland (Plasma 6) and dbus-run-session.
#
#   tools/desktop-clipboard-test.sh
set -euo pipefail

if [ -n "${NT_INSIDE:-}" ]; then
    # Inside the nested session. X11 is the same session without the Wayland
    # socket, which is how winit decides.
    [ "$NT_MODE" = x11 ] && unset WAYLAND_DISPLAY
    set +e
    SLINT_BACKEND=winit-skia-software NT_CLIPBOARD_DESKTOP=1 "$NT_TEST_EXE" \
        --ignored --exact ui_slint::desktop_clipboard::a_magnet_copied_in_another_program_fills_add_magnet \
        --nocapture >"$NT_RESULT.log" 2>&1
    echo $? >"$NT_RESULT"
    exit 0
fi

root=$(cd "$(dirname "$0")/.." && pwd)
exe=$(cd "$root" && cargo test --bin nanotorrent-gui --no-run 2>&1 |
    sed -n 's/.*Executable unittests src\/main.rs (\(.*\))/\1/p' | tail -1)
[ -n "$exe" ] || { echo "the tests did not build" >&2; exit 1; }
case $exe in /*) ;; *) exe=$root/$exe ;; esac

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
for d in config data cache state runtime; do mkdir -p "$scratch/$d"; done
chmod 700 "$scratch/runtime"

failed=0
for mode in wayland x11; do
    result=$scratch/$mode.status
    env -u DISPLAY -u WAYLAND_DISPLAY \
        XDG_CONFIG_HOME="$scratch/config" XDG_DATA_HOME="$scratch/data" \
        XDG_CACHE_HOME="$scratch/cache" XDG_STATE_HOME="$scratch/state" \
        XDG_RUNTIME_DIR="$scratch/runtime" \
        NT_INSIDE=1 NT_MODE="$mode" NT_TEST_EXE="$exe" NT_RESULT="$result" \
        timeout 120 dbus-run-session -- kwin_wayland --virtual --xwayland \
            --no-lockscreen --no-global-shortcuts --no-kactivities \
            --socket nt-clipboard --width 1024 --height 768 \
            --exit-with-session "$0" >"$scratch/$mode.kwin.log" 2>&1 || true
    if [ "$(cat "$result" 2>/dev/null)" = 0 ]; then
        echo "$mode: ok"
    else
        failed=1
        echo "$mode: FAILED"
        tail -n 30 "$result.log" 2>/dev/null || tail -n 30 "$scratch/$mode.kwin.log"
    fi
done
exit $failed
