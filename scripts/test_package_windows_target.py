"""Check the Windows ZIP and Inno inputs using isolated Cargo output on Linux."""

import json
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path


PWSH = shutil.which("pwsh")
PACKAGE = "biotorrent-1.2.0-windows-x86_64"


def executable(path, body):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("#!/bin/sh\nset -eu\n" + body, encoding="utf-8")
    path.chmod(0o755)


def artifact(path, name="biotorrent", kind="bin"):
    return {
        "reason": "compiler-artifact",
        "target": {"name": name, "kind": [kind]},
        "executable": str(path) if path else None,
    }


@unittest.skipUnless(sys.platform == "linux" and PWSH, "requires Linux and pwsh")
class WindowsPackageTargetTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="windows package ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        scripts = self.root / "scripts"
        scripts.mkdir()
        for script in Path(__file__).parent.glob("*.ps1"):
            shutil.copyfile(script, scripts / script.name)
        # Expand-Archive on Linux drops the executable bit on the shell stand-in.
        portable_test = scripts / "test-portable-windows.ps1"
        portable_test.write_text(portable_test.read_text().replace(
            '    $reg = Join-Path $folder.FullName "register-handlers.reg"',
            '    & /bin/chmod +x (Join-Path $folder.FullName "biotorrent.exe")\n'
            '    $reg = Join-Path $folder.FullName "register-handlers.reg"',
        ))
        shutil.copyfile(Path(__file__).with_name("installer-windows.iss"), scripts / "installer-windows.iss")
        (self.root / "README.md").touch()
        self.default = self.root / "target/release/biotorrent.exe"
        self.custom = self.root / "custom target [Ω]" / "x86_64-pc-windows-msvc/release/biotorrent.exe"
        executable(self.root / "cargo", r'''
case "$1" in
    metadata) echo '{"packages":[{"version":"1.2.0"}]}' ;;
    build) printf '%s\n' "$@" > build-args; printf '%s\n' "$MESSAGES"; exit "$BUILD_STATUS" ;;
    *) exit 2 ;;
esac
''')
        # Record the compiler inputs so we can resolve [Files] relative to the script.
        executable(self.root / "ISCC.exe", rf'''
printf '%s\n' "$@" > iscc-args
echo installer > dist/{PACKAGE}-setup.exe
''')
        (self.root / "run.ps1").write_text(
            rf'''Set-Alias 'dist\{PACKAGE}\biotorrent.exe' "$PWD/dist/{PACKAGE}/biotorrent.exe"
& ./scripts/package-windows.ps1
''')

    def package(self, messages, custom=True, status=0):
        env = {
            "HOME": str(self.root), "PATH": str(self.root), "LANG": "C.UTF-8",
            "POWERSHELL_TELEMETRY_OPTOUT": "1", "POWERSHELL_UPDATECHECK": "Off",
            "MESSAGES": "\n".join(json.dumps(m, ensure_ascii=False) for m in messages),
            "BUILD_STATUS": str(status),
        }
        if custom:
            env["CARGO_TARGET_DIR"] = str(self.custom.parents[2])
        return subprocess.run(
            [PWSH, "-NoProfile", "-NonInteractive", "-File", "run.ps1"],
            cwd=self.root, env=env, text=True, capture_output=True, timeout=45,
        )

    def assert_package(self, binary):
        executable(binary, r'''
[ "$1" = --print-windows-reg ] || exit 2
echo 'Windows Registry Editor Version 5.00'
for handler in BioTorrent.TorrentFile magnet; do
    printf '%s\n' '[HKEY_CURRENT_USER\Software\Classes\'"$handler"'\shell\open\command]'
    printf '@="\\"%s\\" \\"%%1\\""\n' "$0"
done
# FRESH
''')
        result = self.package([
            artifact(self.default, name="other"), artifact(self.default, kind="example"),
            artifact(None, kind="lib"), artifact(binary), {"reason": "build-finished"},
        ], custom=binary == self.custom)
        self.assertEqual(result.returncode, 0, result.stderr)
        dist = self.root / "dist"
        with zipfile.ZipFile(dist / f"{PACKAGE}.zip") as archive:
            self.assertEqual(archive.read("biotorrent.exe"), binary.read_bytes())
        self.assertIn("--message-format=json-render-diagnostics", (self.root / "build-args").read_text())
        version, script = (self.root / "iscc-args").read_text().splitlines()
        iss = self.root / script.replace("\\", "/")
        source, = [
            line.split('"')[1] for line in iss.read_text().splitlines()
            if line.startswith('Source:') and 'biotorrent.exe' in line
        ]
        source = source.replace("{#MyAppVersion}", version.removeprefix("/DMyAppVersion="))
        installer_input = iss.parent / source.replace("\\", "/")
        self.assertTrue(installer_input.samefile(dist / PACKAGE / "biotorrent.exe"))
        self.assertEqual(installer_input.read_bytes(), binary.read_bytes())

    def test_default_target(self):
        self.assert_package(self.default)

    def test_custom_target_without_default_binary(self):
        self.assert_package(self.custom)

    def test_custom_target_with_stale_default_binary(self):
        executable(self.default, 'echo OLD\n')
        self.assert_package(self.custom)

    def test_empty_executable_does_not_stage(self):
        self.custom.parent.mkdir(parents=True)
        self.custom.touch()
        result = self.package([artifact(self.custom)])
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("Empty biotorrent executable", result.stderr)
        self.assertFalse((self.root / "dist").exists())

    def test_missing_or_ambiguous_artifact_or_failed_build_does_not_stage(self):
        executable(self.default, 'echo OLD\n')
        missing = "did not report a biotorrent executable"
        for case, messages, status, error in (
            ("missing report", [], 0, missing),
            ("no executable", [artifact(None)], 0, missing),
            ("missing file", [artifact(self.custom)], 0, "Missing biotorrent executable"),
            ("ambiguous", [artifact(self.default)] * 2, 0, "multiple biotorrent executables"),
            ("failed build", [artifact(self.default)], 23, "exit code 23"),
            ("failed build with duplicates", [artifact(self.default)] * 2, 23, "exit code 23"),
        ):
            with self.subTest(case=case):
                result = self.package(messages, status=status)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(error, result.stderr)
                self.assertFalse((self.root / "dist").exists())
