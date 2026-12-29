#!/usr/bin/env python3
"""Packs the 6T kernel into a boot image, and unpacks one the way the phone's bootloader does.

bootimg.py pack IMAGE OUT [--cmdline TEXT]
bootimg.py load OUT IMAGE DTB [--args TEXT] [--model GGUF]     (for the test machine: vm.c)

Only writes files on this computer. The format: header version 0, 4096-byte pages, gzip kernel with the device tree
behind it, no ramdisk.

The device tree is LineageOS's for this chip, not one of our own: the bootloader merges the phone's own overlay (the
dtbo partition) into it, and without the 121 names that overlay refers to it goes back to its menu without a word.
"""
import argparse, gzip, hashlib, os, struct, zlib

PAGE = 4096
# Which phone the image is for: SDM845 v2.1, and the OnePlus 6T's board numbers (a OnePlus 6 has others).
MSM_ID, BOARD_ID = (321, 0x20001), (8, 0, 18801, 41)
# LineageOS's boot.img and dtbo.img for fajita, from https://download.lineageos.org/devices/fajita/builds
FIRMWARE = os.environ.get('FAJITA_FIRMWARE') or os.path.join(os.path.dirname(os.path.realpath(__file__)), '../../firmware/fajita')

cells = lambda *v: struct.pack(f'>{len(v)}I', *v)
wide = lambda *v: struct.pack(f'>{len(v)}Q', *v)
numbers = lambda b: struct.unpack(f'>{len(b) // 4}I', b)
text = lambda s: s.encode() + b'\0'


class Node:
    def __init__(self):
        self.props, self.children = {}, {}

    def child(self, name):
        return self.children.setdefault(name, Node())

    def find(self, path):
        node = self
        for name in path.strip('/').split('/') if path.strip('/') else []:
            # As in libfdt, a name without its address will do.
            node = node.children.get(name) or next((c for n, c in node.children.items() if n.split('@')[0] == name), None)
            if node is None:
                raise SystemExit(f'the bootloader refuses this image: no {path} in the device tree')
        return node

    def walk(self):
        yield self
        for c in self.children.values():
            yield from c.walk()


def read_tree(blob):
    total, at, strings = struct.unpack_from('>3I', blob, 4)
    root, stack = None, []
    while True:
        token, = struct.unpack_from('>I', blob, at)
        at += 4
        if token == 1:
            end = blob.index(b'\0', at)
            node = stack[-1].child(blob[at:end].decode()) if stack else Node()
            root = root or node
            stack.append(node)
            at = end + 4 & ~3
        elif token == 2:
            stack.pop()
        elif token == 3:
            size, name = struct.unpack_from('>2I', blob, at)
            name = blob[strings + name:blob.index(b'\0', strings + name)].decode()
            stack[-1].props[name] = blob[at + 8:at + 8 + size]
            at = at + 8 + size + 3 & ~3
        elif token == 9:
            return root


def write_tree(root):
    pad = lambda b: b + bytes(-len(b) % 4)
    body, strings, offsets = bytearray(), bytearray(), {}

    def put(name, node):
        body.extend(cells(1) + pad(text(name)))
        for key, value in node.props.items():
            if key not in offsets:
                offsets[key] = len(strings)
                strings.extend(text(key))
            body.extend(cells(3, len(value), offsets[key]) + pad(value))
        for key, c in node.children.items():
            put(key, c)
        body.extend(cells(2))

    put('', root)
    body.extend(cells(9))
    at = 40 + 16  # behind the header and an empty list of reserved memory
    return cells(0xd00dfeed, at + len(body) + len(strings), at, at + len(body), 40, 17, 16, 0, len(strings),
                 len(body)) + bytes(16) + body + strings


def split(kernel):
    """The kernel, and the device trees behind it."""
    unzip = zlib.decompressobj(31)
    image, rest, trees = unzip.decompress(kernel), None, []
    rest = unzip.unused_data
    while rest[:4] == b'\xd0\x0d\xfe\xed':
        size, = struct.unpack_from('>I', rest, 4)
        trees.append(rest[:size])
        rest = rest[size:]
    return image, trees


def firmware_tree():
    """LineageOS's device tree for this chip, as it is."""
    boot = open(os.path.join(FIRMWARE, 'boot.img'), 'rb').read()
    size, = struct.unpack_from('<I', boot, 8)
    found = [t for t in split(boot[PAGE:PAGE + size])[1] if numbers(read_tree(t).props['qcom,msm-id']) == MSM_ID]
    assert len(found) == 1, 'LineageOS has no single device tree for this chip'
    return found[0]


def overlay():
    """The 6T's own overlay, as in its dtbo partition."""
    table = open(os.path.join(FIRMWARE, 'dtbo.img'), 'rb').read()
    entry, count, first = struct.unpack_from('>3I', table, 12)
    for n in range(count):
        size, at = struct.unpack_from('>2I', table, first + n * entry)
        tree = read_tree(table[at:at + size])
        if numbers(tree.props.get('qcom,board-id', b'')) == BOARD_ID:
            return tree
    raise SystemExit('no overlay for the 6T')


def merge(base, extra):
    """What the bootloader does with an overlay (libfdt's fdt_overlay_apply)."""
    handle = lambda n: n.props.get('phandle') or n.props.get('linux,phandle')
    shift = max(numbers(handle(n))[0] for n in base.walk() if handle(n)) if any(map(handle, base.walk())) else 0
    for n in extra.walk():
        for key in ('phandle', 'linux,phandle'):
            if key in n.props:
                n.props[key] = cells(numbers(n.props[key])[0] + shift)

    def patch(node, key, at, value):
        old = node.props[key]
        node.props[key] = old[:at] + cells(value) + old[at + 4:]

    def local(fixups, node):
        for key, places in fixups.props.items():
            for at in numbers(places):
                patch(node, key, at, struct.unpack_from('>I', node.props[key], at)[0] + shift)
        for name, c in fixups.children.items():
            local(c, node.children[name])

    if '__local_fixups__' in extra.children:
        local(extra.children['__local_fixups__'], extra)
    names = base.children.get('__symbols__', Node()).props
    for name, places in extra.children.get('__fixups__', Node()).props.items():
        if name not in names:
            raise SystemExit(f'the bootloader refuses this image: its device tree has no name "{name}" for the overlay')
        target = numbers(handle(base.find(names[name].rstrip(b'\0').decode())))[0]
        for place in places.rstrip(b'\0').split(b'\0'):
            path, key, at = place.decode().rsplit(':', 2)
            patch(extra.find(path), key, int(at), target)

    def lay(onto, node):
        onto.props.update(node.props)
        for name, c in node.children.items():
            lay(onto.child(name), c)

    by_handle = {handle(n): n for n in base.walk() if handle(n)}
    for fragment in extra.children.values():
        if '__overlay__' in fragment.children:
            target = fragment.props.get('target')
            lay(by_handle[target] if target else base.find(fragment.props['target-path'].rstrip(b'\0').decode()),
                fragment.children['__overlay__'])
    return base


def pack(args):
    image = open(args.image, 'rb').read()
    if image[0x38:0x3c] != b'ARM\x64' or b'ONEPLUS 6T ON BARE METAL' not in image:
        raise SystemExit(f'{args.image} is not the 6T kernel')
    cmdline = args.cmdline.encode()
    if len(cmdline) >= 512:
        raise SystemExit('command line too long')
    kernel = gzip.compress(image, 9, mtime=0) + firmware_tree()
    digest = hashlib.sha1()
    for part in (kernel, b'', b''):
        digest.update(part + struct.pack('<I', len(part)))
    header = struct.pack('<8s10I16s512s32s1024s', b'ANDROID!', len(kernel), 0x8000, 0, 0x1000000, 0, 0xf00000, 0x100,
                         PAGE, 0, 0, b'bmllm-fajita', cmdline, digest.digest(), b'')
    page = lambda b: b + bytes(-len(b) % PAGE)
    out = page(header) + page(kernel)
    open(args.out, 'wb').write(out)
    print(f'{args.out}: {len(out)} bytes, kernel {len(image)} bytes, sha256 {hashlib.sha256(out).hexdigest()}')


def load(args):
    data = open(args.out, 'rb').read()
    magic, size, addr, ramdisk, _, second, _, tags, page, version = struct.unpack_from('<8s9I', data)
    assert (magic, addr, ramdisk, second, tags, page, version) == (b'ANDROID!', 0x8000, 0, 0, 0x100, PAGE, 0)
    image, trees = split(data[page:page + size])
    trees = [t for t in map(read_tree, trees) if numbers(t.props['qcom,msm-id']) == MSM_ID]
    if not trees:
        raise SystemExit('the bootloader refuses this image: no device tree for this chip behind the kernel')
    tree = merge(trees[0], overlay())
    cmdline = data[64:64 + 512].rstrip(b'\0').decode()
    open(args.image, 'wb').write(image)
    # What the bootloader adds: the memory banks (seen on the phone's screen) and more than 2 KB of its own arguments.
    tree.find('/memory').props['reg'] = wide(0x80000000, 0x100000000, 0x180000000, 0xfc800000)
    chosen = tree.child('chosen').props
    chosen['bootargs'] = text(f'{cmdline} androidboot.serialno=SECRET {"androidboot.filler=0123456789 " * 90}{args.args}')
    if args.model:
        chosen['linux,initrd-start'] = wide(0x100000000)
        chosen['linux,initrd-end'] = wide(0x100000000 + os.path.getsize(args.model))
    open(args.dtb, 'wb').write(write_tree(tree))


p = argparse.ArgumentParser()
s = p.add_subparsers(required=True)
a = s.add_parser('pack'); a.add_argument('image'); a.add_argument('out'); a.add_argument('--cmdline', default=''); a.set_defaults(run=pack)
a = s.add_parser('load'); a.add_argument('out'); a.add_argument('image'); a.add_argument('dtb'); a.add_argument('--args', default=''); a.add_argument('--model'); a.set_defaults(run=load)
args = p.parse_args()
args.run(args)
