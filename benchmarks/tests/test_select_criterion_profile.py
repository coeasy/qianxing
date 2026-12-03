from __future__ import annotations

import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from select_criterion_profile import criterion_scope_paths, release_version_only_manifest_changes


BASE_FILES = {
    "Cargo.toml": '''[workspace.package]\nversion = "0.4.3"\n[workspace.dependencies]\nqx-core = { version = "0.4.3", path = "crates/qx-core" }\n''',
    "crates/qx-app/Cargo.toml": '''[package]\nname = "qx-app"\nversion = "0.4.3"\n[dependencies]\nqx-core = { version = "0.4.3", path = "../qx-core" }\n''',
    "Cargo.lock": '''version = 4\n\n[[package]]\nname = "qx-core"\nversion = "0.4.3"\n\n[[package]]\nname = "serde"\nversion = "1.0.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n''',
}
RELEASE_FILES = {
    "Cargo.toml": '''[workspace.package]\nversion = "0.4.4"\n[workspace.dependencies]\nqx-core = { version = "0.4.4", path = "crates/qx-core" }\n''',
    "crates/qx-app/Cargo.toml": '''[package]\nname = "qx-app"\nversion = "0.4.4"\n[dependencies]\nqx-core = { version = "0.4.4", path = "../qx-core" }\n''',
    "Cargo.lock": '''version = 4\n\n[[package]]\nname = "qx-core"\nversion = "0.4.4"\n\n[[package]]\nname = "serde"\nversion = "1.0.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n''',
}


def git_show_fixture(files_by_revision: dict[str, dict[str, str]]):
    def run(args: list[str], **_kwargs: object) -> SimpleNamespace:
        revision, path = args[2].split(":", 1)
        return SimpleNamespace(stdout=files_by_revision[revision][path])

    return run


class ReleaseVersionManifestScopeTests(unittest.TestCase):
    def test_only_local_package_and_path_dependency_version_bumps_are_ignored(self) -> None:
        with patch("select_criterion_profile.subprocess.run", side_effect=git_show_fixture({"base": BASE_FILES, "head": RELEASE_FILES})):
            self.assertTrue(
                release_version_only_manifest_changes(
                    "base", "head", ["Cargo.toml", "Cargo.lock", "crates/qx-app/Cargo.toml"]
                )
            )

    def test_feature_or_external_dependency_change_stays_in_criterion_scope(self) -> None:
        for changed_manifest in (
            BASE_FILES["Cargo.toml"].replace('[workspace.dependencies]', '[workspace.dependencies]\nserde = "1.0.999"'),
            BASE_FILES["Cargo.toml"].replace('[workspace.package]', '[features]\ndefault = ["sqlite"]\n[workspace.package]'),
        ):
            files = {"base": BASE_FILES, "head": {**RELEASE_FILES, "Cargo.toml": changed_manifest}}
            with self.subTest(manifest=changed_manifest), patch(
                "select_criterion_profile.subprocess.run", side_effect=git_show_fixture(files)
            ):
                self.assertFalse(
                    release_version_only_manifest_changes(
                        "base", "head", ["Cargo.toml", "Cargo.lock"]
                    )
                )

    def test_external_lockfile_change_stays_in_criterion_scope(self) -> None:
        changed_lock = RELEASE_FILES["Cargo.lock"].replace('version = "1.0.0"', 'version = "1.0.1"')
        files = {"base": BASE_FILES, "head": {**RELEASE_FILES, "Cargo.lock": changed_lock}}
        with patch("select_criterion_profile.subprocess.run", side_effect=git_show_fixture(files)):
            self.assertFalse(
                release_version_only_manifest_changes("base", "head", ["Cargo.toml", "Cargo.lock"])
            )

    def test_version_only_manifests_are_removed_but_rust_sources_remain(self) -> None:
        files = {"base": BASE_FILES, "head": RELEASE_FILES}
        paths = ["Cargo.toml", "Cargo.lock", "crates/qx-app/Cargo.toml", "crates/qx-app/src/strategy_recipe.rs"]
        with patch("select_criterion_profile.subprocess.run", side_effect=git_show_fixture(files)):
            self.assertEqual(
                criterion_scope_paths("base", "head", paths),
                ["crates/qx-app/src/strategy_recipe.rs"],
            )


if __name__ == "__main__":
    unittest.main()
