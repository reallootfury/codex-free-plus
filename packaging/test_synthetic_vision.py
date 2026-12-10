import struct
import unittest
import zlib

from synthetic_vision import choose, png


class SyntheticVisionTests(unittest.TestCase):
    def test_decoded_pixels_and_dimensions(self):
        image = png(("red", "green", "blue"))
        self.assertEqual(image[:8], b"\x89PNG\r\n\x1a\n")
        self.assertEqual(struct.unpack(">II", image[16:24]), (384, 144))
        pos, data = 8, b""
        while pos < len(image):
            size = struct.unpack_from(">I", image, pos)[0]
            tag = image[pos+4:pos+8]
            payload = image[pos+8:pos+8+size]
            self.assertEqual(zlib.crc32(tag + payload), struct.unpack_from(">I", image, pos+8+size)[0])
            if tag == b"IDAT":
                data += payload
            pos += size + 12
        pixels = zlib.decompress(data)
        self.assertEqual(len(pixels), 144 * (1 + 384 * 3))
        for x, rgb in ((68, (220, 38, 38)), (192, (22, 163, 74)), (316, (37, 99, 235))):
            at = 72 * 1153 + 1 + 3*x
            self.assertEqual(tuple(pixels[at:at+3]), rgb)
        self.assertNotEqual(image, png(("blue", "green", "red")))
        self.assertLess(len(image), 4096)

    def test_distinct_colors_and_successive_frames(self):
        previous = ()
        for _ in range(120):
            current = choose(previous)
            self.assertEqual(len(set(current)), 3)
            self.assertNotEqual(current, previous)
            previous = current

    def test_invalid_input(self):
        for colors in ((), ("red", "red", "blue"), ("red", "green", "unknown")):
            with self.assertRaises(ValueError):
                png(colors)
