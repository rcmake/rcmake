#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Prepare the tracked Wefti site and package metadata for a custom domain."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import difflib
from html.parser import HTMLParser
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
LEGACY_HOST = "wefti.github.io"
LEGACY_PATH = "/wefti"
REPOSITORY = "https://github.com/wefti/wefti"
LEGACY_URL = re.compile(
    rf"(?<![\w.@/-])(?:https?://|//)?{re.escape(LEGACY_HOST + LEGACY_PATH)}"
    r"(?=/|$|[\s?#\"'\x60<>,;:)\]}])/?",
    re.IGNORECASE,
)
LABEL = re.compile(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?")
TOKEN = re.compile(r"[A-Za-z0-9_-]{16,128}")
KEY = re.compile(r"[0-9a-fA-F]{8,128}")
GOOGLE_FILE = re.compile(r"google[0-9a-fA-F]{16,64}\.html")
META = re.compile(r'^ *<meta name="(google-site-verification|msvalidate\.01)"[^>]*>\n', re.M)
CARDS = (
    "og-card",
    "social-preview",
)


@dataclass(frozen=True)
class Change:
    before: bytes | None
    after: bytes


class Page(HTMLParser):
    """Read the canonical link and check embedded JSON-LD."""

    def __init__(self, content: str) -> None:
        super().__init__()
        self.canonicals: list[str] = []
        self.jsonld: list[str] | None = None
        self.feed(content)
        self.close()
        if self.jsonld is not None:
            raise ValueError("Unclosed JSON-LD script.")

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "link" and attrs.get("rel") == "canonical":
            self.canonicals.append(attrs.get("href", ""))
        if tag == "script" and attrs.get("type") == "application/ld+json":
            self.jsonld = []

    def handle_data(self, data):
        if self.jsonld is not None:
            self.jsonld.append(data)

    def handle_endtag(self, tag):
        if tag == "script" and self.jsonld is not None:
            json.loads("".join(self.jsonld))
            self.jsonld = None


def hostname(value: str) -> str:
    name = value.lower()
    labels = name.split(".")
    if (
        len(name) > 253 or len(labels) < 2
        or any(not LABEL.fullmatch(label) for label in labels)
        or not re.search(r"[a-z]", labels[-1])
        or name.endswith(".github.io")
    ):
        raise argparse.ArgumentTypeError(f"Expected a custom DNS hostname. Got {value!r}.")
    return name


def git(root: Path, *args: str) -> list[str]:
    result = subprocess.run(
        ["git", "-C", str(root), *args], check=True, capture_output=True, timeout=30,
    )
    return result.stdout.decode("utf-8").rstrip("\0").split("\0") if result.stdout else []


def verification(args) -> tuple[dict[str, bytes], dict[str, str]]:
    files = {}
    meta = {}
    if args.google_verify is not None:
        path = Path(args.google_verify)
        if path.is_file():
            if not GOOGLE_FILE.fullmatch(path.name):
                raise ValueError("Use the original Google verification file name.")
            content = path.read_bytes()
            expected = f"google-site-verification: {path.name}".encode()
            if content not in {expected, expected + b"\n", expected + b"\r\n"}:
                raise ValueError("Google verification file contents must match its name.")
            files[f"site/{path.name}"] = content
        else:
            meta["google-site-verification"] = verification_token(args.google_verify)
    if args.bing_verify is not None:
        meta["msvalidate.01"] = verification_token(args.bing_verify)
    if args.indexnow_key is not None:
        if not KEY.fullmatch(args.indexnow_key):
            raise ValueError("The IndexNow key must contain 8 to 128 hexadecimal characters.")
        files[f"site/{args.indexnow_key}.txt"] = args.indexnow_key.encode()
    return files, meta


def verification_token(value: str) -> str:
    if not TOKEN.fullmatch(value) or re.search(
        r"placeholder|replace[-_]?me|your[-_]?(?:token|key)|^(.)\1+$", value, re.I
    ):
        raise ValueError("Use a verification token issued by the provider.")
    return value


def rewrite_url(match: re.Match, domain: str) -> str:
    old = match[0]
    if old.lower().startswith(("https://", "http://", "//")):
        return f"https://{domain}/"
    return domain + ("/" if old.endswith("/") else "")


def rewrite(name: str, old: str, domain: str, tokens: dict[str, str]) -> str:
    replace = lambda value: LEGACY_URL.sub(lambda match: rewrite_url(match, domain), value)
    if name == "site/feed.xml":
        # Atom IDs identify existing entries. Change the navigation links only.
        parts = re.split(r"(<id>[^<]+</id>)", old)
        new = "".join(part if part.startswith("<id>") else replace(part) for part in parts)
    else:
        new = replace(old)
    if name == "site/404.html":
        new = re.sub(r'(?<=["\'])/wefti/(?=[\w"\'])', "/", new)
    if name in {"Cargo.toml", "flake.nix", "packaging/nixpkgs/package.nix"}:
        new = re.sub(
            rf'(?m)^(\s*homepage\s*=\s*)"{re.escape(REPOSITORY)}"',
            rf'\g<1>"https://{domain}/"', new,
        )
    if name == "site/index.html" and tokens:
        new = META.sub(lambda match: "" if match[1] in tokens else match[0], new)
        tags = "".join(f'  <meta name="{name}" content="{token}">\n' for name, token in tokens.items())
        new = new.replace("</head>", tags + "</head>", 1)
    return new


def read_file(root: Path, name: str) -> bytes | None:
    path = root / name
    if path.is_symlink() or not path.resolve().is_relative_to(root):
        raise ValueError(f"Expected a regular file inside the checkout. Got {name}.")
    return path.read_bytes() if path.exists() else None


def render_card(root: Path, svg: bytes) -> bytes:
    renderer = shutil.which("rsvg-convert")
    if renderer:
        command = [renderer]
    elif renderer := shutil.which("magick"):
        command = [renderer, "-background", "none", "svg:-", "-strip", "png:-"]
    else:
        raise ValueError("Install rsvg-convert or ImageMagick to update the social images.")
    return subprocess.run(
        command, input=svg, check=True, capture_output=True, cwd=root, timeout=30,
    ).stdout


def plan(root: Path, args) -> dict[str, Change]:
    cname = read_file(root, "site/CNAME")
    wanted_cname = f"{args.domain}\n".encode()
    if cname is not None and cname != wanted_cname:
        raise ValueError("site/CNAME already specifies a different primary domain.")
    files, tokens = verification(args)
    changes = {}

    def add(name: str, before: bytes | None, after: bytes) -> None:
        if before != after:
            changes[name] = Change(before, after)

    for name in git(root, "ls-files", "-z"):
        path = root / name
        if path.is_symlink() or not path.is_file():
            continue
        before = read_file(root, name)
        if b"\0" in before:
            continue
        try:
            old = before.decode("utf-8")
        except UnicodeDecodeError:
            continue
        new = rewrite(name, old, args.domain, tokens)
        add(name, before, new.encode())

    add("site/CNAME", cname, wanted_cname)
    for name, after in files.items():
        before = read_file(root, name)
        if before is not None and before != after:
            raise ValueError(f"Existing verification file has different contents. See {name}.")
        add(name, before, after)

    for card in CARDS:
        site_svg = f"site/assets/{card}.svg"
        brand_svg = f"assets/brand/{card}.svg"
        if site_svg in changes:
            svg = changes[site_svg].after
            png = render_card(root, svg)
            add(brand_svg, read_file(root, brand_svg), svg)
            for directory in ("site/assets", "assets/brand"):
                target = f"{directory}/{card}.png"
                add(target, read_file(root, target), png)

    validate(root, changes, f"https://{args.domain}/")
    return changes


def validate(root: Path, changes: dict[str, Change], base: str) -> None:
    for name, change in changes.items():
        path = Path(name)
        if path.suffix in {".json", ".webmanifest"}:
            json.loads(change.after)
        elif path.suffix in {".xml", ".svg"}:
            ET.fromstring(change.after)
        elif path.name == "Cargo.toml":
            tomllib.loads(change.after.decode())

    def contents(name: str) -> bytes:
        return changes[name].after if name in changes else (root / name).read_bytes()

    namespace = "{http://www.sitemaps.org/schemas/sitemap/0.9}"
    sitemap = ET.fromstring(contents("site/sitemap.xml"))
    urls = [node.text for node in sitemap.findall(f"{namespace}url/{namespace}loc")]
    if not urls or len(urls) != len(set(urls)):
        raise ValueError("The sitemap must contain unique canonical page URLs.")
    for url in urls:
        if not url or not url.startswith(base):
            raise ValueError(f"Unexpected sitemap URL {url!r}.")
        rel = url.removeprefix(base) or "index.html"
        if not re.fullmatch(r"[a-z0-9-]+\.html", rel):
            raise ValueError(f"Unexpected sitemap path {rel!r}.")
        if Page(contents(f"site/{rel}").decode()).canonicals != [url]:
            raise ValueError(f"Canonical link does not match the sitemap for {rel}.")
    if f"Sitemap: {base}sitemap.xml".encode() not in contents("site/robots.txt").splitlines():
        raise ValueError("robots.txt must advertise the canonical sitemap.")


def apply(root: Path, changes: dict[str, Change]) -> None:
    unstaged = set(git(root, "diff", "--name-only", "-z"))
    for name, change in changes.items():
        if name in unstaged or read_file(root, name) != change.before:
            raise ValueError(f"Stage or restore the local changes to {name} before applying.")

    staged = {}
    completed = []
    try:
        for name, change in changes.items():
            path = root / name
            mode = path.stat().st_mode & 0o777 if change.before is not None else 0o644
            with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as output:
                staged[name] = Path(output.name)
                output.write(change.after)
            staged[name].chmod(mode)
        for name, path in staged.items():
            path.replace(root / name)
            completed.append(name)
    except OSError:
        for name in reversed(completed):
            path = root / name
            before = changes[name].before
            if before is None:
                path.unlink()
            else:
                path.write_bytes(before)
        raise
    finally:
        for path in staged.values():
            path.unlink(missing_ok=True)


def report(changes: dict[str, Change]) -> None:
    for name, change in changes.items():
        before = change.before or b""
        if Path(name).suffix == ".png":
            print(f"Update raster image {name}")
            continue
        diff = difflib.unified_diff(
            before.decode().splitlines(), change.after.decode().splitlines(),
            fromfile=f"a/{name}" if change.before is not None else "/dev/null", tofile=f"b/{name}",
            n=2,
        )
        print("\n".join(diff))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--domain", required=True, type=hostname)
    parser.add_argument("--secondary", type=hostname)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="Show the changes. This is the default.")
    mode.add_argument("--apply", action="store_true", help="Write the changes to the checkout.")
    parser.add_argument("--google-verify", metavar="FILE_OR_TOKEN")
    parser.add_argument("--bing-verify", metavar="TOKEN")
    parser.add_argument("--indexnow-key", metavar="HEX")
    parser.add_argument("--repo-root", type=Path, default=ROOT)
    args = parser.parse_args()
    if args.domain == args.secondary:
        parser.error("The primary and secondary domains must differ.")
    root = args.repo_root.resolve()
    try:
        changes = plan(root, args)
        if args.apply:
            apply(root, changes)
        elif changes:
            print(f"URL map: https://{LEGACY_HOST}{LEGACY_PATH}/ → https://{args.domain}/")
            report(changes)
        print(f"{len(changes)} files {'changed' if args.apply else 'would change'}.")
        if changes:
            print(f"Set the Pages custom domain to {args.domain} and configure DNS and HTTPS.")
            if args.secondary:
                print(f"Configure HTTPS and a path-preserving redirect from {args.secondary} to {args.domain}.")
            print("Follow docs/DOMAIN_CUTOVER.md for deployment and search verification.")
    except (OSError, ValueError, ET.ParseError, subprocess.SubprocessError) as error:
        print(f"Domain cutover failed. {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
