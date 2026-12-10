#!/bin/sh
# Works in source and portable distributions without changing the system.
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
# Retain --classic as an alias for existing shortcuts.
case "${1:-}" in
    ''|--classic) [ "$#" -le 1 ] || exit 2 ;;
    *) printf '%s\n' 'Usage: launch_control_panel.sh [--classic]. The experimental Rust GUI has been retired.' >&2; exit 2 ;;
esac
PYTHON=${PYTHON:-python3}
if ! command -v "$PYTHON" >/dev/null 2>&1; then
    printf '%s\n' 'Python 3 is required for the optional control panel.' >&2
    exit 1
fi
# The panel validates Tk itself; avoid launching a separate interpreter
# and importing the entire GUI toolkit twice on every Linux launch.
exec "$PYTHON" -B "$HERE/control_panel.py"
