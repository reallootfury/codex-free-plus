import plistlib
from pathlib import Path
import tempfile
import unittest

from retire_macos_preview import retire, FILES


class PreviewTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.app = self.root / "target/macos-manager/Codex Free Plus.app"
        for name in FILES:
            file = self.app / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(b"fixture")
        (self.app / "Contents/Info.plist").write_bytes(plistlib.dumps({
            "CFBundleIdentifier": "local.codexfree.plus", "CFBundleExecutable": "CodexFree"}))

    def test_exact_preview_removed_without_touching_other_bundle(self):
        other = self.app.with_name("Keep.app")
        other.mkdir()
        self.assertGreater(retire(self.root, lambda: False), 0)
        self.assertFalse(self.app.exists())
        self.assertTrue(other.exists())
        self.assertEqual(retire(self.root, lambda: False), 0)

    def test_running_preview_preserved(self):
        with self.assertRaisesRegex(ValueError, "Quit"):
            retire(self.root, lambda: True)
        self.assertTrue(self.app.exists())

    def test_unexpected_file_preserved(self):
        (self.app / "Contents/Resources/user-data").write_text("keep")
        with self.assertRaisesRegex(ValueError, "unexpected contents"):
            retire(self.root, lambda: False)
        self.assertTrue((self.app / "Contents/Resources/user-data").exists())


if __name__ == "__main__":
    unittest.main()
