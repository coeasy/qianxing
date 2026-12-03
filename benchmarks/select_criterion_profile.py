#!/usr/bin/env python3
"""Choose the smallest Criterion profile covering a pull request's Rust scope."""

from __future__ import annotations

import copy
import subprocess
import sys
import tomllib
from pathlib import PurePosixPath

from run_rust_bench import criterion_profile_for_changed_files

RELEASE_VERSIONS = {"0.4.3", "0.4.4"}
LOCAL_RELEASE_VERSION = "<local-release-version>"
DEPENDENCY_SECTIONS = {"dependencies", "dev-dependencies", "build-dependencies"}


def _is_release_version(value: object) -> bool:
    return isinstance(value, str) and value in RELEASE_VERSIONS


def _git_file(revision: str, path: str) -> str:
    result = subprocess.run(
        ["git", "show", f"{revision}:{path}"],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    return result.stdout


def _normalize_manifest(value: dict) -> dict:
    normalized = copy.deepcopy(value)
    package = normalized.get("package")
    if isinstance(package, dict) and _is_release_version(package.get("version")):
        package["version"] = LOCAL_RELEASE_VERSION

    workspace = normalized.get("workspace")
    if isinstance(workspace, dict):
        workspace_package = workspace.get("package")
        if isinstance(workspace_package, dict) and _is_release_version(workspace_package.get("version")):
            workspace_package["version"] = LOCAL_RELEASE_VERSION

    def normalize_dependencies(node: dict) -> None:
        for section, dependencies in node.items():
            if section in DEPENDENCY_SECTIONS and isinstance(dependencies, dict):
                for name, spec in dependencies.items():
                    if (
                        name.startswith("qx-")
                        and isinstance(spec, dict)
                        and "path" in spec
                        and _is_release_version(spec.get("version"))
                    ):
                        spec["version"] = LOCAL_RELEASE_VERSION
                    if isinstance(spec, dict):
                        normalize_dependencies(spec)
            elif isinstance(dependencies, dict):
                normalize_dependencies(dependencies)

    normalize_dependencies(normalized)
    return normalized


def _normalize_lockfile(value: dict) -> dict:
    normalized = copy.deepcopy(value)
    for package in normalized.get("package", []):
        is_workspace_package = "source" not in package and (
            package.get("name", "").startswith("qx-")
            or package.get("name") == "contract-tests"
        )
        if is_workspace_package and _is_release_version(package.get("version")):
            package["version"] = LOCAL_RELEASE_VERSION
    return normalized


def release_version_only_manifest_changes(base_sha: str, head_sha: str, paths: list[str]) -> bool:
    """Check parsed Cargo files, allowing only the local 0.4.3 -> 0.4.4 bump."""
    manifests = [path for path in paths if path != "Cargo.lock"]
    if not manifests:
        return False

    changed = False
    for path in manifests:
        before = tomllib.loads(_git_file(base_sha, path))
        after = tomllib.loads(_git_file(head_sha, path))
        if before != after:
            changed = True
        if _normalize_manifest(before) != _normalize_manifest(after):
            return False

    if "Cargo.lock" in paths:
        before_lock = tomllib.loads(_git_file(base_sha, "Cargo.lock"))
        after_lock = tomllib.loads(_git_file(head_sha, "Cargo.lock"))
        if before_lock != after_lock:
            changed = True
        if _normalize_lockfile(before_lock) != _normalize_lockfile(after_lock):
            return False

    return changed


def criterion_scope_paths(base_sha: str, head_sha: str, paths: list[str]) -> list[str]:
    manifest_paths = [
        path
        for path in paths
        if path == "Cargo.lock"
        or path == "Cargo.toml"
        or (path.startswith("crates/") and PurePosixPath(path).name == "Cargo.toml")
    ]
    if not release_version_only_manifest_changes(base_sha, head_sha, manifest_paths):
        return paths
    ignored = set(manifest_paths)
    return [path for path in paths if path not in ignored]


def main() -> int:
    if len(sys.argv) != 3:
        print("usage: select_criterion_profile.py BASE_SHA HEAD_SHA", file=sys.stderr)
        return 2
    base_sha, head_sha = sys.argv[1:]
    result = subprocess.run(
        ["git", "diff", "--name-only", base_sha, head_sha],
        check=False,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if result.returncode:
        sys.stderr.write(result.stderr)
        return result.returncode
    paths = result.stdout.splitlines()
    try:
        scoped_paths = criterion_scope_paths(base_sha, head_sha, paths)
    except subprocess.CalledProcessError as error:
        sys.stderr.write(error.stderr)
        return error.returncode
    except (tomllib.TOMLDecodeError, KeyError) as error:
        print(f"Could not safely classify Cargo manifest changes: {error}", file=sys.stderr)
        return 1
    if scoped_paths != paths:
        print("Ignoring verified local Cargo release-version bumps for Criterion scope.", file=sys.stderr)
    profile = criterion_profile_for_changed_files(scoped_paths)
    print(f"profile={profile}")
    print(f"Selected Criterion profile {profile} from {len(paths)} changed paths.", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
