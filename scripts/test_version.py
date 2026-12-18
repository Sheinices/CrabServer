"""Exercise the release tag rules without writing into the working tree."""

from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import version


class ReleaseVersionTests(unittest.TestCase):
    def test_android_code_from_tag_needs_only_the_version_script(self):
        with tempfile.TemporaryDirectory() as folder:
            script = Path(folder) / "version.py"
            shutil.copyfile(version.__file__, script)
            for tag, expected in (("v0.2.4", 4), ("0.3.0", 1000), ("v1.0.0", 998000)):
                with self.subTest(tag=tag):
                    result = subprocess.run(
                        [sys.executable, "-I", script, "--android-code", "--", tag],
                        check=True,
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(result.stdout.strip(), str(expected))
            self.assertEqual(list(Path(folder).iterdir()), [script])

    def test_rejects_malformed_tags_and_invalid_android_versions(self):
        invalid = (
            "", "v", "v0.02.4", "v1.2", "1.2.3-beta", "0.2.4\nother=value",
            "0.2.0", "0.1000.0", "0.2.1000", "2101.0.0",
        )
        for tag in invalid:
            with self.subTest(tag=tag):
                result = subprocess.run(
                    [sys.executable, "-I", version.__file__, "--android-code", "--", tag],
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

    def test_build_sets_all_packages_and_docs_without_upgrading_dependencies(self):
        number = "2.7.11"
        files = version.release_files(number)
        for folder, packages in version.PROJECTS.items():
            manifest = files[folder / "Cargo.toml"]
            self.assertIn(f'name = "{packages[0]}"\nversion = "{number}"', manifest)
            lock_path = folder / "Cargo.lock"
            before = (version.ROOT / lock_path).read_text(encoding="utf-8")
            for name in packages:
                field = rf'(^name = "{name}"\nversion = ")[^"]+"'
                before = re.sub(field, rf'\g<1>{number}"', before, flags=re.MULTILINE)
            self.assertEqual(files[lock_path], before)

        self.assertIn(f"1.2 CrabServer {number}", files[Path("docs/api.md")])
        self.assertIn(f"--version {number}", files[Path("docs/install.md")])
        self.assertNotIn(Path("docs/crabplay.md"), files)
        self.assertIn(f"CrabServer-{number}-<abi>.apk", files[Path("docs/android.md")])
        self.assertIn(f"| {version.android_code(number)} |", files[Path("docs/android.md")])

    def test_failed_guide_generation_restores_original_files(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            original = version.release_files(version.project_version())
            for path, content in original.items():
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                (root / path).write_text(content, encoding="utf-8")
            with patch.object(version, "ROOT", root), patch.object(version.subprocess, "run") as build:
                build.side_effect = subprocess.CalledProcessError(1, ["node"])
                with self.assertRaises(subprocess.CalledProcessError):
                    version.synchronize("2.7.11", check=False)
                build.assert_called_once()
            for path, content in original.items():
                self.assertEqual((root / path).read_text(encoding="utf-8"), content)


if __name__ == "__main__":
    unittest.main()
