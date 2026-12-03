# SPDX-License-Identifier: MIT OR Apache-2.0
"""Test IndexNow payloads, state, deployed files, and retry behavior."""

from __future__ import annotations

import argparse
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
from urllib.error import HTTPError, URLError
from xml.sax.saxutils import escape

SCRIPT = Path(__file__).resolve().parents[2] / "scripts/submit-indexnow.py"
SPEC = importlib.util.spec_from_file_location("submit_indexnow", SCRIPT)
indexnow = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(indexnow)
BASE = "https://wefti.dev/"
KEY = "e91bc5cce70c94f84a6ed84e58049e18"


def http_error(code: int, retry_after: str | None = None) -> HTTPError:
    headers = {"Retry-After": retry_after} if retry_after is not None else {}
    return HTTPError(indexnow.ENDPOINT, code, "IndexNow", headers, io.BytesIO())


class Response(io.BytesIO):
    def __init__(self, status: int = 200, data: bytes = b"") -> None:
        super().__init__(data)
        self.status = status


class SubmitIndexNowTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory(prefix="wefti-indexnow-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.site = self.root / "site"
        self.site.mkdir()
        (self.site / "CNAME").write_text("wefti.dev\n")
        (self.site / f"{KEY}.txt").write_bytes(KEY.encode())
        self.state = self.root / "state.json"
        self.args = argparse.Namespace(
            site_dir=self.site, key=KEY, state=self.state, deploy_sha="deploy-1",
            dry_run=False, verify_live=False,
        )
        self.pages("index.html", "old.html")

    def pages(self, *names: str) -> None:
        urls = []
        for name in names:
            url = BASE if name == "index.html" else BASE + name
            urls.append(url)
            (self.site / name).write_text(f'<link rel="canonical" href="{url}">\n<h1>{name}</h1>')
        self.sitemap(*urls)

    def sitemap(self, *urls: str) -> None:
        body = "".join(f"<url><loc>{escape(url)}</loc></url>" for url in urls)
        (self.site / "sitemap.xml").write_text(
            f'<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">{body}</urlset>'
        )

    def test_dry_run_reads_the_manifest_without_writing(self) -> None:
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--site-dir", str(self.site), "--key", KEY,
             "--state", str(self.state), "--dry-run"],
            capture_output=True, text=True, timeout=5,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"Add or update {BASE}old.html", result.stdout)
        self.assertFalse(self.state.exists())

    def test_only_new_changed_and_removed_pages_are_submitted(self) -> None:
        with mock.patch.object(indexnow.urllib.request, "build_opener") as build:
            opener = build.return_value
            opener.open.side_effect = [Response(), Response(202)]
            indexnow.run(self.args)
            self.pages("index.html", "new.html")
            indexnow.run(self.args)
            unchanged = self.state.read_bytes()
            indexnow.run(self.args)

        self.assertEqual(opener.open.call_count, 2)
        request = opener.open.call_args.args[0]
        self.assertEqual(request.full_url, indexnow.ENDPOINT)
        self.assertEqual(request.get_method(), "POST")
        self.assertEqual(request.get_header("Content-type"), "application/json; charset=utf-8")
        self.assertEqual(json.loads(request.data), {
            "host": "wefti.dev", "key": KEY, "keyLocation": f"{BASE}{KEY}.txt",
            "urlList": [BASE + "new.html", BASE + "old.html"],
        })
        state = json.loads(self.state.read_bytes())
        self.assertEqual(state["deploySha"], "deploy-1")
        self.assertEqual(set(state["urls"]), {BASE, BASE + "new.html"})
        self.assertEqual(self.state.read_bytes(), unchanged)

    def test_content_changes_retry_and_checkpoint_acknowledged_batches(self) -> None:
        with mock.patch.object(indexnow.urllib.request, "build_opener") as build, \
                mock.patch.object(indexnow, "BATCH_SIZE", 1), \
                mock.patch.object(indexnow.time, "sleep") as sleep:
            opener = build.return_value
            opener.open.side_effect = [Response(), Response()]
            indexnow.run(self.args)
            (self.site / "index.html").write_text("Changed.")
            (self.site / "old.html").write_text("Also changed.")
            self.args.deploy_sha = "deploy-2"
            opener.open.side_effect = [
                http_error(429, "3"), http_error(503), URLError("network"), Response(202), http_error(422),
            ]
            with self.assertRaisesRegex(ValueError, "422.*wefti.dev"):
                indexnow.run(self.args)
            self.assertEqual(sleep.call_args_list, [mock.call(3), mock.call(2), mock.call(4)])

            opener.open.reset_mock()
            opener.open.side_effect = [Response()]
            indexnow.run(self.args)
            request = opener.open.call_args.args[0]
            self.assertEqual(json.loads(request.data)["urlList"], [BASE + "old.html"])

    def test_unreasonably_long_retry_after_does_not_retry_early(self) -> None:
        opener = mock.Mock()
        opener.open.side_effect = http_error(429, "120")
        with mock.patch.object(indexnow.time, "sleep") as sleep:
            with self.assertRaisesRegex(ValueError, "Retry after 120 seconds"):
                indexnow.submit(opener, {"host": "wefti.dev", "keyLocation": BASE + KEY + ".txt"})
            sleep.assert_not_called()
        self.assertEqual(opener.open.call_count, 1)

    def test_bad_key_and_foreign_urls_prevent_submission(self) -> None:
        with mock.patch.object(indexnow.urllib.request, "build_opener") as build:
            (self.site / f"{KEY}.txt").write_text("wrong")
            with self.assertRaisesRegex(ValueError, "key file contents"):
                indexnow.run(self.args)
            (self.site / f"{KEY}.txt").write_text(KEY)
            for url in ("https://other.dev/old.html", BASE + "../old.html", BASE + "old.html?x=1"):
                with self.subTest(url=url):
                    self.sitemap(BASE, url)
                    with self.assertRaisesRegex(ValueError, "outside the canonical page set"):
                        indexnow.run(self.args)
            build.assert_not_called()
        self.assertFalse(self.state.exists())

    def test_live_checks_verify_content_and_real_deletions(self) -> None:
        self.args.verify_live = True
        with mock.patch.object(indexnow.urllib.request, "build_opener") as build:
            opener = build.return_value

            def respond(request, *, timeout):
                if isinstance(request, str):
                    if request == BASE + "old.html" and missing:
                        raise http_error(404)
                    name = "index.html" if request == BASE else request.removeprefix(BASE)
                    return Response(data=(self.site / name).read_bytes())
                return Response()

            missing = False
            opener.open.side_effect = respond
            indexnow.run(self.args)
            self.pages("index.html")
            with self.assertRaisesRegex(ValueError, "Deployed contents differ.*old.html"):
                indexnow.run(self.args)
            missing = True
            indexnow.run(self.args)
            self.assertEqual(set(json.loads(self.state.read_bytes())["urls"]), {BASE})


if __name__ == "__main__":
    unittest.main()
