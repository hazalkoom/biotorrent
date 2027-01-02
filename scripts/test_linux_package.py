#!/usr/bin/env python3
"""Exercise the generated Linux installer without building or changing desktop defaults."""

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from textwrap import dedent

if __package__:
    from .fixture_shell import run_bash
else:
    from fixture_shell import run_bash


def executable(path: Path, commands: str) -> None:
    path.write_text("#!/bin/sh\nset -eu\n" + dedent(commands) + "\n", encoding="utf-8")
    path.chmod(0o755)


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux package installer")
class LinuxInstallerTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.home = self.root / "home"
        self.hooks = self.root / "hooks"
        scripts = self.root / "scripts"
        scripts.mkdir()
        for name in ("package-linux.sh", "check-budgets.py"):
            shutil.copyfile(Path(__file__).with_name(name), scripts / name)
        (self.root / "README.md").touch()
        # Keep the package script's root discovery and build inside the fixture.
        executable(scripts / "git", "pwd")
        executable(
            scripts / "cargo",
            r"""
            if [ "$1" = metadata ]; then
                echo '{"packages":[{"version":"1.0"}]}'
            elif [ "$1" = build ]; then
                printf '{"reason":"compiler-artifact","target":{"name":"biotorrent","kind":["bin"]},"executable":"%s/target/release/biotorrent"}\n' "$PWD"
            else
                exit 2
            fi
            """,
        )
        binary = self.root / "target/release/biotorrent"
        binary.parent.mkdir(parents=True)
        executable(
            binary,
            r"""
            case "$1" in
                --print-desktop-entry) ;;
                --install-browser-hosts) exit 0 ;;
                --install-desktop-entry)
                    [ ! -f "$HOME/fail-install" ] || exit 1
                    printf '%s\n' "$0" > "$HOME/installer-command"
                    mkdir -p "$XDG_DATA_HOME/applications"
                    exec > "$XDG_DATA_HOME/applications/biotorrent.desktop" ;;
                *) exit 2 ;;
            esac
            echo '[Desktop Entry]'
            echo 'Name=BioTorrent'
            printf 'Exec="%s" %%U\n' "$0"
            echo 'MimeType=application/x-bittorrent;x-scheme-handler/magnet;'
            """,
        )
        for hook in ("xdg-mime", "update-desktop-database"):
            executable(scripts / hook, r'''printf '%s\n' "$@" >> "$HOOKS"''')
        self.env = {
            "PATH": f"{scripts}:{os.defpath}",
            "HOME": str(self.home),
            "HOOKS": str(self.hooks),
        }
        result = run_bash(
            [shutil.which("bash"), "scripts/package-linux.sh"],
            cwd=self.root,
            env=self.env,
            timeout=10,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.installer = self.root / "dist/biotorrent-1.0-linux-x86_64/install-linux.sh"

    def install(self, **overrides: str) -> subprocess.CompletedProcess:
        return run_bash(
            [shutil.which("bash"), str(self.installer)],
            cwd=self.root,
            env={**self.env, **overrides},
            timeout=10,
        )

    def test_launcher_preserves_installed_path_and_url_argument(self) -> None:
        home = self.root / "Music & Movies"
        result = self.install(HOME=str(home))
        self.assertEqual(result.returncode, 0, result.stderr)
        # The installed executable owns the same legacy migration as the Settings action.
        self.assertEqual(
            (home / "installer-command").read_text().strip(), str(home / ".local/bin/biotorrent")
        )
        entry = home / ".local/share/applications/biotorrent.desktop"
        lines = entry.read_text().splitlines()
        self.assertIn(f'Exec="{home}/.local/bin/biotorrent" %U', lines)
        self.assertIn("MimeType=application/x-bittorrent;x-scheme-handler/magnet;", lines)

    def test_custom_data_directory_is_used_for_install_and_refresh(self) -> None:
        data = self.root / "desktop data"
        result = self.install(XDG_DATA_HOME=str(data))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((data / "applications/biotorrent.desktop").is_file())
        self.assertFalse((self.home / ".local/share/applications").exists())
        self.assertEqual(
            self.hooks.read_text().splitlines(),
            [
                "default",
                "biotorrent.desktop",
                "application/x-bittorrent",
                "x-scheme-handler/magnet",
                str(data / "applications"),
            ],
        )

    def test_empty_or_relative_data_directory_uses_default(self) -> None:
        for value in ("", "relative"):
            with self.subTest(value=value):
                home = self.root / (value or "empty")
                result = self.install(HOME=str(home), XDG_DATA_HOME=value)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue((home / ".local/share/applications/biotorrent.desktop").is_file())

    def test_failed_install_preserves_existing_launcher_and_skips_hooks(self) -> None:
        entry = self.home / ".local/share/applications/biotorrent.desktop"
        entry.parent.mkdir(parents=True)
        entry.write_text("previous launcher")
        (self.home / "fail-install").touch()
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(entry.read_text(), "previous launcher")
        self.assertFalse(self.hooks.exists())


if __name__ == "__main__":
    unittest.main()
