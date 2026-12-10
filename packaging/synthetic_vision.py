"""Synthetic-only visual freshness fixture. Never accesses a desktop."""
import secrets
import struct
import zlib

PALETTE = {
    "red": (220, 38, 38), "green": (22, 163, 74), "blue": (37, 99, 235),
    "yellow": (250, 204, 21), "purple": (147, 51, 234), "orange": (249, 115, 22),
}
WIDTH, HEIGHT = 384, 144


def choose(previous=()):
    """Return three distinct colors, never the same sequence as previous."""
    rng = secrets.SystemRandom()
    result = tuple(rng.sample(list(PALETTE), 3))
    while result == tuple(previous):
        result = tuple(rng.sample(list(PALETTE), 3))
    return result


def png(colors):
    """Encode three large separated color tiles with standard PNG chunks."""
    colors = tuple(colors)
    if len(colors) != 3 or len(set(colors)) != 3 or any(c not in PALETTE for c in colors):
        raise ValueError("Expected three distinct fixture colors")
    background = bytes((245, 245, 245))
    empty = b"\0" + background * WIDTH
    row = b"\0" + background * 12
    for color in colors:
        row += bytes(PALETTE[color]) * 112 + background * 12
    assert len(row) == 1 + WIDTH * 3
    data = empty * 16 + row * 112 + empty * 16

    def chunk(tag, payload):
        return (struct.pack(">I", len(payload)) + tag + payload
                + struct.pack(">I", zlib.crc32(tag + payload)))

    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", WIDTH, HEIGHT, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(data))
            + chunk(b"IEND", b""))
