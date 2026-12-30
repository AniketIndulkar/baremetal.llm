"""firmware.py LINEAGE.zip FOLDER: copies the sound processor's firmware (adsp.mdt, adsp.b00 ...) out of a LineageOS
zip for fajita. It is Qualcomm's and signed for this phone: use it, do not share it."""
import bz2, hashlib, lzma, pathlib, struct, sys, zipfile


def fields(b):
    """The numbered fields of a protocol buffer message."""
    at = 0

    def number():
        nonlocal at
        n = shift = 0
        while True:
            n |= (b[at] & 127) << shift
            shift += 7
            at += 1
            if b[at - 1] < 128:
                return n
    while at < len(b):
        key = number()
        if key & 7 == 0:
            yield key >> 3, number()
        elif key & 7 == 2:
            size = number()
            yield key >> 3, b[at:at + size]
            at += size
        else:
            sys.exit("payload.bin: unknown kind of field")


def partition(f, wanted):
    """One partition out of an Android update, checked against the update's own SHA-256."""
    magic, version, manifest, signature = struct.unpack(">4sQQI", f.read(24))
    if magic != b"CrAU" or version != 2:
        sys.exit("payload.bin: not an update of version 2")
    update, data = list(fields(f.read(manifest))), 24 + manifest + signature
    block = dict(update).get(3, 4096)
    for part in (list(fields(p)) for n, p in update if n == 13):
        if dict(part)[1] != wanted.encode():
            continue
        info = dict(fields(dict(part)[7]))
        out = bytearray(info[1])
        for op in (list(fields(o)) for n, o in part if n == 8):
            kind = dict(op).get(1, 0)
            if kind == 6:  # zeros
                continue
            f.seek(data + dict(op).get(2, 0))
            unpack = {0: bytes, 1: bz2.decompress, 8: lzma.decompress}.get(kind) or sys.exit(f"unknown operation {kind}")
            piece, at = unpack(f.read(dict(op)[3])), 0
            for extent in (dict(fields(e)) for n, e in op if n == 6):
                start, size = extent.get(1, 0) * block, extent[2] * block
                out[start:start + size] = piece[at:at + size]
                at += size
        if hashlib.sha256(out).digest() != info[2]:
            sys.exit(f"{wanted}: damaged")
        return bytes(out)
    sys.exit(f"no partition {wanted}")


def files(d):
    """Names and contents in the folder "image" of a FAT16 disk."""
    sector, cluster, reserved, tables, roots = struct.unpack_from("<HBHBH", d, 11)
    table = reserved * sector
    root = table + tables * struct.unpack_from("<H", d, 22)[0] * sector
    data = root + roots * 32
    cluster *= sector

    def chain(c):
        b = b""
        while 2 <= c < 0xfff8:
            b += d[data + (c - 2) * cluster:data + (c - 1) * cluster]
            c = struct.unpack_from("<H", d, table + 2 * c)[0]
        return b

    def entries(b):
        for e in (b[i:i + 32] for i in range(0, len(b), 32)):
            if e[0] == 0:
                return
            if e[0] != 0xe5 and not e[11] & 8:  # neither deleted nor a label or long name
                name = e[:8].decode("ascii", "replace").rstrip() + "." + e[8:11].decode("ascii", "replace").rstrip()
                yield name.lower(), *struct.unpack_from("<HI", e, 26)
    for name, first, _ in entries(d[root:data]):
        if name == "image.":
            for name, first, size in entries(chain(first)):
                yield name, chain(first)[:size]


if len(sys.argv) != 3:
    sys.exit(__doc__)
out = pathlib.Path(sys.argv[2])
with zipfile.ZipFile(sys.argv[1]) as z, z.open("payload.bin") as f:
    found = {n: b for n, b in files(partition(f, "modem")) if n == "adsp.mdt" or n.startswith("adsp.b")}
if "adsp.mdt" not in found:
    sys.exit("no firmware for the sound processor in there")
out.mkdir(parents=True, exist_ok=True)
for name, content in found.items():
    (out / name).write_bytes(content)
print(f"{len(found)} files, {sum(map(len, found.values()))} bytes")
