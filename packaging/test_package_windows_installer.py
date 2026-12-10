import hashlib
from pathlib import Path
import tempfile
import unittest
import zipfile

from package_release import ROOT, portable_payload, check_release_inputs
from package_windows_installer import ARCHIVE, stage_payload


class WindowsInstallerTests(unittest.TestCase):
    def test_retired_assistant_excluded_from_portable_payload(self):
        for system in ("windows", "linux"):
            names = {name for _,name in portable_payload(ROOT,system)}
            self.assertNotIn("codex-free-desktop-assist.exe",names)
            self.assertNotIn("codex-free-wgc-preview.exe",names)
            self.assertIn("control_panel.py",names)
            self.assertIn("managed_bridge.py",names)


    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.archive = self.root / ARCHIVE
        self.names = {name for _, name in portable_payload(ROOT, "windows")}

    def fixture(self, extra=None):
        with zipfile.ZipFile(self.archive, "w") as bundle:
            for name in sorted(self.names):
                bundle.writestr(name, name.encode())
            if extra:
                bundle.writestr(extra, b"not in release inventory")
        digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        self.archive.with_name(ARCHIVE + ".sha256").write_text(
            f"{digest}  {ARCHIVE}\n", encoding="ascii")

    def test_stage_exact_verified_payload(self):
        self.fixture()
        destination = self.root / "payload"
        self.assertEqual(stage_payload(self.archive, destination), self.names)
        self.assertEqual({p.relative_to(destination).as_posix() for p in destination.rglob("*") if p.is_file()}, self.names)
        for name in self.names:
            self.assertEqual((destination / name).read_bytes(), name.encode())
        with self.assertRaises(FileExistsError):
            stage_payload(self.archive, destination)

    def test_reject_extra_path_and_checksum_before_writes(self):
        self.fixture("../private")
        destination = self.root / "payload"
        with self.assertRaisesRegex(ValueError, "inventory"):
            stage_payload(self.archive, destination)
        self.assertFalse(destination.exists())
        self.fixture()
        self.archive.with_name(ARCHIVE + ".sha256").write_text("invalid", encoding="ascii")
        with self.assertRaisesRegex(ValueError, "checksum"):
            stage_payload(self.archive, destination)
        self.assertFalse(destination.exists())

    def test_recipe_local_scope_and_release_gate(self):
        script = (ROOT / "packaging/windows_installer.iss").read_text()
        self.assertIn("PrivilegesRequired=lowest", script)
        self.assertIn("DefaultDirName={localappdata}", script)
        for section in ("[Registry]", "[UninstallDelete]", "[UninstallRun]"):
            self.assertNotIn(section, script)
        workflow = (ROOT / ".github/workflows/plus-release.yml").read_text()
        self.assertIn("codex-free-plus-windows-x86_64-setup.exe", workflow)
        self.assertIn('sha256sum --strict --check "$file.sha256"', workflow)

    def test_release_inputs_reject_missing_or_linked_payload(self):
        source = self.root / "approved.exe"
        with self.assertRaisesRegex(ValueError, "Missing"):
            check_release_inputs(self.root, [(source, "approved.exe")])
        source.write_bytes(b"fixture")
        check_release_inputs(self.root, [(source, "approved.exe")])
        link = self.root / "linked.exe"
        try:
            link.symlink_to(source)
        except OSError:
            self.skipTest("Symlink privilege unavailable")
        with self.assertRaisesRegex(ValueError, "linked"):
            check_release_inputs(self.root, [(link, "linked.exe")])


if __name__ == "__main__":
    unittest.main()
