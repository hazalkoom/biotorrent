"""Exercise the real Windows package script with isolated native commands on Linux."""

import hashlib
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
    path.write_text("#!/bin/sh\nset -eu\n" + body, encoding="utf-8")
    path.chmod(0o755)


@unittest.skipUnless(sys.platform == "linux" and PWSH, "requires Linux and pwsh")
class WindowsPackagingTests(unittest.TestCase):
    def package(self, case):
        tmp = tempfile.TemporaryDirectory(prefix="windows package ")
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        (root / "scripts").mkdir()
        for script in Path(__file__).parent.glob("*.ps1"):
            shutil.copyfile(script, root / "scripts" / script.name)
        # Expand-Archive on Linux drops the executable bit on the shell stand-in.
        portable_test = root / "scripts/test-portable-windows.ps1"
        portable_test.write_text(portable_test.read_text().replace(
            '    $reg = Join-Path $folder.FullName "register-handlers.reg"',
            '    & /bin/chmod +x (Join-Path $folder.FullName "biotorrent.exe")\n'
            '    $reg = Join-Path $folder.FullName "register-handlers.reg"',
        ))
        (root / "README.md").write_text("fixture")
        self.dist = root / "dist"
        self.dist.mkdir()
        self.manifest = self.dist / "SHA256SUMS-windows.txt"
        self.manifest.write_text("old checksums")
        self.archive = self.dist / f"{PACKAGE}.zip"
        self.installer = self.dist / f"{PACKAGE}-setup.exe"
        self.installer.write_text("old installer")
        self.binary = root / "target/release/biotorrent.exe"
        self.binary.parent.mkdir(parents=True)
        # A previous build still runs and can mask Cargo's failure with a zero exit code.
        executable(self.binary, r'''
[ "$1" = --print-windows-reg ] || exit 2
[ "$CASE" != empty-reg ] || exit 0
echo 'Windows Registry Editor Version 5.00'
for handler in BioTorrent.TorrentFile magnet; do
    printf '%s\n' '[HKEY_CURRENT_USER\Software\Classes\'"$handler"'\shell\open\command]'
    printf '@="\\"%s\\" \\"%%1\\""\n' "$0"
done
[ "$CASE" != failed-reg ] || exit 31
''')
        executable(root / "cargo", r'''
case "$1" in
    metadata)
        [ "$CASE" != empty-metadata ] || exit 0
        if [ "$CASE" = missing-version ]; then echo '{"packages":[{}]}'; exit 0; fi
        echo '{"packages":[{"version":"1.2.0"}]}'
        [ "$CASE" != failed-metadata ] || exit 7 ;;
    build)
        [ "$CASE" != failed-build ] || exit 23
        exe="$PWD/target/release/biotorrent.exe"
        case "$CASE" in
            empty-exe) : > "$exe" ;;
            missing-exe) ;;
            *) echo '# fresh' >> "$exe" ;;
        esac
        printf '{"reason":"compiler-artifact","target":{"name":"biotorrent","kind":["bin"]},"executable":"%s"}\n' "$exe" ;;
    *) exit 2 ;;
esac
''')
        if case == "missing-exe":
            self.binary.unlink()
        if case != "skip-iscc":
            executable(root / "ISCC.exe", r'''
[ "$CASE" != failed-iscc ] || exit 27
[ "$CASE" != missing-installer ] || exit 0
output=dist/biotorrent-1.2.0-windows-x86_64-setup.exe
if [ "$CASE" = empty-installer ]; then : > "$output"; else echo 'new installer' > "$output"; fi
[ "$CASE" != partial-iscc ] || exit 27
''')
        # Linux command lookup needs an alias for the relative Windows executable path.
        (root / "run.ps1").write_text(
            rf'''Set-Alias 'dist\{PACKAGE}\biotorrent.exe' "$PWD/dist/{PACKAGE}/biotorrent.exe"
& ./scripts/package-windows.ps1
''')
        return subprocess.run(
            [PWSH, "-NoProfile", "-NonInteractive", "-File", "run.ps1"],
            cwd=root, text=True, capture_output=True, timeout=45,
            env={
                "HOME": str(root), "PATH": str(root), "CASE": case, "LANG": "C.UTF-8",
                "POWERSHELL_TELEMETRY_OPTOUT": "1", "POWERSHELL_UPDATECHECK": "Off",
            },
        )

    def test_failure_stops_packaging_and_invalidates_previous_checksums(self):
        before_staging = ("failed-metadata", "empty-metadata", "missing-version", "failed-build")
        exit_codes = {"failed-metadata": 7, "failed-build": 23, "failed-iscc": 27, "partial-iscc": 27}
        for case in (
            *before_staging, "missing-exe", "empty-exe", "failed-reg", "empty-reg",
            "failed-iscc", "partial-iscc", "missing-installer", "empty-installer",
        ):
            with self.subTest(case=case):
                result = self.package(case)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertFalse(self.manifest.exists(), result.stderr)
                self.assertNotIn("Packaged", result.stdout)
                if case in exit_codes:
                    self.assertIn(f"exit code {exit_codes[case]}", result.stderr)
                if case in before_staging:
                    self.assertFalse(self.binary.read_bytes().endswith(b"# fresh\n"))
                    self.assertFalse((self.dist / PACKAGE).exists())
                    self.assertFalse(self.archive.exists())

    def test_checksums_cover_only_this_runs_packages(self):
        for case in ("success", "skip-iscc"):
            with self.subTest(case=case):
                result = self.package(case)
                self.assertEqual(result.returncode, 0, result.stderr)
                with zipfile.ZipFile(self.archive) as archive:
                    self.assertTrue(archive.read("biotorrent.exe").endswith(b"# fresh\n"))
                files = [self.archive]
                if case == "success":
                    self.assertEqual(self.installer.read_text(), "new installer\n")
                    files.append(self.installer)
                else:
                    self.assertFalse(self.installer.exists())
                    self.assertNotIn("Packaged installer", result.stdout)
                expected = [
                    f"{hashlib.sha256(file.read_bytes()).hexdigest()}  {file.name}" for file in files
                ]
                self.assertCountEqual(self.manifest.read_text().splitlines(), expected)


if __name__ == "__main__":
    unittest.main()
