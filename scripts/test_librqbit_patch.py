"""Verify the bounded librqbit source patch and preserved upstream attribution."""

from __future__ import annotations

import hashlib
import json
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
VENDOR = ROOT / "vendor/librqbit"
MODIFIED_UPSTREAM_FILES = {
    "src/session.rs",
    "src/torrent_state/initializing.rs",
    "src/torrent_state/mod.rs",
}
LOCAL_FILES = {
    "BIOTORRENT_PATCH.md",
    "LICENSE",
    "LICENSE-APACHE",
    "UPSTREAM_PROVENANCE.json",
}


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


class LibrqbitPatchTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.provenance = json.loads((VENDOR / "UPSTREAM_PROVENANCE.json").read_text())
        cls.upstream_files = cls.provenance["files"]

    def test_patch_resolves_to_original_package_version(self) -> None:
        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text())
        patch_path = manifest["patch"]["crates-io"]["librqbit"]["path"]
        self.assertEqual((ROOT / patch_path).resolve(), VENDOR.resolve())
        package = tomllib.loads((VENDOR / "Cargo.toml").read_text())["package"]
        self.assertEqual(package["name"], "librqbit")
        self.assertEqual(package["version"], "9.1.0")
        self.assertEqual(package["license"], "Apache-2.0")
        dependency = manifest["dependencies"]["librqbit"]
        self.assertFalse(dependency["default-features"])
        self.assertEqual(dependency["features"], ["rust-tls", "disable-upload"])

    def test_upstream_manifest_and_feature_definitions_are_unchanged(self) -> None:
        for name in ("Cargo.toml", "Cargo.toml.orig"):
            with self.subTest(path=name):
                self.assertEqual(sha256(VENDOR / name), self.upstream_files[name])

    def test_unmodified_package_files_keep_their_registry_bytes(self) -> None:
        for name, expected in self.upstream_files.items():
            if name in MODIFIED_UPSTREAM_FILES:
                continue
            with self.subTest(path=name):
                self.assertEqual(sha256(VENDOR / name), expected)

    def test_package_contains_only_upstream_and_documented_local_files(self) -> None:
        actual = {path.relative_to(VENDOR).as_posix() for path in VENDOR.rglob("*") if path.is_file()}
        self.assertEqual(actual, set(self.upstream_files) | LOCAL_FILES)

    def test_license_copies_match_recorded_sources(self) -> None:
        self.assertEqual(sha256(VENDOR / "LICENSE"), self.provenance["license_sha256"])
        self.assertEqual(
            sha256(VENDOR / "LICENSE-APACHE"), self.provenance["apache_license_sha256"]
        )

    def test_provenance_matches_locked_registry_release(self) -> None:
        self.assertEqual(
            self.provenance["registry_checksum"],
            "4e35a06e481e854f69141928d067406397b3ad7a47bfdc095bc31325f44f5d13",
        )
        vcs = json.loads((VENDOR / ".cargo_vcs_info.json").read_text())
        self.assertEqual(vcs["git"]["sha1"], self.provenance["vcs_commit"])
        self.assertEqual(vcs["path_in_vcs"], "crates/librqbit")


if __name__ == "__main__":
    unittest.main()
