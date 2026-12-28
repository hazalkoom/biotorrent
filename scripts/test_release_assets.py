#!/usr/bin/env python3
"""Run the tag publication step offline with synthetic assets and a stub GitHub CLI."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from textwrap import dedent


WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/release.yml"
LINUX = "release-assets/biotorrent-linux-x86_64"
WINDOWS = "release-assets/biotorrent-windows-x86_64"
REQUIRED = (
    f"{LINUX}/biotorrent-1.2.0-linux-x86_64.zip",
    f"{WINDOWS}/biotorrent-1.2.0-windows-x86_64.zip",
    f"{LINUX}/SHA256SUMS-linux.txt",
    f"{WINDOWS}/SHA256SUMS-windows.txt",
)
INSTALLER = f"{WINDOWS}/biotorrent-1.2.0-windows-x86_64-setup.exe"
BASH = shutil.which("bash")


@unittest.skipUnless(os.name == "posix" and BASH, "release publication runs in POSIX-hosted Bash")
class ReleaseAssetsTests(unittest.TestCase):
    def publish(self, files, notes=""):
        step = WORKFLOW.read_text(encoding="utf-8").split("- name: Create GitHub Release", 1)[1]
        script = dedent(step.split("run: |\n", 1)[1].split("\n      - ", 1)[0])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for filename in files:
                path = root / filename
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("fixture")
            (root / "release-notes.md").write_text(notes)
            # Keep shell startup independent of the caller's terminal. An empty
            # PATH can make a profile's command-not-found handler recurse.
            # No credentials or real CLI on PATH. Record each argument separately.
            stub = r'''gh() { printf '%s\n' "$@" >> args; }'''
            result = subprocess.run(
                [BASH, "--noprofile", "--norc", "-e", "-c", stub + "\n" + script],
                cwd=root, stdin=subprocess.DEVNULL,
                env={"PATH": tmp, "GITHUB_REF_NAME": "v1.2.0", "GITHUB_REPOSITORY": "test/repo"},
                capture_output=True, text=True, timeout=5,
            )
            args = root / "args"
            return result, args.read_text().splitlines() if args.exists() else []

    def test_release_assets_with_and_without_installer_in_both_notes_modes(self):
        for files in (REQUIRED, (*REQUIRED, INSTALLER)):
            for notes in ("", "Changes for this release"):
                with self.subTest(installer=INSTALLER in files, notes=bool(notes)):
                    result, args = self.publish(files, notes)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(args[:3], ["release", "create", "v1.2.0"])
                    mode = ["--notes-file", "release-notes.md"] if notes else ["--generate-notes"]
                    self.assertCountEqual(
                        args[3:], ["--repo", "test/repo", *files, "--title", "BioTorrent v1.2.0", *mode]
                    )

    def test_each_platform_zip_and_checksum_is_required_before_calling_gh(self):
        for missing in REQUIRED:
            with self.subTest(missing=missing):
                result, args = self.publish([f for f in (*REQUIRED, INSTALLER) if f != missing])
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(args, [])

    def test_ambiguous_platform_archive_is_rejected(self):
        extra = f"{WINDOWS}/biotorrent-1.1.0-windows-x86_64.zip"
        result, args = self.publish((*REQUIRED, extra))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("windows ZIP", result.stderr)
        self.assertEqual(args, [])

    def test_unrelated_executables_are_not_published(self):
        result, args = self.publish((*REQUIRED, f"{WINDOWS}/unrelated.exe"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(arg.endswith(".exe") for arg in args))


if __name__ == "__main__":
    unittest.main()
