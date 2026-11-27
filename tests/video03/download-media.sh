#!/bin/bash
# Download original fixtures, never invoked by Cargo or by the capture runner.
set -euo pipefail
umask 077
suite=$(cd -- "$(dirname -- "$0")" && pwd -P)
media="$suite/media"
blender=https://download.blender.org/demo/movies/BBB

if [[ ${1:-} == --help ]]; then
    echo "Usage: $0 [1080p30|1080p60|2160p60|sync ...] (default: all four)"
    exit 0
fi
if (( $# == 0 )); then set -- 1080p30 1080p60 2160p60 sync; fi
for clip in "$@"; do
    case "$clip" in
        1080p30|1080p60|2160p60|sync) ;;
        *) echo "Unknown fixture: $clip (see --help)" >&2; exit 2 ;;
    esac
done
for tool in curl unzip ffprobe; do
    command -v "$tool" >/dev/null || { echo "Required tool missing: $tool" >&2; exit 1; }
done
mkdir -p -- "$media"
work=$(mktemp -d "$media/.download.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fetch() {
    curl --fail --location --proto '=https' --proto-redir '=https' \
        --connect-timeout 15 --max-time 900 --retry 2 --retry-max-time 900 \
        --silent --show-error --output "$2" "$1"
}

valid_video() {
    local codec
    codec=$(ffprobe -v error -select_streams v:0 -show_entries stream=codec_name \
        -of default=nw=1:nk=1 "$1") && [[ $'\n'$codec$'\n' == *$'\n'"$2"$'\n'* ]]
}

for clip in "$@"; do
    if [[ $clip == sync ]]; then
        name=photojoseph-sync-5994-hd.mov
        url=https://photojoseph.com/SyncTest-5994-HD
        codec=hevc
    else
        name="bbb_sunflower_${clip/p/p_}fps_normal.mp4"
        url="$blender/$name.zip"
        codec=h264
    fi
    if [[ -f $media/$name ]]; then
        valid_video "$media/$name" "$codec" || { echo "Invalid existing fixture: $media/$name (move it aside and retry)" >&2; exit 1; }
        printf 'Already staged: %s\n' "$media/$name"
        continue
    fi
    printf 'Downloading %s\n' "$name"
    if [[ $clip == sync ]]; then
        fetch "$url" "$work/$name"
    else
        fetch "$url" "$work/clip.zip"
        # Stream only the expected member. Never extract paths from the archive to disk.
        member=$(unzip -Z1 "$work/clip.zip" | awk -F/ -v name="$name" '$NF == name {print}')
        if [[ -z $member || $member == *$'\n'* ]]; then
            echo "Expected exactly one $name in $url" >&2
            exit 1
        fi
        unzip -p "$work/clip.zip" "$member" > "$work/$name"
        rm -f -- "$work/clip.zip"
    fi
    valid_video "$work/$name" "$codec" || { echo "Downloaded file is not the expected $codec video: $name" >&2; exit 1; }
    # Publish only a validated, complete file. The temporary directory is on the same volume.
    mv -n -- "$work/$name" "$media/$name"
    printf 'Staged: %s\n' "$media/$name"
done
