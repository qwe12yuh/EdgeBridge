#!/bin/sh
# SPDX-License-Identifier: MIT
set -eu

project_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
build_root="${EDGE_BRIDGE_BUILD_ROOT:-$project_dir/build}"
app="$build_root/EdgeBridgeRust.app"
target_dir="${CARGO_TARGET_DIR:-$project_dir/rust/target}"

CARGO_TARGET_DIR="$target_dir" cargo rustc --locked --release --manifest-path "$project_dir/rust/Cargo.toml" \
    --lib --features macos-app --crate-type staticlib
CARGO_TARGET_DIR="$target_dir" cargo build --locked --release --manifest-path "$project_dir/rust/Cargo.toml" --bin edgebridge-stage
mkdir -p "$app/Contents/MacOS"
swiftc -D EDGE_BRIDGE_COMBINED -import-objc-header "$project_dir/native/macos/EdgeBridgeRust.h" \
    "$project_dir/native/macos/GestureLab.swift" "$target_dir/release/libedgebridge_core.a" \
    -framework CoreGraphics -framework CoreFoundation -framework ApplicationServices \
    -framework Security -framework SystemConfiguration -o "$app/Contents/MacOS/edgebridge-input"
install -m 755 "$target_dir/release/edgebridge-stage" "$build_root/edgebridge-stage"
python3 - "$app" <<'PY'
from pathlib import Path
import plistlib, sys

app = Path(sys.argv[1])
(app / "Contents" / "Info.plist").write_bytes(plistlib.dumps({
    "CFBundleIdentifier": "dev.edgebridge.rust",
    "CFBundleName": "EdgeBridge Rust",
    "CFBundleDisplayName": "EdgeBridge Rust",
    "CFBundleExecutable": "edgebridge-input",
    "CFBundlePackageType": "APPL",
    "CFBundleVersion": "1",
    "LSUIElement": True,
}))
PY
xattr -d com.apple.FinderInfo "$app" 2>/dev/null || true
codesign --force --sign "${EDGE_BRIDGE_SIGNING_IDENTITY:--}" "$app"
codesign --verify --strict "$app"
printf '%s\n' "$app"
