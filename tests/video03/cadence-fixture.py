#!/usr/bin/env python3
"""Generate or validate the silent VIDEO-04 cadence oracle (see cadence-fixture.md)."""

import argparse
from io import BufferedReader
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "target/video04/cadence-fixture"
SIZES = {"2160p": (3840, 2160), "1080p": (1920, 1080)}
W, H = 320, 180
FPS, COUNT, TIMESCALE = 60, 840, 60000
STEP = TIMESCALE // FPS
OFF, ON, BACKGROUND = 32, 224, 96
TOP = (1, 1, 0, 1, 0, 0, 1, 0)
TAIL = (0, 0, 1, 0, 1)
CENTERS = [(76 + 24 * col, 48 + 22 * row) for row in range(3) for col in range(8)]
SEGMENTS = ((4, 0, 14, 4), (14, 4, 18, 16), (14, 20, 18, 32),
            (4, 32, 14, 36), (0, 20, 4, 32), (0, 4, 4, 16), (4, 16, 14, 20))
DIGITS = ("abcdef", "bc", "abdeg", "abcdg", "bcfg",
          "acdfg", "acdefg", "abc", "abcdefg", "abcdfg")
COLOR = dict(color_range="tv", color_space="bt709", color_transfer="bt709",
             color_primaries="bt709")
FFMPEG = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin", "-xerror"]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def paint(luma, x0, y0, x1, y1, value):
    line = bytes([value]) * (x1 - x0)
    for y in range(y0, y1):
        luma[y * W + x0:y * W + x1] = line


def encode(path, width, height):
    cmd = FFMPEG + [
        "-n", "-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", f"{W}x{H}",
        "-framerate", str(FPS), "-i", "pipe:0", "-map", "0:v:0", "-an",
        "-vf", "setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709,"
        f"scale={width}:{height}:flags=neighbor:in_range=tv:out_range=tv,setsar=1",
        "-c:v", "libx264", "-preset", "veryfast", "-crf", "19", "-profile:v", "high",
        "-pix_fmt", "yuv420p", "-g", "1", "-bf", "0", "-tag:v", "avc1",
        "-color_range", "tv", "-colorspace", "bt709", "-color_trc", "bt709",
        "-color_primaries", "bt709", "-video_track_timescale", str(TIMESCALE),
        "-use_editlist", "0", "-movflags", "+faststart+write_colr", str(path),
    ]
    neutral = bytes([128]) * (W * H // 2)
    blank = bytes([BACKGROUND]) * (W * H)
    with subprocess.Popen(cmd, stdin=subprocess.PIPE) as proc:
        assert proc.stdin is not None  # Popen requested a pipe.
        for ordinal in range(COUNT):
            luma = bytearray(blank)
            data = tuple((ordinal >> bit) & 1 for bit in range(10))
            marker = TOP + data + (sum(data) % 2,) + TAIL
            for (x, y), bit in zip(CENTERS, marker):
                paint(luma, x - 9, y - 8, x + 9, y + 8, ON if bit else OFF)
            for pos, digit in enumerate(f"{ordinal:03d}"):
                for segment in DIGITS[int(digit)]:
                    x0, y0, x1, y1 = SEGMENTS[ord(segment) - ord("a")]
                    x = 126 + 25 * pos
                    paint(luma, x + x0, 116 + y0, x + x1, 116 + y1, ON)
            proc.stdin.write(luma + neutral)
        proc.stdin.close()
        require(proc.wait() == 0, "FFmpeg encode failed")


def only(entries, label):
    require(len(entries) == 1, f"expected exactly one {label}, found {len(entries)}")
    return entries[0]


def boxes(f, start, end):
    """Read bounded MP4 box headers, without loading the media payload."""
    result = []
    while start < end:
        f.seek(start)
        require(end - start >= 8, "truncated MP4 box header")
        size, kind = struct.unpack(">I4s", f.read(8))
        header = 8
        if size == 1:
            require(end - start >= 16, "truncated MP4 extended size")
            size, = struct.unpack(">Q", f.read(8))
            header = 16
        elif size == 0:
            size = end - start
        require(header <= size <= end - start, f"invalid MP4 box size for {kind!r}")
        result.append((kind, start + header, start + size))
        start += size
    return result


def box(entries, kind):
    return only([(start, end) for name, start, end in entries if name == kind], kind.decode())


def validate_mp4(path, width, height):
    # ffprobe may merge the SPS and container tags. Inspect the sample entry directly.
    with path.open("rb") as f:
        entries = boxes(f, 0, path.stat().st_size)
        for kind in (b"moov", b"trak"):
            entries = boxes(f, *box(entries, kind))
        require(not any(name == b"edts" for name, _, _ in entries), "unexpected edit list")
        start, end = box(entries, b"tkhd")
        require(end - start >= 44, "truncated track header")
        f.seek(end - 44)  # Both tkhd versions end with the matrix and 16.16 display size.
        require(struct.unpack(">11I", f.read(44)) ==
                (65536, 0, 0, 0, 65536, 0, 0, 0, 1 << 30, width << 16, height << 16),
                "unexpected track transform/display size")
        for kind in (b"mdia", b"minf", b"stbl"):
            entries = boxes(f, *box(entries, kind))
        start, end = box(entries, b"stsd")
        f.seek(start)
        require(end - start >= 8 and f.read(8) == bytes.fromhex("00000000 00000001"),
                "expected one sample description")
        kind, start, end = only(boxes(f, start + 8, end), "sample entry")
        require(kind == b"avc1" and end - start >= 78, "expected avc1 visual sample entry")
        f.seek(start + 24)
        require(struct.unpack(">HH", f.read(4)) == (width, height), "sample entry raster mismatch")
        entries = boxes(f, start + 78, end)
        require(not any(name == b"clap" for name, _, _ in entries), "unexpected clean aperture box")
        if any(name == b"pasp" for name, _, _ in entries):
            start, end = box(entries, b"pasp")
            f.seek(start)
            require(end - start == 8 and f.read(8) == struct.pack(">II", 1, 1), "non-1:1 pasp")
        start, end = box(entries, b"colr")
        f.seek(start)
        require(end - start == 11 and f.read(11) == struct.pack(">4sHHHB", b"nclx", 1, 1, 1, 0),
                "expected nclx primaries=1 transfer=1 matrix=1 full_range_flag=0")
    print("MP4: one avc1 sample entry, nclx=1/1/1 limited, no clap/edit list")


def probe(args, stdin=None):
    return json.loads(subprocess.check_output(
        ["ffprobe", "-v", "error", "-of", "json"] + args, stdin=stdin))


def expect(values, label, **expected):
    for key, value in expected.items():
        require(values.get(key) == value, f"{label}: {key}={values.get(key)!r}, expected {value!r}")


def validate_probe(path, width, height):
    report = probe(["-show_streams", "-show_format", "-show_frames", str(path)])
    stream = only(report["streams"], "stream")
    picture = dict(width=width, height=height, sample_aspect_ratio="1:1", pix_fmt="yuv420p")
    expect(stream, "MP4 stream", codec_type="video", codec_name="h264", codec_tag_string="avc1",
           has_b_frames=0, r_frame_rate="60/1", avg_frame_rate="60/1", time_base="1/60000",
           start_pts=0, duration_ts=COUNT * STEP, nb_frames=str(COUNT), **picture, **COLOR)
    require(not stream.get("side_data_list"), "unexpected stream side data (e.g. display transform)")
    expect(report["format"], "MP4 format", duration="14.000000", nb_streams=1)
    frames = report["frames"]
    require(len(frames) == COUNT, f"ffprobe decoded {len(frames)} frames, expected {COUNT}")
    for i, frame in enumerate(frames):
        expect(frame, f"frame {i}", pts=i * STEP, key_frame=1, pict_type="I", interlaced_frame=0,
               **picture, **COLOR)
        require(frame.get("duration", frame.get("pkt_duration")) == STEP, f"frame {i}: bad duration")
    print(f"ffprobe MP4: {width}x{height} SAR=1:1 H.264 yuv420p {stream['profile']} "
          f"level={stream['level']} BT.709 tv, r/avg=60/1, time_base=1/60000, "
          f"pts=0..{(COUNT - 1) * STEP} step={STEP}, duration=14.000000 s, "
          f"has_b_frames=0, {COUNT}/{COUNT} key_frame=1 pict_type=I")

    # Strip MP4 metadata: the raw H.264 probe relies on the bitstream/SPS alone.
    with subprocess.Popen(FFMPEG + ["-i", str(path), "-map", "0:v:0", "-c:v", "copy",
                                    "-bsf:v", "h264_mp4toannexb", "-f", "h264", "pipe:1"],
                          stdout=subprocess.PIPE) as proc:
        assert proc.stdout is not None
        try:
            raw = probe(["-f", "h264", "-count_packets", "-show_streams", "-i", "pipe:0"], stdin=proc.stdout)
        finally:
            proc.stdout.close()
        require(proc.wait() == 0, "H.264 demux failed")
    expect(only(raw["streams"], "H.264 stream"), "H.264 SPS", **picture, **COLOR)
    print(f"ffprobe H.264 stripped from MP4: {width}x{height} SAR=1:1 yuv420p, "
          "primaries/transfer/matrix=bt709/bt709/bt709, range=tv")


def decode_markers(path, width, height, bgra=False):
    channels = 4 if bgra else 1
    vf = ("scale=320:180:flags=area:in_color_matrix=bt709:in_range=tv:out_range=pc,format=bgra"
          if bgra else "extractplanes=y")
    label = f"{width}x{height} {'BGRA scaled' if bgra else 'native Y'}"
    # Take the median of a small cross well inside each cell, using BGRA green or Y.
    stride = width * channels
    offsets = []
    for x, y in CENTERS:
        center_x, center_y = x * width // W, y * height // H
        dx, dy = 3 * width // W, 3 * height // H
        p = center_y * stride + center_x * channels + int(bgra)
        offsets.append([p, p - dx * channels, p + dx * channels, p - dy * stride, p + dy * stride])
    frame = bytearray(stride * height)
    view = memoryview(frame)
    dark_max, light_min = 0, 255
    with subprocess.Popen(FFMPEG + ["-i", str(path), "-map", "0:v:0", "-vf", vf, "-fps_mode",
                                    "passthrough", "-f", "rawvideo", "pipe:1"],
                          stdout=subprocess.PIPE) as proc:
        assert isinstance(proc.stdout, BufferedReader)
        try:
            for i in range(COUNT):
                require(proc.stdout.readinto(view) == len(view), f"{label}: missing/truncated frame {i}")
                bits = []
                for points in offsets:
                    sample = sorted(frame[p] for p in points)[2]
                    if sample <= 64:
                        bits.append(0)
                        dark_max = max(dark_max, sample)
                    elif sample >= 192:
                        bits.append(1)
                        light_min = min(light_min, sample)
                    else:
                        raise ValueError(f"{label}: frame {i}, cell {len(bits)} ambiguous ({sample})")
                require(tuple(bits[:8]) == TOP and tuple(bits[19:]) == TAIL,
                        f"{label}: frame {i} failed orientation anchors")
                data = bits[8:18]
                require(sum(data) % 2 == bits[18], f"{label}: frame {i} failed parity")
                ordinal = sum(bit << j for j, bit in enumerate(data))
                require(ordinal == i, f"{label}: frame {i} decoded ordinal {ordinal}")
            require(not proc.stdout.read(1), f"{label}: extra decoded frame data")
        except ValueError:
            proc.terminate()  # Stop decoding early on a bad marker, without a broken-pipe diagnostic.
            raise
        finally:
            proc.stdout.close()
        require(proc.wait() == 0, f"{label}: FFmpeg decode failed")
    print(f"decoded {label}: {COUNT}/{COUNT} unique sequential ordinals 0..{COUNT - 1}, "
          f"anchors/parity pass; max dark={dark_max}, min light={light_min}")


def validate(path, width, height):
    validate_mp4(path, width, height)
    validate_probe(path, width, height)
    decode_markers(path, width, height)
    decode_markers(path, W, H, bgra=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("generate", "validate"))
    parser.add_argument("--size", choices=SIZES, default="2160p")
    args = parser.parse_args()
    width, height = SIZES[args.size]
    path = OUT / f"cadence-{args.size}60.mp4"
    started = time.monotonic()
    try:
        if args.action == "generate":
            require(not path.exists(), f"refusing to overwrite {path}; run validate or move it first")
            OUT.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(prefix=".build-", dir=OUT) as tmp:
                candidate = Path(tmp) / path.name
                encode(candidate, width, height)
                print(f"encoded in {time.monotonic() - started:.2f} s", flush=True)
                validate(candidate, width, height)
                os.link(candidate, path)  # Publish only on success; never replace an existing file.
        else:
            validate(path, width, height)
        print(f"PASS {path.relative_to(ROOT)}: {path.stat().st_size:,} bytes; "
              f"{args.action} wall time {time.monotonic() - started:.2f} s")
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        parser.exit(1, f"FAIL: {exc}\n")


if __name__ == "__main__":
    main()
