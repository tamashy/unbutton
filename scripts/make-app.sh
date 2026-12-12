#!/usr/bin/env bash
# Build a double-clickable Unbutton.app (menu bar tray app) for macOS.
#
# Usage: scripts/make-app.sh [TRAY_BINARY] [OUTPUT_DIR]
#   TRAY_BINARY  default: <repo>/target/release/unbutton-tray
#   OUTPUT_DIR   default: <repo>/dist
# Writes <OUTPUT_DIR>/Unbutton.app (replacing any existing one) and prints its path.
#
# Only uses tools that ship with macOS / Xcode CLT (plus python3 for the icon).
set -euo pipefail

die() { echo "make-app.sh: error: $*" >&2; exit 1; }
warn() { echo "make-app.sh: warning: $*" >&2; }

if [[ "$(uname -s)" != "Darwin" ]]; then
    die "this script only runs on macOS"
fi
for tool in sips iconutil codesign plutil; do
    command -v "$tool" >/dev/null 2>&1 || die "required tool not found: $tool"
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# Explicit arguments are relative to the caller's cwd; defaults are relative to the repo.
TRAY_BINARY="${1:-$REPO_ROOT/target/release/unbutton-tray}"
OUTPUT_DIR="${2:-$REPO_ROOT/dist}"
APP_NAME="Unbutton"
BUNDLE_ID="dev.unbutton.tray"
EXEC_NAME="unbutton-tray"

[[ -f "$TRAY_BINARY" ]] || die "tray binary not found: $TRAY_BINARY (build it with: cargo build --release --bin unbutton-tray)"
[[ -s "$TRAY_BINARY" ]] || die "tray binary is empty: $TRAY_BINARY"
[[ -x "$TRAY_BINARY" ]] || die "tray binary is not executable: $TRAY_BINARY"

CARGO_TOML="$REPO_ROOT/Cargo.toml"
[[ -f "$CARGO_TOML" ]] || die "cannot find $CARGO_TOML to read the version from"
# First `version = "..."` inside the [package] table.
VERSION="$(awk -F'"' '/^\[/ { sec = $0 } sec == "[package]" && /^version[[:space:]]*=/ { print $2; exit }' "$CARGO_TOML")"
[[ -n "$VERSION" ]] || die "could not read package version from $CARGO_TOML"

mkdir -p "$OUTPUT_DIR" || die "cannot create output directory: $OUTPUT_DIR"
OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd)"
APP="$OUTPUT_DIR/$APP_NAME.app"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/make-app.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

# Writes a 1024x1024 PNG: a blue monitor with a two-way arrow on a transparent
# background, mirroring make_icon() in src/bin/unbutton-tray.rs (same proportions,
# drawn with float geometry so the edges are smooth). Pure python3 stdlib.
draw_png() {
    python3 -I - "$1" <<'PYEOF'
import struct, sys, zlib

W = H = 1024
S = 800 / 28.0            # pixels per unit; the artwork spans ~28 units
CX, CY = 16.0, 15.5       # artwork centre in unit space
BLUE = bytes((0x3B, 0x82, 0xF6, 0xFF))
CLEAR = bytes((0, 0, 0, 0))

def inside(u, v):
    # Monitor frame: outer 2..30 x 3..23 with a 2-unit border.
    if 2 <= u <= 30 and 3 <= v <= 23 and not (4 <= u <= 28 and 5 <= v <= 21):
        return True
    # Stand neck and base.
    if 14 <= u <= 18 and 23 <= v <= 26:
        return True
    if 9 <= u <= 23 and 26 <= v <= 28:
        return True
    # Two-way arrow: shaft plus a triangular head at each end.
    if 9 <= u <= 23 and 12 <= v <= 14:
        return True
    if 7.5 <= u <= 12 and abs(v - 13) <= (u - 7.5):
        return True
    if 20 <= u <= 24.5 and abs(v - 13) <= (24.5 - u):
        return True
    return False

rows = bytearray()
for y in range(H):
    v = (y + 0.5 - H / 2) / S + CY
    rows.append(0)  # PNG filter type: none
    for x in range(W):
        u = (x + 0.5 - W / 2) / S + CX
        rows += BLUE if inside(u, v) else CLEAR

def chunk(tag, data):
    body = tag + data
    return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body) & 0xFFFFFFFF)

png = (b"\x89PNG\r\n\x1a\n"
       + chunk(b"IHDR", struct.pack(">IIBBBBB", W, H, 8, 6, 0, 0, 0))  # 8-bit RGBA
       + chunk(b"IDAT", zlib.compress(bytes(rows), 9))
       + chunk(b"IEND", b""))
with open(sys.argv[1], "wb") as f:
    f.write(png)
PYEOF
}

# Builds the .icns into $WORK/Unbutton.icns. Every step returns 1 on failure
# (set -e does not apply inside a function called from an `if`).
build_icon() {
    local set="$WORK/Unbutton.iconset" base="$WORK/icon-1024.png"
    command -v python3 >/dev/null 2>&1 || return 1
    draw_png "$base" || return 1
    mkdir -p "$set" || return 1
    # name:pixel-size pairs for a complete macOS .iconset.
    local spec name px
    for spec in icon_16x16:16 icon_16x16@2x:32 icon_32x32:32 icon_32x32@2x:64 \
                icon_128x128:128 icon_128x128@2x:256 icon_256x256:256 \
                icon_256x256@2x:512 icon_512x512:512 icon_512x512@2x:1024; do
        name="${spec%%:*}"
        px="${spec##*:}"
        if [[ "$px" == 1024 ]]; then
            cp "$base" "$set/$name.png" || return 1
        else
            sips -z "$px" "$px" "$base" --out "$set/$name.png" >/dev/null 2>&1 || return 1
        fi
    done
    iconutil -c icns "$set" -o "$WORK/Unbutton.icns" >/dev/null 2>&1 || return 1
    [[ -s "$WORK/Unbutton.icns" ]] || return 1
}

HAVE_ICON=0
if build_icon; then
    HAVE_ICON=1
else
    warn "could not generate the icon; the app will be built without one"
fi

# Replace any previous bundle.
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$TRAY_BINARY" "$APP/Contents/MacOS/$EXEC_NAME" || die "cannot copy tray binary into bundle"
chmod 755 "$APP/Contents/MacOS/$EXEC_NAME"

if [[ "$HAVE_ICON" == 1 ]]; then
    cp "$WORK/Unbutton.icns" "$APP/Contents/Resources/$APP_NAME.icns" || die "cannot copy icon into bundle"
fi

cat > "$APP/Contents/Info.plist" <<PLISTEOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundleDisplayName</key>
    <string>$APP_NAME</string>
    <key>CFBundleExecutable</key>
    <string>$EXEC_NAME</string>
    <key>CFBundleIdentifier</key>
    <string>$BUNDLE_ID</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleIconFile</key>
    <string>$APP_NAME</string>
    <key>LSUIElement</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
PLISTEOF

plutil -lint "$APP/Contents/Info.plist" >/dev/null || die "generated Info.plist is invalid"

# Ad-hoc signature: required for the bundle to launch on Apple Silicon.
codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || die "codesign failed for $APP"

echo "$APP"
