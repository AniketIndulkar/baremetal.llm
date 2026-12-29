"""png.py SCREEN.raw OUT.png: the phone's screen memory as a picture."""

import struct, sys, zlib
raw = open(sys.argv[1], 'rb').read(); w, h = 1080, 2340
rgb = bytearray(w * h * 3)
rgb[0::3], rgb[1::3], rgb[2::3] = raw[2::4], raw[1::4], raw[0::4]
rows = b''.join(b'\0' + rgb[y * w * 3:(y + 1) * w * 3] for y in range(h))
chunk = lambda t, d: struct.pack('>I', len(d)) + t + d + struct.pack('>I', zlib.crc32(t + d))
open(sys.argv[2], 'wb').write(b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', w, h, 8, 2, 0, 0, 0))
                              + chunk(b'IDAT', zlib.compress(rows, 6)) + chunk(b'IEND', b''))
