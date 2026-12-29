"""frame.py IN.mp4 OUT.mp4: puts a screen recording into a drawn outline of the OnePlus 6T, to scale: a body of
74.8 x 157.5 mm around a 6.41 inch screen, with its round corners and drop-shaped notch. The recording is not changed."""

import math, os, struct, subprocess, sys, tempfile, zlib

W, H = 1080, 2340
MM = math.hypot(W, H) / (6.41 * 25.4)  # pixels per mm
BW, BH, PAD, TOP = round(74.8 * MM), round(157.5 * MM), 60, 56
CW, CH = (BW + 2 * PAD + 1) // 2 * 2, (BH + 2 * PAD + 1) // 2 * 2
SX, SY = (CW - W) // 2, PAD + TOP
BACK, RIM, BODY = (0x3a, 0x42, 0x50), (0x8a, 0x92, 0x9e), (0x20, 0x21, 0x25)


def box(x, y, left, top, w, h, r):
    """How far a point is outside a rectangle with round corners."""
    dx, dy = abs(x - left - w / 2) - w / 2 + r, abs(y - top - h / 2) - h / 2 + r
    return math.hypot(max(dx, 0), max(dy, 0)) + min(max(dx, dy), 0) - r


def notch(x, y):
    """The same for the notch: a circle that runs out into the edge above it."""
    dx, dy = abs(x - SX - W / 2), y - SY
    drop = math.hypot(dx, dy - 34) - 38
    r = 40  # the hollow curve on both sides
    side = 38 + r - 6
    if dx < side and dy < r:
        drop = min(drop, r - math.hypot(dx - side, dy - r))
    return drop


def cover(d):
    return min(max(0.5 - d, 0), 1)


def mix(a, b, t):
    return tuple(p + (q - p) * t for p, q in zip(a, b))


rows = []
for y in range(CH):
    row = bytearray(b'\0')
    for x in range(CW):
        inside = SX + 110 < x < SX + W - 110 and SY + 90 < y < SY + H - 5 or SX + 5 < x < SX + W - 5 and SY + 110 < y < SY + H - 110
        if inside:
            row += b'\0\0\0\0'
            continue
        px, py = x + 0.5, y + 0.5
        body = box(px, py, (CW - BW) / 2, PAD, BW, BH, 145)
        colour = mix(mix(BACK, RIM, cover(body)), BODY, cover(body + 7))
        glass = min(cover(box(px, py, SX, SY, W, H, 100)), 1 - cover(notch(px, py)))
        row += bytes([*(round(c) for c in colour), round(255 * (1 - glass))])
    rows.append(bytes(row))


def chunk(kind, data):
    return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))


with tempfile.TemporaryDirectory() as folder:
    png = os.path.join(folder, 'frame.png')
    with open(png, 'wb') as f:
        f.write(b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>2I5B', CW, CH, 8, 6, 0, 0, 0))
                + chunk(b'IDAT', zlib.compress(b''.join(rows), 6)) + chunk(b'IEND', b''))
    subprocess.run(['ffmpeg', '-v', 'error', '-y', '-i', sys.argv[1], '-i', png, '-filter_complex',
                    f'[0]pad={CW}:{CH}:{SX}:{SY}[v];[v][1]overlay=format=auto,format=yuv420p', '-c:v', 'libx264', '-preset', 'veryfast',
                    '-crf', '16', '-movflags', '+faststart', sys.argv[2]], check=True)
print(f'{sys.argv[2]}: {CW}x{CH}')
