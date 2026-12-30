#!/usr/bin/env python3
"""Exercise Linux packaging with a tiny offline Cargo project."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux packaging")
class LinuxPackageTargetTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        scripts = self.root / "scripts"
        scripts.mkdir()
        for name in ("package-linux.sh", "check-budgets.py"):
            shutil.copyfile(Path(__file__).with_name(name), scripts / name)
        (self.root / "README.md").touch()
        (self.root / "Cargo.toml").write_text(
            '[package]\nname = "biotorrent"\nversion = "0.0.1"\nedition = "2021"\n'
        )
        self.source = self.root / "src/main.rs"
        self.source.parent.mkdir()
        self.source.write_text('fn main() { println!("FRESH"); }')
        self.stem = "biotorrent-0.0.1-linux-x86_64"
        self.archive = self.root / "dist" / f"{self.stem}.zip"
        # Keep Git root discovery and all build output inside the fixture.
        self.env = {
            "GIT_CEILING_DIRECTORIES": str(self.root.parent),
            "PATH": f"{scripts}:{os.environ['PATH']}",
            "HOME": str(Path.home()),
            "CARGO_HOME": str(self.root / "cargo-home"),
            "CARGO_NET_OFFLINE": "true",
        }
        for key in ("RUSTUP_HOME", "RUSTUP_TOOLCHAIN"):
            if key in os.environ:
                self.env[key] = os.environ[key]
        self.command("cargo", "generate-lockfile").check_returncode()

    def command(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            args, cwd=self.root, env=self.env, timeout=30, text=True, capture_output=True
        )

    def assert_package(self, target: Path) -> None:
        result = self.command("bash", "scripts/package-linux.sh")
        self.assertEqual(result.returncode, 0, result.stderr)
        with zipfile.ZipFile(self.archive) as archive:
            self.assertEqual(archive.read(f"{self.stem}/biotorrent.desktop"), b"FRESH\n")
            self.assertEqual(
                archive.read(f"{self.stem}/biotorrent"),
                (target / "release/biotorrent").read_bytes(),
                "Archived executable differs from Cargo output",
            )

    def test_default_target(self) -> None:
        self.assert_package(self.root / "target")

    def test_default_target_with_old_binary(self) -> None:
        old = self.root / "target/release/biotorrent"
        old.parent.mkdir(parents=True)
        old.write_text("stale")
        self.assert_package(self.root / "target")

    def test_empty_cached_executable_does_not_stage(self) -> None:
        self.command("cargo", "build", "--release", "--locked").check_returncode()
        (self.root / "target/release/biotorrent").write_bytes(b"")
        result = self.command("bash", "scripts/package-linux.sh")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("Empty biotorrent executable", result.stderr)
        self.assertFalse((self.root / "dist").exists())

    def test_custom_target_without_default_binary(self) -> None:
        target = self.root / "build output"
        self.env["CARGO_TARGET_DIR"] = str(target)
        self.assert_package(target)

    def test_custom_target_with_stale_default_binary(self) -> None:
        self.source.write_text('fn main() { println!("OLD"); }')
        self.command("cargo", "build", "--release", "--locked").check_returncode()
        self.source.write_text('fn main() { println!("FRESH"); }')
        self.env["CARGO_TARGET_DIR"] = "other output"
        self.assert_package(self.root / "other output")

    def test_configured_target_without_environment_override(self) -> None:
        config = self.root / ".cargo/config.toml"
        config.parent.mkdir()
        config.write_text('[build]\ntarget-dir = "configured output"\n')
        self.assert_package(self.root / "configured output")

    def test_invalid_artifact_or_failed_build_does_not_stage(self) -> None:
        cargo = self.root / "scripts/cargo"
        cargo.write_text("""#!/bin/sh
if [ "$1" = metadata ]; then
    echo '{"packages":[{"version":"0.0.1"}]}'
else
    echo "$MESSAGES"
    exit "$BUILD_STATUS"
fi
""")
        cargo.chmod(0o755)
        artifact = {
            "reason": "compiler-artifact",
            "target": {"kind": ["bin"], "name": "biotorrent"},
            "executable": "/bin/echo",
        }
        missing = "did not report a biotorrent executable"
        for messages, status, error in (
            ([artifact], 1, None),
            ([{"reason": "build-finished", "success": True}], 0, missing),
            ([dict(artifact, target={"kind": ["bin"], "name": "other"})], 0, missing),
            ([dict(artifact, target={"kind": ["example"], "name": "biotorrent"})], 0, missing),
            ([dict(artifact, executable=None)], 0, missing),
            ([dict(artifact, executable=str(self.root / "missing"))], 0, "Missing biotorrent executable"),
            ([artifact, artifact], 0, "multiple biotorrent executables"),
        ):
            with self.subTest(messages=messages, status=status):
                self.env["MESSAGES"] = "\n".join(map(json.dumps, messages))
                self.env["BUILD_STATUS"] = str(status)
                result = self.command("bash", "scripts/package-linux.sh")
                self.assertNotEqual(result.returncode, 0)
                if error:
                    self.assertIn(error, result.stderr)
                self.assertFalse((self.root / "dist").exists())


if __name__ == "__main__":
    unittest.main()
