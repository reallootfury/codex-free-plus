import hashlib
from pathlib import Path
import subprocess
import tempfile
import unittest
import zipfile

from package_source import ARCHIVE_ROOT, CAPTURE_ROOT, CAPTURE_REQUIRED, REQUIRED, UI_SKILL_FILES, audit_public_checkout, package_capture, package_committed, package_source, windows_paths


class SourcePackageTests(unittest.TestCase):
    def setUp(self):
        fixture = tempfile.TemporaryDirectory()
        self.addCleanup(fixture.cleanup)
        path = Path(fixture.name).resolve()
        self.root = path / "checkout"
        self.root.mkdir()
        self.out = path / "archives"
        self.git("init", "--quiet")
        for name in REQUIRED:
            self.write(name, "original\n")
        self.write(".gitignore", "/target\n/.env\n")

    def git(self, *args):
        subprocess.run(["git", "-C", str(self.root), *args], check=True, capture_output=True)

    def write(self, name, content):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8", newline="\n")
        return path

    def test_archive_contains_current_source_and_excludes_local_state(self):
        self.git("add", "src/main.rs")
        self.write("src/main.rs", "working-tree edit\n")
        self.write("src/new.rs", "essential untracked Rust source\n")
        self.write(".env", "private configuration")
        self.write("target/release/codex-free.exe", "build output")
        artifact = "target/workspace-sync/artifacts/generated.py"
        staged = "target/workspace-sync/staging/frozen.send"
        request = "target/workspace-sync/requests/relay.json"
        self.write(artifact, "operator-selected relay data")
        self.write(staged, "frozen relay source")
        self.write(request, '{"test":"synthetic relay request"}')
        self.git("add", "--force", artifact, staged, request)
        self.write("src/local-archive.sqlite3", "private transcript archive")
        self.write("packaging/local-settings.json", "private capture settings")
        self.write("packaging/fixtures/engineering_recall.txt", "reviewed synthetic recall data\n")
        self.write("packaging/fixtures/private-recall.txt", "private conversation fixture")
        self.write("packaging/native-manager/target/debug/private", "generated executable")
        self.write("packaging/native-manager/local-settings.json", "private preview settings")
        self.write("packaging/native-manager/Cargo.toml", "retired GUI manifest")
        self.write("packaging/native-manager/src/main.rs", "retired GUI source")
        self.write("packaging/desktop_assistant.py", "retired desktop source")
        self.write("src/bin/codex-free-wgc-preview.rs", "retired preview source")
        self.write("docs/private-notes.md", "private prose")
        self.write("docs/LOCAL_DEVELOPMENT_HISTORY.md", "private historical development receipt")
        archive, digest, count = package_source(self.root, self.out)
        self.assertEqual(digest, hashlib.sha256(archive.read_bytes()).hexdigest())
        self.assertEqual(
            archive.with_name(archive.name + ".sha256").read_bytes(),
            f"{digest}  {archive.name}\n".encode("ascii"),
        )
        self.assertEqual(count, len(REQUIRED) + 1)
        with zipfile.ZipFile(archive) as bundle:
            self.assertEqual(
                set(bundle.namelist()),
                {f"{ARCHIVE_ROOT}/{name}" for name in REQUIRED | {"src/new.rs"}},
            )
            self.assertIsNone(bundle.testzip())
            bundle.extractall(self.out / "extracted")
        extracted = self.out / "extracted" / ARCHIVE_ROOT
        self.assertEqual((extracted / "src/main.rs").read_bytes(), b"working-tree edit\n")
        self.assertEqual((extracted / "src/new.rs").read_bytes(), b"essential untracked Rust source\n")
        self.assertEqual((extracted / "packaging/fixtures/engineering_recall.txt").read_bytes(),
                         b"reviewed synthetic recall data\n")
        self.assertEqual(package_source(self.root, self.out)[1], digest)

    def test_suspected_credential_fails_without_replacing_previous_archive(self):
        archive, digest, _ = package_source(self.root, self.out)
        # Concatenate the test token so source packaging doesn't mistake this
        # synthetic fixture for a literal credential in the test itself.
        self.write("src/local.rs", "gh" + "p_" + "x" * 36)
        with self.assertRaisesRegex(ValueError, "likely private content"):
            package_source(self.root, self.out)
        self.assertEqual(hashlib.sha256(archive.read_bytes()).hexdigest(), digest)

    def test_only_reviewed_ui_skill_files_are_packaged(self):
        for name in UI_SKILL_FILES:
            self.write(name, "reviewed skill fixture\n")
        self.write(".agents/skills/private/SKILL.md", "private skill")
        self.write(".agents/skills/frontend-ui/scripts/unreviewed.py", "unreviewed script")
        self.write(".agents/skills/frontend-ui/local-settings.json", "private settings")
        archive, _, count = package_source(self.root, self.out)
        self.assertEqual(count, len(REQUIRED | UI_SKILL_FILES))
        with zipfile.ZipFile(archive) as bundle:
            self.assertEqual(set(bundle.namelist()), {f"{ARCHIVE_ROOT}/{name}" for name in REQUIRED | UI_SKILL_FILES})

    def test_candidate_symlink_is_rejected(self):
        outside = self.write("outside.txt", "private file")
        try:
            (self.root / "src/linked.rs").symlink_to(outside)
        except OSError as exc:
            self.skipTest(str(exc))
        with self.assertRaisesRegex(ValueError, "regular file"):
            package_source(self.root, self.out)

    def test_windows_path_checks(self):
        windows_paths(["src/main.rs", "src/subdir/note.rs", "src/subdir/other.rs"])
        for names in [
            ["src/CON.rs"], ["src/LPT².txt"], ["src/bad?.rs"],
            ["src/ends-in-dot."], ["src/ONE/a.rs", "src/one/b.rs"],
            ["src/File.rs", "src/file.rs"],
        ]:
            with self.subTest(names=names), self.assertRaises(ValueError):
                windows_paths(names)

    def test_public_checkout_rejects_tracked_files_excluded_from_zip(self):
        self.git("add", "--all")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "fixture")
        self.assertEqual(audit_public_checkout(self.root), len(REQUIRED))
        self.write("docs/private-notes.md", "not a public file")
        self.git("add", "docs/private-notes.md")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "private fixture")
        with self.assertRaisesRegex(ValueError, "not in public source inventory"):
            audit_public_checkout(self.root)

    def test_public_checkout_rejects_dirty_source_and_private_bytes(self):
        self.git("add", "--all")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "fixture")
        self.write("src/main.rs", "modified source")
        with self.assertRaisesRegex(ValueError, "clean tracked checkout"):
            audit_public_checkout(self.root)
        self.write("src/main.rs", "gh" + "p_" + "x" * 36)
        self.git("add", "src/main.rs")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "private fixture")
        with self.assertRaisesRegex(ValueError, "likely private content"):
            audit_public_checkout(self.root)
        # Git status can hide a changed working copy; audit the actual blob.
        self.git("update-index", "--assume-unchanged", "src/main.rs")
        self.write("src/main.rs", "sanitized working copy")
        self.assertEqual(subprocess.check_output(["git", "-C", str(self.root), "status", "--porcelain", "-uno"]), b"")
        with self.assertRaisesRegex(ValueError, "likely private content"):
            audit_public_checkout(self.root)

    def test_public_checkout_checks_original_objects_despite_replace_refs(self):
        self.write("src/main.rs", "gh" + "p_" + "x" * 36)
        self.git("add", "--all")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "fixture")
        original = subprocess.check_output(["git", "-C", str(self.root), "rev-parse", "HEAD:src/main.rs"]).decode().strip()
        clean = subprocess.check_output(["git", "-C", str(self.root), "hash-object", "-w", "--stdin"], input=b"sanitized\n").decode().strip()
        self.git("replace", original, clean)
        # Keep the working checkout clean even when local replacement refs
        # change the apparent object. A remote receives the original blob.
        self.git("update-index", "--assume-unchanged", "src/main.rs")
        with self.assertRaisesRegex(ValueError, "likely private content"):
            audit_public_checkout(self.root)

    def test_companion_contains_only_installable_files_and_checks_missing_assets(self):
        for name in CAPTURE_REQUIRED:
            self.write(name, "companion fixture\n")
        self.write("packaging/chatgpt_capture/test_native_host.py", "test fixture")
        self.write("packaging/chatgpt_capture/extension/local-settings.js", "local test settings")
        archive, digest, count = package_capture(self.root, self.out)
        self.assertEqual(count, len(CAPTURE_REQUIRED))
        self.assertEqual(hashlib.sha256(archive.read_bytes()).hexdigest(), digest)
        with zipfile.ZipFile(archive) as bundle:
            self.assertEqual(set(bundle.namelist()), {f"{CAPTURE_ROOT}/{name}" for name in CAPTURE_REQUIRED})
            self.assertIsNone(bundle.testzip())
        (self.root / "packaging/chatgpt_capture/extension/capture.css").unlink()
        with self.assertRaisesRegex(ValueError, "Missing companion source"):
            package_capture(self.root, self.out)
        self.assertEqual(hashlib.sha256(archive.read_bytes()).hexdigest(), digest)

    def test_committed_release_uses_original_bytes_and_excludes_untracked_source(self):
        for name in CAPTURE_REQUIRED:
            self.write(name, "committed companion\n")
        self.git("add", "--all")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "fixture")
        self.git("update-index", "--assume-unchanged", "src/main.rs", "packaging/chatgpt_capture/extension/options.js")
        self.write("src/main.rs", "different local bytes\n")
        self.write("packaging/chatgpt_capture/extension/options.js", "different local companion\n")
        self.write("src/untracked.rs", "untracked local source\n")
        source, digest, count = package_committed(self.root, self.out)
        self.assertEqual(count, len(REQUIRED | CAPTURE_REQUIRED))
        with zipfile.ZipFile(source) as bundle:
            self.assertEqual(bundle.read(f"{ARCHIVE_ROOT}/src/main.rs"), b"original\n")
            self.assertNotIn(f"{ARCHIVE_ROOT}/src/untracked.rs", bundle.namelist())
        self.assertEqual(hashlib.sha256(source.read_bytes()).hexdigest(), digest)
        capture, capture_digest, count = package_committed(self.root, self.out, capture=True)
        self.assertEqual(count, len(CAPTURE_REQUIRED))
        with zipfile.ZipFile(capture) as bundle:
            self.assertEqual(bundle.read(f"{CAPTURE_ROOT}/packaging/chatgpt_capture/extension/options.js"), b"committed companion\n")
        self.assertEqual(hashlib.sha256(capture.read_bytes()).hexdigest(), capture_digest)
        self.git("update-index", "--no-assume-unchanged", "src/main.rs", "packaging/chatgpt_capture/extension/options.js")
        with self.assertRaisesRegex(ValueError, "clean tracked checkout"):
            package_committed(self.root, self.out)
        self.assertEqual(hashlib.sha256(source.read_bytes()).hexdigest(), digest)

    def test_companion_packaging_does_not_require_git_or_unrelated_sources(self):
        root = self.root.parent / "portable-source"
        root.mkdir()
        for name in CAPTURE_REQUIRED:
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("companion fixture\n", encoding="utf-8")
        (root / "unrelated.txt").write_text("not shipped", encoding="utf-8")
        from unittest.mock import patch
        with patch("package_source.subprocess.run", side_effect=AssertionError("Git must not run")):
            archive, digest, count = package_capture(root, self.out)
            self.assertEqual(count, len(CAPTURE_REQUIRED))
            self.assertEqual(package_capture(root, self.out)[1], digest)
        with zipfile.ZipFile(archive) as bundle:
            self.assertEqual(set(bundle.namelist()), {f"{CAPTURE_ROOT}/{name}" for name in CAPTURE_REQUIRED})
        asset = root / "packaging/chatgpt_capture/extension/options.js"
        asset.write_text("gh" + "p_" + "x" * 36, encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "likely private content"):
            package_capture(root, self.out)
        self.assertEqual(hashlib.sha256(archive.read_bytes()).hexdigest(), digest)
        asset.unlink()
        with self.assertRaisesRegex(ValueError, "Missing companion source"):
            package_capture(root, self.out)
        self.assertEqual(hashlib.sha256(archive.read_bytes()).hexdigest(), digest)

    def test_companion_rejects_symlink_input_without_git(self):
        for name in CAPTURE_REQUIRED:
            self.write(name, "companion fixture\n")
        asset = self.root / "packaging/chatgpt_capture/extension/options.js"
        target = self.write("outside.txt", "private fixture")
        asset.unlink()
        try:
            asset.symlink_to(target)
        except OSError as exc:
            self.skipTest(str(exc))
        with self.assertRaisesRegex(ValueError, "regular file"):
            package_capture(self.root, self.out)


if __name__ == "__main__":
    unittest.main()
