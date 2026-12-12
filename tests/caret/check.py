# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure trail pixels in lossless nested-compositor recordings."""
import itertools
import os
import re
from pathlib import Path
import subprocess
import sys

path = Path(sys.argv[1]) / 'trail.mkv'
# Color tolerance for rounding in the compositor. FFmpeg extracts a binary
# mask from a 1280x800 capture. Limit the scan to the synthetic form area.
cross = '--cross' in sys.argv
height = 320 if cross else 600
color = os.getenv('MINDE_CARET_COLOR', '#92aede')
if not re.fullmatch(r'#[a-fA-F0-9]{6}', color):
    color = '#92aede'
filter_graph = (f"vflip,crop=1000:{height}:0:0,format=rgba,"
                f"colorkey=0x{color[1:]}:0.004:0,format=rgba,alphaextract,negate,format=gray,settb=1/60,setpts=N")
cmd = ['ffmpeg', '-v', 'error', '-threads', '1', '-filter_threads', '1',
       '-i', str(path), '-vf', filter_graph, '-fps_mode', 'passthrough', '-enc_time_base', '1:60',
       '-f', 'rawvideo', '-']
counts = []
spans = []
with subprocess.Popen(cmd, stdout=subprocess.PIPE) as proc:
    while frame := proc.stdout.read(1000 * height):
        assert len(frame) == 1000 * height
        counts.append(frame.count(255))
        if cross and counts[-1]:
            rows = [frame[y:y+1000] for y in range(0, len(frame), 1000)]
            spans.append((min(row.index(255) for row in rows if 255 in row),
                          max(row.rindex(255) for row in rows if 255 in row)))
    assert proc.wait() == 0
runs = [(max(group) if active else 0) for active, group in
        itertools.groupby(counts, key=lambda count: count > 0)]
print("motion indices", [i for i, n in enumerate(counts) if n > 1000])
print('frames', len(counts), 'peak pixel counts separated by idle periods', runs)
assert len(runs) >= 5 and not runs[0] and not runs[-1], 'expected two or more complete jumps'
assert max(counts) > 400, 'no long jump'

if cross:
    apps = (path.parent / 'samples').read_text().splitlines()
    assert len(apps) == 4 and len(set(apps)) == 2 and apps[:2] == apps[2:], apps
    assert len(runs) == 9, 'expected a separate trail for each of four switches'
    offset = 0
    for active, group in itertools.groupby(counts, key=bool):
        if not active:
            continue
        length = len(list(group))
        jump = spans[offset:offset+length]
        offset += length
        print('horizontal extents', jump)
        assert any(left < 640 < right for left, right in jump), 'did not bridge split'
        assert (jump[-1][0] < 640) == ('zen' in apps[0].lower()), apps[0]
        apps.pop(0)
