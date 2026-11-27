"""Add a trailing empty video edit to the generated VIDEO-03 fixture.

Usage: python3 append_empty_video_edit.py delayed-base.mp4 delayed.mp4
The input must come from the recipe in docs/native-macos.md (moov after mdat,
1000 Hz movie timescale, two version-0 video edits, video is the first track).
"""

import struct
import sys
from pathlib import Path

source, dest = map(Path, sys.argv[1:])
data = bytearray(source.read_bytes())


def boxes(start, end):
    while start < end:
        size, kind = struct.unpack_from(">I4s", data, start)
        assert 8 <= size <= end - start
        yield (start, size, kind)
        start += size


def child(parent, kind):
    start, size, _ = parent
    return next(box for box in boxes(start + 8, start + size) if box[2] == kind)


top = {box[2]: box for box in boxes(0, len(data))}
moov = top[b"moov"]
assert top[b"mdat"][0] < moov[0]  # growing moov won't move the sample data
mvhd, _, _ = child(moov, b"mvhd")
assert data[mvhd + 8] == 0 and struct.unpack_from(">I", data, mvhd + 20)[0] == 1000
video = child(moov, b"trak")
edts = child(video, b"edts")
elst = child(edts, b"elst")
edit, size, _ = elst
assert data[edit + 8] == 0 and struct.unpack_from(">I", data, edit + 12)[0] == 2
header, _, _ = child(video, b"tkhd")
assert data[header + 8] == 0

# An empty edit has media time -1. The two original edits (leading gap and
# single H.264 sample) and the AAC data are unchanged.
entry = struct.pack(">IiI", 1391, -1, 0x10000)  # 609 + 1391 = 2000 movie ticks
for offset, box_size, _ in (moov, video, edts, elst):
    struct.pack_into(">I", data, offset, box_size + len(entry))
struct.pack_into(">I", data, edit + 12, 3)
struct.pack_into(">I", data, header + 28, 2000)
data[edit + size : edit + size] = entry
dest.write_bytes(data)
