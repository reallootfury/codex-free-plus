#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
ROOT="$(pwd)"
OUT="$ROOT/target/macos-manager"
APP="$HOME/Applications/Codex Free Plus.app"
BUNDLE=0
CHECK=0
BENCH=0
BUILD_ONLY=0
STAGE_SOURCE=
case "${1:-}" in
  "") ;;
  --check) CHECK=1 ;;
  --bench-manager) CHECK=1; BENCH=1 ;;
  --build-only|--app-only) BUILD_ONLY=1 ;;
  --retire-preview) exec python3 packaging/retire_macos_preview.py ;;
  --bundle-server) BUNDLE=1; APP="$ROOT/target/plus-dist/Codex Free Plus.app" ;;
  --stage-release)
    test "$#" -eq 2 || { printf 'Pass the absolute path to one tested release executable.\n' >&2; exit 2; }
    STAGE_SOURCE="${2:?Pass the absolute path to a tested release executable}"
    ;;
  *) printf 'Usage: %s [--check | --bench-manager | --build-only | --retire-preview | --bundle-server | --stage-release ABSOLUTE_PATH]\n' "$0" >&2; exit 2 ;;
esac
ARCH="$(uname -m)"
case "$ARCH" in arm64|x86_64) ;; *) printf 'Unsupported macOS architecture\n' >&2; exit 2;; esac
TARGET="$ARCH-apple-macosx13.0"
if [ -n "$STAGE_SOURCE" ]; then
    case "$STAGE_SOURCE" in
        /*) ;;
        *) printf 'Pass an absolute release executable path.\n' >&2; exit 2 ;;
    esac
    if [ ! -f "$STAGE_SOURCE" ] || [ ! -x "$STAGE_SOURCE" ] || [ -L "$STAGE_SOURCE" ]; then
        printf 'The release path must name a regular executable file.\n' >&2; exit 2
    fi
    stage="$ROOT/target/staged-release"
    if [ -L "$ROOT/target" ] || [ -L "$stage" ]; then
        printf 'The staging directories must be local directories.\n' >&2; exit 2
    fi
    umask 077
    mkdir -p "$stage"
    if [ -d "$stage/current" ] || [ -L "$stage/current" ]; then
        printf 'Expected a regular staging receipt.\n' >&2; exit 2
    fi
    scratch="$(mktemp -d "$stage/release.XXXXXXXX")"
    trap 'if [ -n "$scratch" ]; then rm -rf "$scratch"; fi' EXIT
    install -m 755 "$STAGE_SOURCE" "$scratch/codex-free"
    "$scratch/codex-free" --version
    swiftc -O -target "$TARGET" macos-app/SentenceEmbed.swift -framework NaturalLanguage -o "$scratch/codex-free-nl-embed"
    codesign --force --sign - "$scratch/codex-free-nl-embed"
    printf '%s\n' "${scratch##*/}" > "$scratch/.selected"
    candidate="$scratch"
    scratch=
    mv -f "$candidate/.selected" "$stage/current"
    printf 'Staged %s\n' "$candidate/codex-free"
    exit 0
fi
if [ "$BUNDLE" = 0 ] && [ "$CHECK" = 0 ] && [ "$BUILD_ONLY" = 0 ]; then
    APP="$(python3 packaging/retire_macos_preview.py --install-target)"
    if [ -d "$APP" ] && [ ! -w "$APP" ]; then
        printf 'Existing installation is not writable: %s\nUse Finder to replace this app; no second copy was created.\n' "$APP" >&2
        exit 1
    fi
fi
mkdir -p "$OUT"
swiftc -O -swift-version 5 -target "$TARGET" macos-app/BridgeCore.swift macos-app/CoreTests.swift -o "$OUT/core-tests"
"$OUT/core-tests"
if [ "$BENCH" = 1 ]; then
    "$OUT/core-tests" --bench-events
    "$OUT/core-tests" --bench-listener
fi
if [ "$CHECK" = 1 ]; then
    swiftc -swift-version 5 -target "$TARGET" -typecheck macos-app/BridgeCore.swift macos-app/CodexFreeApp.swift -framework AppKit -framework SwiftUI
    printf '%s\n' 'Core tests and application typecheck passed. No application bundle created or installed.'
    exit 0
fi
swiftc -O -swift-version 5 -target "$TARGET" macos-app/BridgeCore.swift macos-app/CodexFreeApp.swift -framework AppKit -framework SwiftUI -o "$OUT/CodexFree"
swiftc -O -target "$TARGET" macos-app/MakeIcon.swift -framework AppKit -o "$OUT/make-icon"
"$OUT/make-icon" "$OUT/AppIcon.icns" "$OUT/AppIcon.png"
if [ "$BUILD_ONLY" = 1 ]; then
    printf 'Built GUI executable and icon in %s (no application bundle created).\n' "$OUT"
    exit 0
fi
if [ "$BUNDLE" = 0 ] && pgrep -x CodexFree >/dev/null; then
    printf '%s\n' 'Quit the desktop manager before replacing its installed bundle. Existing bridge processes are not stopped by this script.' >&2
    exit 1
fi
if [ "$BUNDLE" = 0 ]; then
    selected="$(python3 packaging/retire_macos_preview.py --install-target)"
    if [ "$selected" != "$APP" ]; then
        printf 'Installation location changed during the build; rerun the installer.\n' >&2
        exit 1
    fi
fi
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
install -m 755 "$OUT/CodexFree" "$APP/Contents/MacOS/CodexFree"
install -m 644 macos-app/Info.plist "$APP/Contents/Info.plist"
install -m 644 "$OUT/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"
install -m 644 packaging/development_tools.py "$APP/Contents/Resources/development_tools.py"
# Remove obsolete helper files left by previous builds.
for helper in codex-free-desktop-assist codex-free-desktop-assist.exe codex-free-wgc-preview codex-free-wgc-preview.exe; do
    rm -f "$APP/Contents/Resources/$helper" "$OUT/$helper"
done
if [ "$BUNDLE" = 1 ]; then
    test -x "$ROOT/target/release/codex-free"
    install -m 755 "$ROOT/target/release/codex-free" "$APP/Contents/Resources/codex-free"
    install -m 644 LICENSE "$APP/Contents/Resources/LICENSE"
    swiftc -O -target "$TARGET" macos-app/SentenceEmbed.swift -framework NaturalLanguage -o "$OUT/codex-free-nl-embed"
    install -m 755 "$OUT/codex-free-nl-embed" "$APP/Contents/Resources/codex-free-nl-embed"
    install -m 755 "$OUT/codex-free-nl-embed" "$ROOT/target/release/codex-free-nl-embed"
    codesign --force --sign - "$APP/Contents/Resources/codex-free-nl-embed"
    codesign --force --sign - "$APP/Contents/Resources/codex-free"
fi
plutil -lint "$APP/Contents/Info.plist"
codesign --force --sign - "$APP"
codesign --verify --strict "$APP"
file "$APP/Contents/MacOS/CodexFree"
du -sh "$APP"
printf 'Built %s\n' "$APP"
if [ "$BUNDLE" = 0 ]; then
    python3 packaging/retire_macos_preview.py
fi
