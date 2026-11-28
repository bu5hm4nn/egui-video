#!/bin/bash
# Opt-in; never invoked by Cargo. No consent or settings changes.
set -euo pipefail
umask 077
case "${1:-}" in
    ''|--native|--ffmpeg|--all|--metal|--preflight|--self-test) ;;
    *) echo "usage: $0 [--native|--ffmpeg|--all|--metal|--preflight|--self-test]" >&2; exit 2 ;;
esac
(( $# <= 1 )) || exit 2
if [[ $(uname -s) != Darwin || $(uname -m) != arm64 ]]; then
    echo 'VIDEO-03 capture NOT RUN: requires native Apple Silicon macOS' >&2
    exit 77
fi
if (( $(sw_vers -productVersion | cut -d. -f1) < 14 )) ||
   [[ $(sw_vers -productVersion) =~ ^14\.[01]($|\.) ]]; then
    echo 'VIDEO-03 capture NOT RUN: requires macOS 14.2 or newer' >&2
    exit 77
fi
suite=$(cd -- "$(dirname -- "$0")" && pwd -P)
repo=$(cd -- "$suite/../.." && pwd -P)
real_media=()
if [[ ${VIDEO03_REAL_MEDIA:-0} == 1 && ${1:-} != --preflight && ${1:-} != --self-test ]]; then
    for name in bbb_sunflower_{1080p_30,1080p_60,2160p_60}fps_normal.mp4 photojoseph-sync-5994-hd.mov; do
        if [[ -s $suite/media/$name ]]; then real_media+=("$suite/media/$name"); fi
    done
    if (( ${#real_media[@]} == 0 )); then
        echo 'No staged media. Run tests/video03/download-media.sh first.' >&2
        exit 2
    fi
fi
work=$(mktemp -d "${TMPDIR:-/tmp}/egui-video-video03.XXXXXXXX")
helper_pid=
cleanup() {
    if [[ -n $helper_pid ]]; then
        # Only this invocation's helper, which in turn owns its player child.
        kill -TERM "$helper_pid" 2>/dev/null || true
        wait "$helper_pid" 2>/dev/null || true
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
xcrun swiftc -O -target arm64-apple-macosx14.2 "$suite"/*.swift -o "$work/capture"
if [[ ${1:-} == --self-test ]]; then
    "$work/capture" --self-test "$work"
    exit
fi
"$work/capture" --preflight
if [[ ${1:-} == --preflight ]]; then
    echo 'VIDEO-03 preflight passed (no capture performed)'
    exit
fi
cd -- "$repo"
if [[ ${1:-} == --metal ]]; then
    cargo build --offline --release -p file-player --bin file-player-e2e --no-default-features \
        --features metal-import,screen-e2e --target aarch64-apple-darwin --target-dir "$repo/target"
    cp -- "$repo/target/aarch64-apple-darwin/release/file-player-e2e" "$work/player-wgpu"
    "$work/capture" "$work" native-metal "$work/player-wgpu" ${real_media[@]+"${real_media[@]}"} &
    helper_pid=$!
    rc=0
    wait "$helper_pid" || rc=$?
    helper_pid=
    exit "$rc"
fi
case "${1:-}" in
    --ffmpeg) backends=(ffmpeg) ;;
    --all) backends=(native-macos ffmpeg) ;;
    *) backends=(native-macos) ;;
esac
for backend in "${backends[@]}"; do
    scenario="$work/$backend"
    mkdir -- "$scenario"
    playback_feature=avfoundation
    if [[ $backend == ffmpeg ]]; then playback_feature=ffmpeg-linked; fi
    for renderer in glow wgpu; do
        cargo build --offline --release -p file-player --bin file-player-e2e --no-default-features \
            --features "$playback_feature,$renderer,screen-e2e" --target aarch64-apple-darwin --target-dir "$repo/target"
        cp -- "$repo/target/aarch64-apple-darwin/release/file-player-e2e" "$scenario/player-$renderer"
    done
    if [[ $backend == ffmpeg ]]; then
        # The copied binaries resolve bundled SDL2 through @rpath beside the executable.
        cp -- "$repo/target/aarch64-apple-darwin/release/libSDL2-2.0.0.dylib" "$scenario/"
    fi
    "$work/capture" "$scenario" "$backend" "$scenario/player-glow" "$scenario/player-wgpu" ${real_media[@]+"${real_media[@]}"} &
    helper_pid=$!
    rc=0
    wait "$helper_pid" || rc=$?
    helper_pid=
    if (( rc != 0 )); then exit "$rc"; fi
done
