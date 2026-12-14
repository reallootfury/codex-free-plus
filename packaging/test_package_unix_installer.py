import hashlib
import io
from pathlib import Path
import tarfile
import tempfile
import unittest

from package_release import ROOT, portable_payload
from package_unix_installer import INSTALL_PATH, stage_linux


class UnixInstallerTests(unittest.TestCase):
    def fixture(self, root, extra=None):
        archive = root / "codex-free-plus-linux-x86_64.tar.gz"
        names = sorted(name for _, name in portable_payload(ROOT, "linux"))
        with tarfile.open(archive, "w:gz") as bundle:
            for name in names + ([extra] if extra else []):
                data = name.encode("utf-8")
                info = tarfile.TarInfo(name)
                info.size = len(data)
                bundle.addfile(info, io.BytesIO(data))
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        archive.with_name(archive.name + ".sha256").write_text(
            f"{digest}  {archive.name}\n", encoding="ascii")
        return archive, names

    def test_exact_payload_and_no_maintainer_scripts(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            archive, names = self.fixture(root)
            stage = root / "stage"
            self.assertEqual(stage_linux(archive, stage, "amd64"), set(names))
            for name in names:
                self.assertEqual((stage / INSTALL_PATH / name).read_bytes(), name.encode())
            self.assertEqual({p.name for p in (stage / "DEBIAN").iterdir()}, {"control"})
            self.assertIn("Architecture: amd64", (stage / "DEBIAN/control").read_text())
            self.assertTrue((stage / "usr/bin/codex-free").is_file())
            self.assertTrue((stage / "usr/share/applications/codex-free-plus.desktop").is_file())

    def test_reject_unknown_and_duplicate_entries_without_leaving_partial_payload(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            for extra in ["../outside", "codex-free"]:
                archive, _ = self.fixture(root, extra)
                stage = root / "stage"
                with self.assertRaisesRegex(ValueError, "inventory"):
                    stage_linux(archive, stage, "amd64")
                self.assertFalse(stage.exists())
                self.assertFalse(list(root.glob(".linux-payload-*")))

    def test_preserve_existing_destination(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            archive, _ = self.fixture(root)
            stage = root / "stage"
            stage.mkdir()
            marker = stage / "previous"
            marker.write_text("retained", encoding="ascii")
            with self.assertRaises(FileExistsError):
                stage_linux(archive, stage, "amd64")
            self.assertEqual(list(stage.iterdir()), [marker])
            self.assertEqual(marker.read_text(encoding="ascii"), "retained")
            self.assertFalse(list(root.glob(".linux-payload-*")))

    def test_reject_checksum_mismatch(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            archive, _ = self.fixture(root)
            archive.with_name(archive.name + ".sha256").write_text("wrong")
            with self.assertRaisesRegex(ValueError, "checksum"):
                stage_linux(archive, root / "stage", "amd64")
            self.assertFalse((root / "stage").exists())


if __name__ == "__main__":
    unittest.main()
