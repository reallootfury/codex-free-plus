import plistlib
from pathlib import Path
import tempfile
import unittest

from retire_macos_preview import retire, FILES, install_target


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

    def test_install_target_reuses_existing_system_or_user_bundle(self):
        system = self.root / "system"
        user = self.root / "user"
        system.mkdir()
        user.mkdir()
        target = user / self.app.name
        self.assertEqual(install_target(user, system), target)
        self.app.rename(system / self.app.name)
        self.assertEqual(install_target(user, system), system / self.app.name)
        (system / self.app.name).rename(target)
        self.assertEqual(install_target(user, system), target)

    def test_install_target_refuses_duplicates_and_unrecognized_bundle(self):
        system = self.root / "system"
        user = self.root / "user"
        system.mkdir()
        user.mkdir()
        self.app.rename(system / self.app.name)
        target = user / self.app.name
        target.mkdir()
        with self.assertRaisesRegex(ValueError, "Multiple"):
            install_target(user, system)
        (system / self.app.name).rename(self.app)
        with self.assertRaisesRegex(ValueError, "identity"):
            install_target(user, system)
        target.rmdir()

    def test_install_target_refuses_linked_bundle(self):
        user = self.root / "user"
        user.mkdir()
        target = user / self.app.name
        try:
            target.symlink_to(self.app, target_is_directory=True)
        except OSError as exc:
            if getattr(exc, "winerror", None) != 1314:
                raise
            self.skipTest("Windows runner does not grant symlink creation")
        with self.assertRaisesRegex(ValueError, "linked"):
            install_target(user, self.root / "system")


if __name__ == "__main__":
    unittest.main()
