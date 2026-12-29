"""video.py RECORDING OUT.mp4|OUT.raw: the screen recording of our kernel (record.rs) as a video at its real speed, or the
last picture as the phone's screen memory holds it."""

import struct, subprocess, sys

FPS, HOLD = 30, 3  # the last picture stays for some seconds
data = open(sys.argv[1], 'rb').read()
magic, width, height, colours, count = struct.unpack_from('<8s4I', data)
if magic != b'BMREC001':
    sys.exit('not a recording')
at = 24
palette = struct.unpack_from(f'<{colours}I', data, at)
at += 4 * colours
screen, frames = bytearray(width * height), []
for _ in range(count):
    ms, strips = struct.unpack_from('<2I', data, at)
    at += 8
    changes = []
    for _ in range(strips):
        row, rows = struct.unpack_from('<2I', data, at)
        changes.append((row * width, at + 8, rows * width))
        at += 8 + rows * width
    frames.append((ms, changes))
if at != len(data):
    sys.exit('the recording is damaged')


def apply(changes):
    for to, start, size in changes:
        screen[to:to + size] = data[start:start + size]


if sys.argv[2].endswith('.raw'):
    for _, changes in frames:
        apply(changes)
    pixels = [struct.pack('<I', 0xff000000 | c) for c in palette]
    open(sys.argv[2], 'wb').write(b''.join(pixels[p] for p in screen))
    sys.exit()

table = b''.join(struct.pack('<I', 0xff000000 | c) for c in palette).ljust(1024, b'\0')
video = subprocess.Popen(
    ['ffmpeg', '-v', 'error', '-y', '-f', 'rawvideo', '-pix_fmt', 'pal8', '-s', f'{width}x{height}', '-r', str(FPS), '-i', '-',
     '-c:v', 'libx264', '-preset', 'veryfast', '-crf', '16', '-pix_fmt', 'yuv420p', '-movflags', '+faststart', sys.argv[2]],
    stdin=subprocess.PIPE)
total, n = frames[-1][0] * FPS // 1000 + 1 + HOLD * FPS, 0
for i in range(total):
    while n < count and frames[n][0] <= i * 1000 / FPS:
        apply(frames[n][1])
        n += 1
    video.stdin.write(screen)
    video.stdin.write(table)
video.stdin.close()
if video.wait():
    sys.exit('ffmpeg failed')
print(f'{sys.argv[2]}: {total / FPS:.1f} s, {count} changes recorded, {width}x{height}')
