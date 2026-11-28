#!/bin/bash
# Build a local Apple Silicon release bundle. Signing/notarization is separate.
set -euo pipefail
cd "$(dirname "$0")/../.."
export CARGO_TARGET_DIR="$PWD/target"
target=aarch64-apple-darwin
features=metal-import
bundle="$CARGO_TARGET_DIR/$target/package/File Player.app"
binary="$CARGO_TARGET_DIR/$target/release/file-player"

if [[ $(uname -s) != Darwin || $(uname -m) != arm64 ]]; then
    echo 'Build this package on an Apple Silicon Mac.' >&2
    exit 2
fi
if [[ $# != 0 ]]; then
    echo "Usage: $0 (always builds the dependency-free native playback variant)" >&2
    exit 2
fi

graph=$(cargo tree -p file-player --no-default-features --features "$features" --target "$target" -e normal,build)
if printf '%s\n' "$graph" | grep -Eiq '(^|[^[:alnum:]_])(ffmpeg(-sys)?-next|sdl2(-sys)?)( |$)'; then
    echo 'Unexpected FFmpeg or SDL2 build dependency' >&2
    exit 1
fi
cargo build --release -p file-player --bin file-player --no-default-features --features "$features" --target "$target"
links=$(otool -L "$binary")
if printf '%s\n' "$links" | grep -Eiq '(libav(codec|device|filter|format|util)|libsw(scale|resample)|libSDL|/opt/homebrew/|/usr/local/)'; then
    echo 'Unexpected external library linkage' >&2
    exit 1
fi
if [[ -e "$bundle" ]]; then
    echo "Bundle already exists; move it aside before rebuilding: $bundle" >&2
    exit 1
fi
mkdir -p "$bundle/Contents/MacOS"
install -m 755 "$binary" "$bundle/Contents/MacOS/file-player"
cat > "$bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>org.egui-video.file-player</string>
  <key>CFBundleName</key><string>File Player</string>
  <key>CFBundleExecutable</key><string>file-player</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
/usr/bin/plutil -lint "$bundle/Contents/Info.plist"
printf '%s\n' "$bundle"
