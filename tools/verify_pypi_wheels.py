#!/usr/bin/env python3
"""Verify that PyPI serves the exact wheels assembled for a release.

The workflow uses ``preflight`` before upload so an exact prior upload can be
continued safely, while an absent version may be published. ``verify`` polls
PyPI after upload and downloads every wheel to compare its actual bytes with
the release artifacts.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Callable
from urllib.error import HTTPError
from urllib.parse import urlparse
from urllib.request import urlopen as _urlopen


PROJECT = "qianxing"
PYPI_JSON = "https://pypi.org/pypi/{project}/{version}/json"
WHEEL_COUNT = 3
CHUNK_SIZE = 1024 * 1024


class VerificationError(RuntimeError):
    pass


def _sha256_file(path: Path) -> tuple[str, int]:
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as stream:
        while chunk := stream.read(CHUNK_SIZE):
            digest.update(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def _expected_wheels(directory: Path) -> dict[str, dict[str, object]]:
    wheels = sorted(directory.glob("*.whl"), key=lambda path: path.name)
    if len(wheels) != WHEEL_COUNT:
        raise VerificationError(
            f"expected exactly {WHEEL_COUNT} release wheels in {directory}, found {len(wheels)}"
        )
    expected: dict[str, dict[str, object]] = {}
    for path in wheels:
        digest, size = _sha256_file(path)
        expected[path.name] = {"sha256": digest, "size": size}
    return expected


def _read_json(url: str, opener: Callable = _urlopen) -> dict:
    try:
        with opener(url, timeout=30) as response:
            payload = response.read()
    except HTTPError:
        raise
    except Exception as error:  # pragma: no cover - exercised by network failures in CI
        raise VerificationError(f"could not read PyPI metadata: {error}") from error
    try:
        result = json.loads(payload)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise VerificationError(f"PyPI returned invalid JSON: {error}") from error
    if not isinstance(result, dict):
        raise VerificationError("PyPI metadata root must be an object")
    return result


def _download_digest(url: str, opener: Callable = _urlopen) -> tuple[str, int]:
    parsed = urlparse(url)
    if parsed.scheme != "https" or parsed.hostname != "files.pythonhosted.org" or parsed.username:
        raise VerificationError(f"refusing untrusted PyPI artifact URL: {url}")
    digest = hashlib.sha256()
    size = 0
    try:
        with opener(url, timeout=60) as response:
            final = urlparse(response.geturl())
            if final.scheme != "https" or final.hostname != "files.pythonhosted.org":
                raise VerificationError(f"PyPI artifact redirected to an untrusted host: {final.netloc}")
            while chunk := response.read(CHUNK_SIZE):
                digest.update(chunk)
                size += len(chunk)
    except VerificationError:
        raise
    except Exception as error:  # pragma: no cover - exercised by network failures in CI
        raise VerificationError(f"could not download PyPI wheel: {error}") from error
    return digest.hexdigest(), size


def _verify_metadata(
    metadata: dict,
    version: str,
    expected: dict[str, dict[str, object]],
    opener: Callable = _urlopen,
) -> list[dict[str, object]]:
    info = metadata.get("info")
    files = metadata.get("urls")
    if not isinstance(info, dict) or info.get("version") != version:
        raise VerificationError(f"PyPI metadata version does not match {version}")
    if not isinstance(files, list):
        raise VerificationError("PyPI metadata has no files list")
    wheels = {item.get("filename"): item for item in files if isinstance(item, dict)
              and isinstance(item.get("filename"), str) and item["filename"].endswith(".whl")}
    expected_names = set(expected)
    actual_names = set(wheels)
    if actual_names != expected_names:
        raise VerificationError(
            "PyPI wheel filenames differ from the release set; "
            f"missing={sorted(expected_names - actual_names)}, extra={sorted(actual_names - expected_names)}"
        )

    results = []
    for name in sorted(expected):
        item = wheels[name]
        expected_digest = str(expected[name]["sha256"])
        expected_size = int(expected[name]["size"])
        digests = item.get("digests")
        metadata_digest = digests.get("sha256") if isinstance(digests, dict) else None
        if metadata_digest != expected_digest:
            raise VerificationError(f"PyPI metadata SHA-256 differs for {name}")
        url = item.get("url")
        if not isinstance(url, str):
            raise VerificationError(f"PyPI metadata has no download URL for {name}")
        actual_digest, actual_size = _download_digest(url, opener)
        if actual_digest != expected_digest or actual_size != expected_size:
            raise VerificationError(
                f"PyPI wheel bytes differ for {name}: expected sha256={expected_digest} "
                f"size={expected_size}, got sha256={actual_digest} size={actual_size}"
            )
        declared_size = item.get("size")
        if declared_size is not None and declared_size != actual_size:
            raise VerificationError(f"PyPI metadata size differs from downloaded bytes for {name}")
        results.append({
            "filename": name,
            "size": actual_size,
            "sha256": actual_digest,
            "pypi_url": url,
        })
    return results


def verify_pypi_wheels(
    version: str,
    wheels_dir: Path,
    *,
    mode: str = "verify",
    attempts: int = 30,
    delay_seconds: float = 10,
    opener: Callable = _urlopen,
    sleep: Callable = time.sleep,
) -> dict[str, object]:
    normalized = version.removeprefix("v")
    if not normalized or "/" in normalized or ".." in normalized:
        raise VerificationError(f"invalid package version: {version!r}")
    if mode not in {"preflight", "verify"}:
        raise VerificationError(f"unsupported verification mode: {mode}")
    if attempts < 1 or delay_seconds < 0:
        raise VerificationError("attempts must be positive and delay_seconds cannot be negative")
    expected = _expected_wheels(wheels_dir)
    metadata_url = PYPI_JSON.format(project=PROJECT, version=normalized)

    if mode == "preflight":
        try:
            metadata = _read_json(metadata_url, opener)
        except HTTPError as error:
            if error.code == 404:
                return {
                    "schema_version": 1,
                    "project": PROJECT,
                    "version": normalized,
                    "status": "absent",
                    "files": [],
                }
            raise VerificationError(f"PyPI preflight failed with HTTP {error.code}") from error
        results = _verify_metadata(metadata, normalized, expected, opener)
        return {
            "schema_version": 1,
            "project": PROJECT,
            "version": normalized,
            "status": "exact",
            "files": results,
        }

    last_missing: str | None = None
    for attempt in range(attempts):
        try:
            metadata = _read_json(metadata_url, opener)
            results = _verify_metadata(metadata, normalized, expected, opener)
            return {
                "schema_version": 1,
                "project": PROJECT,
                "version": normalized,
                "status": "verified",
                "verified_at_utc": datetime.now(timezone.utc).isoformat(),
                "files": results,
            }
        except HTTPError as error:
            if error.code != 404:
                raise VerificationError(f"PyPI verification failed with HTTP {error.code}") from error
            last_missing = "version is not visible yet"
        except VerificationError as error:
            # During upload, the metadata can briefly show fewer than all three
            # wheel files. Only this bounded visibility case is retried.
            if "wheel filenames differ" not in str(error) or "extra=[]" not in str(error):
                raise
            last_missing = str(error)
        if attempt + 1 < attempts:
            sleep(delay_seconds)
    raise VerificationError(
        f"PyPI did not expose the complete wheel set after {attempts} attempts: {last_missing}"
    )


def _write_report(path: Path, report: dict[str, object]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("preflight", "verify"), required=True)
    parser.add_argument("--version", required=True, help="release version, with or without the v prefix")
    parser.add_argument("--wheels-dir", type=Path, required=True)
    parser.add_argument("--attempts", type=int, default=30)
    parser.add_argument("--delay-seconds", type=float, default=10)
    parser.add_argument("--output", type=Path, help="write the verification record to this path")
    args = parser.parse_args(argv)
    try:
        report = verify_pypi_wheels(
            args.version,
            args.wheels_dir,
            mode=args.mode,
            attempts=args.attempts,
            delay_seconds=args.delay_seconds,
        )
        if args.output:
            _write_report(args.output, report)
        github_output = os.environ.get("GITHUB_OUTPUT")
        if args.mode == "preflight" and github_output:
            with Path(github_output).open("a", encoding="utf-8") as stream:
                stream.write(f"status={report['status']}\n")
        print(json.dumps(report, ensure_ascii=False, sort_keys=True))
        return 0
    except (OSError, VerificationError) as error:
        print(f"PyPI wheel verification failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
