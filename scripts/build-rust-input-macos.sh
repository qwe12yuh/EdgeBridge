#!/bin/sh
# SPDX-License-Identifier: MIT
set -eu

project_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
build_root="${EDGE_BRIDGE_BUILD_ROOT:-$project_dir/build}"
app="$build_root/EdgeBridgeRustInput.app"
target_dir="${CARGO_TARGET_DIR:-$project_dir/rust/target}"

CARGO_TARGET_DIR="$target_dir" cargo build --locked --release --manifest-path "$project_dir/rust/Cargo.toml" --bins
mkdir -p "$app/Contents/MacOS"
install -m 755 "$target_dir/release/edgebridge-input" "$app/Contents/MacOS/edgebridge-input"
install -m 755 "$target_dir/release/edgebridge-stage" "$build_root/edgebridge-stage"

python3 - "$app" <<'PY'
from pathlib import Path
import plistlib, sys

app = Path(sys.argv[1])
(app / "Contents" / "Info.plist").write_bytes(plistlib.dumps({
    "CFBundleIdentifier": "dev.edgebridge.rust-input",
    "CFBundleName": "EdgeBridge Rust Input",
    "CFBundleDisplayName": "EdgeBridge Rust Input",
    "CFBundleExecutable": "edgebridge-input",
    "CFBundlePackageType": "APPL",
    "CFBundleVersion": "1",
    "LSUIElement": True,
}))
PY
xattr -d com.apple.FinderInfo "$app" 2>/dev/null || true
codesign --force --sign - "$app"
codesign --verify --strict "$app"
printf '%s\n' "$app"
