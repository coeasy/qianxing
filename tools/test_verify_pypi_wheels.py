from __future__ import annotations

import hashlib
import json
import tempfile
import unittest
from io import BytesIO
from pathlib import Path
from urllib.error import HTTPError

from tools.verify_pypi_wheels import VerificationError, verify_pypi_wheels


class Response(BytesIO):
    def __init__(self, payload: bytes, url: str):
        super().__init__(payload)
        self.url = url

    def __enter__(self):
        return self

    def __exit__(self, *_args):
        self.close()

    def geturl(self):
        return self.url


class VerifyPypiWheelsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.wheels_dir = Path(self.temp.name) / "wheels"
        self.wheels_dir.mkdir()
        self.payloads = {
            "qianxing-0.4.3-cp310-abi3-win_amd64.whl": b"windows wheel bytes",
            "qianxing-0.4.3-cp310-abi3-macosx_11_0_arm64.whl": b"mac wheel bytes",
            "qianxing-0.4.3-cp310-abi3-manylinux_2_35_x86_64.whl": b"linux wheel bytes",
        }
        for name, payload in self.payloads.items():
            (self.wheels_dir / name).write_bytes(payload)
        self.metadata = self._metadata()
        self.metadata_requests = 0
        self.wheel_payloads = dict(self.payloads)

    def _metadata(self, names=None):
        names = list(self.payloads if names is None else names)
        urls = []
        for name in names:
            payload = self.payloads[name]
            urls.append({
                "filename": name,
                "url": f"https://files.pythonhosted.org/packages/test/{name}",
                "size": len(payload),
                "digests": {"sha256": hashlib.sha256(payload).hexdigest()},
            })
        return {"info": {"version": "0.4.3"}, "urls": urls}

    def _opener(self, url, timeout=30):
        if url == "https://pypi.org/pypi/qianxing/0.4.3/json":
            self.metadata_requests += 1
            return Response(json.dumps(self.metadata).encode(), url)
        name = url.rsplit("/", 1)[-1]
        if name not in self.wheel_payloads:
            raise AssertionError(f"unexpected URL: {url}; timeout={timeout}")
        return Response(self.wheel_payloads[name], url)

    def test_verify_downloads_and_compares_all_three_wheel_bytes(self):
        report = verify_pypi_wheels("v0.4.3", self.wheels_dir, opener=self._opener)

        self.assertEqual(report["status"], "verified")
        self.assertEqual([item["filename"] for item in report["files"]], sorted(self.payloads))
        self.assertEqual(self.metadata_requests, 1)

    def test_preflight_marks_absent_version_safe_to_publish(self):
        def absent(url, timeout=30):
            raise HTTPError(url, 404, "not found", None, None)

        report = verify_pypi_wheels("0.4.3", self.wheels_dir, mode="preflight", opener=absent)

        self.assertEqual(report["status"], "absent")

    def test_preflight_accepts_only_a_byte_identical_existing_version(self):
        report = verify_pypi_wheels(
            "0.4.3", self.wheels_dir, mode="preflight", opener=self._opener
        )
        self.assertEqual(report["status"], "exact")

        self.wheel_payloads[next(iter(self.wheel_payloads))] = b"different bytes"
        with self.assertRaisesRegex(VerificationError, "bytes differ"):
            verify_pypi_wheels("0.4.3", self.wheels_dir, mode="preflight", opener=self._opener)

    def test_verify_retries_until_all_wheels_are_visible(self):
        complete_metadata = self.metadata
        self.metadata = self._metadata(names=[])
        sleeps = []

        def reveal_wheels(_delay):
            sleeps.append(_delay)
            self.metadata = complete_metadata

        report = verify_pypi_wheels(
            "0.4.3",
            self.wheels_dir,
            attempts=3,
            delay_seconds=0,
            opener=self._opener,
            sleep=reveal_wheels,
        )

        self.assertEqual(report["status"], "verified")
        self.assertEqual(len(sleeps), 1)

    def test_verify_refuses_an_unexpected_pypi_wheel(self):
        extra = "qianxing-0.4.3-py3-none-any.whl"
        self.payloads[extra] = b"unexpected"
        self.metadata = self._metadata()

        with self.assertRaisesRegex(VerificationError, "filenames differ"):
            verify_pypi_wheels("0.4.3", self.wheels_dir, opener=self._opener)

    def test_verify_refuses_non_pypi_download_hosts(self):
        first = next(iter(self.metadata["urls"]))
        first["url"] = "https://example.invalid/wheel.whl"
        with self.assertRaisesRegex(VerificationError, "untrusted PyPI artifact URL"):
            verify_pypi_wheels("0.4.3", self.wheels_dir, opener=self._opener)

    def test_requires_exactly_three_local_wheels(self):
        (self.wheels_dir / "extra.whl").write_bytes(b"extra")
        with self.assertRaisesRegex(VerificationError, "expected exactly 3"):
            verify_pypi_wheels("0.4.3", self.wheels_dir, opener=self._opener)


if __name__ == "__main__":
    unittest.main()
