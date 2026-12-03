#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Submit added, changed, and removed canonical pages to IndexNow."""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET

ENDPOINT = "https://api.indexnow.org/indexnow"
SITE_DIR = Path(__file__).resolve().parents[1] / "site"
SITEMAP_NS = "{http://www.sitemaps.org/schemas/sitemap/0.9}"
BATCH_SIZE = 10_000
ATTEMPTS = 4
MAX_RETRY_DELAY = 60
HTTP_TIMEOUT = 15


class NoRedirects(urllib.request.HTTPRedirectHandler):
    """Require the requested URL to respond directly."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def page_path(url: str, base: str) -> str:
    path = url.removeprefix(base)
    if not url.startswith(base) or not re.fullmatch(r"(?:[a-z0-9-]+\.html)?", path):
        raise ValueError(f"URL is outside the canonical page set: {url!r}")
    return path or "index.html"


def site_manifest(site: Path) -> tuple[str, dict[str, str]]:
    sitemap = ET.parse(site / "sitemap.xml").getroot()
    if sitemap.tag != f"{SITEMAP_NS}urlset":
        raise ValueError("Expected a sitemap URL set.")
    urls = [row.findtext(f"{SITEMAP_NS}loc", "") for row in sitemap.findall(f"{SITEMAP_NS}url")]
    roots = [url for url in urls if url.endswith("/")]
    if len(roots) != 1 or len(urls) != len(set(urls)):
        raise ValueError("The sitemap must contain one root URL and no duplicates.")
    base = roots[0]
    parsed = urllib.parse.urlsplit(base)
    if (
        parsed.scheme != "https"
        or not re.fullmatch(r"[a-z0-9-]+(?:\.[a-z0-9-]+)+", parsed.netloc)
        or not re.fullmatch(r"/(?:[a-z0-9-]+/)?", parsed.path)
        or parsed.query or parsed.fragment
    ):
        raise ValueError(f"Invalid canonical site URL: {base!r}")
    if (site / "CNAME").is_file() and base != f"https://{(site / 'CNAME').read_text().strip()}/":
        raise ValueError("The sitemap root must match site/CNAME.")
    return base, {
        url: hashlib.sha256((site / page_path(url, base)).read_bytes()).hexdigest()
        for url in urls
    }


def load_state(path: Path | None, base: str) -> dict[str, str]:
    if path is None or not path.exists():
        return {}
    state = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(state, dict) or state.get("version") != 1 or not isinstance(state.get("urls"), dict):
        raise ValueError("Invalid IndexNow state manifest.")
    if state.get("base") != base:
        return {}
    for url, digest in state["urls"].items():
        page_path(url, base)
        if not isinstance(digest, str) or not re.fullmatch(r"[a-f0-9]{64}", digest):
            raise ValueError(f"Invalid content digest for {url}.")
    return state["urls"]


def save_state(path: Path, base: str, urls: dict[str, str], deploy_sha: str) -> None:
    document = {"version": 1, "base": base, "deploySha": deploy_sha, "urls": urls}
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as output:
        temporary = Path(output.name)
        try:
            json.dump(document, output, sort_keys=True, indent=2)
            output.write("\n")
            output.close()
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)


def retry_after(header: str | None) -> float | None:
    if header is None:
        return None
    if header.isascii() and header.isdecimal():
        return float(header)
    try:
        when = parsedate_to_datetime(header)
    except (ValueError, TypeError, OverflowError):
        return None
    return max(0, (when - datetime.now(timezone.utc)).total_seconds()) if when.tzinfo else None


def submit(opener, payload: dict) -> int:
    request = urllib.request.Request(
        ENDPOINT, data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json; charset=utf-8"}, method="POST",
    )
    for attempt in range(ATTEMPTS):
        wait = None
        try:
            with opener.open(request, timeout=HTTP_TIMEOUT) as response:
                if response.status in {200, 202}:
                    return response.status
                raise ValueError(f"Unexpected HTTP {response.status} from IndexNow.")
        except urllib.error.HTTPError as error:
            detail = f"HTTP {error.code} from IndexNow for {payload['host']} ({payload['keyLocation']})."
            wait = retry_after(error.headers.get("Retry-After"))
            error.close()
            if error.code != 429 and not 500 <= error.code <= 599:
                raise ValueError(detail) from error
        except (OSError, http.client.HTTPException) as error:
            detail = f"IndexNow request failed for {payload['host']}. {error}"
        if attempt + 1 == ATTEMPTS:
            raise ValueError(detail)
        delay = max(2 ** attempt, wait or 0)
        if delay > MAX_RETRY_DELAY:
            raise ValueError(f"{detail} Retry after {delay:g} seconds.")
        print(f"{detail} Retrying in {delay:g} seconds.", file=sys.stderr)
        time.sleep(delay)
    raise AssertionError("Retry loop ended without a result.")


def check_deployed(opener, site: Path, base: str, key_url: str, key: bytes,
                   urls: dict[str, str], work: list[str]) -> None:
    expected = {
        key_url: hashlib.sha256(key).hexdigest(),
        f"{base}sitemap.xml": hashlib.sha256((site / "sitemap.xml").read_bytes()).hexdigest(),
    }
    expected.update({url: urls.get(url) for url in work})
    for url, digest in expected.items():
        try:
            with opener.open(url, timeout=HTTP_TIMEOUT) as response:
                actual = hashlib.sha256(response.read(8 * 1024 * 1024 + 1)).hexdigest()
                if response.status != 200 or actual != digest:
                    raise ValueError(f"Deployed contents differ from the expected contents at {url}.")
        except urllib.error.HTTPError as error:
            error.close()
            if digest is not None or error.code not in {404, 410}:
                raise ValueError(f"Unexpected HTTP {error.code} at {url}.") from error


def run(args) -> None:
    key = args.key
    if not key or not re.fullmatch(r"[0-9a-fA-F]{8,128}", key):
        raise ValueError("Use --key or INDEXNOW_KEY with an 8 to 128 character hexadecimal key.")
    key_file = args.site_dir / f"{key}.txt"
    if key_file.read_bytes() != key.encode():
        raise ValueError(f"IndexNow key file contents must match its name. See {key_file}.")

    base, current = site_manifest(args.site_dir)
    acknowledged = load_state(args.state, base)
    changed = sorted(url for url in current.keys() | acknowledged.keys() if current.get(url) != acknowledged.get(url))
    if not changed:
        print("No canonical URL changes.")
        return

    host = urllib.parse.urlsplit(base).netloc
    key_url = f"{base}{key_file.name}"
    if args.dry_run:
        print(f"{len(changed)} canonical URL changes for {host}.")
        for url in changed:
            print(f"{'Add or update' if url in current else 'Remove'} {url}")
        return

    opener = urllib.request.build_opener(NoRedirects())
    if args.verify_live:
        check_deployed(opener, args.site_dir, base, key_url, key.encode(), current, changed)
    for start in range(0, len(changed), BATCH_SIZE):
        batch = changed[start:start + BATCH_SIZE]
        status = submit(opener, {"host": host, "key": key, "keyLocation": key_url, "urlList": batch})
        print(f"IndexNow received {len(batch)} URLs for {host} (HTTP {status}).")
        if args.state is not None:
            for url in batch:
                if url in current:
                    acknowledged[url] = current[url]
                else:
                    acknowledged.pop(url)
            save_state(args.state, base, acknowledged, args.deploy_sha)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--site-dir", type=Path, default=SITE_DIR)
    parser.add_argument("--key", default=os.environ.get("INDEXNOW_KEY"))
    parser.add_argument("--state", type=Path)
    parser.add_argument("--deploy-sha", default=os.environ.get("GITHUB_SHA", ""))
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--verify-live", action="store_true", help="Check the public deployment before submission.")
    args = parser.parse_args()
    try:
        run(args)
    except (OSError, ValueError, ET.ParseError) as error:
        print(f"IndexNow submission failed. {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
