# SPDX-License-Identifier: MIT OR Apache-2.0
"""Validate site SEO metadata, crawlers, sitemap, LLMs.txt, and JSON-LD."""

from __future__ import annotations

from datetime import date, datetime
from html import unescape
from html.parser import HTMLParser
import json
from pathlib import Path
import re
import struct
import unittest
from urllib.parse import unquote, urljoin, urlparse
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[2]
SITE_DIR = ROOT / "site"
SITE_ORIGIN = "https://wefti.dev/"
REPO_URL = "https://github.com/wefti/wefti"

ATOM_NS = {"atom": "http://www.w3.org/2005/Atom"}
SITEMAP_NS = {"sm": "http://www.sitemaps.org/schemas/sitemap/0.9"}
EM_DASH = "\u2014"
EN_DASH = "\u2013"
CURLY_QUOTES = ("\u2018", "\u2019", "\u201c", "\u201d")

REQUIRED_CRAWLERS = (
    "*",
    "Googlebot",
    "Bingbot",
    "DuckDuckBot",
    "DuckAssistBot",
    "Applebot",
    "Applebot-Extended",
    "OAI-SearchBot",
    "GPTBot",
    "ChatGPT-User",
    "ClaudeBot",
    "Claude-SearchBot",
    "Claude-User",
    "anthropic-ai",
    "PerplexityBot",
    "Perplexity-User",
    "Google-Extended",
    "Meta-ExternalAgent",
    "Amazonbot",
    "YouBot",
    "MistralAI-User",
    "Cohere-ai",
    "Bravebot",
    "KagiBot",
    "ExaBot",
    "PhindBot",
    "TavilyBot",
)

AI_CRAWLERS = (
    "*",
    "Googlebot",
    "Bingbot",
    "Applebot",
    "Applebot-Extended",
    "GPTBot",
    "OAI-SearchBot",
    "ChatGPT-User",
    "ClaudeBot",
    "Claude-SearchBot",
    "anthropic-ai",
    "PerplexityBot",
    "Google-Extended",
    "DuckAssistBot",
    "Meta-ExternalAgent",
)

EXPECTED_PAGES = (
    "index.html",
    "better-cmake.html",
    "cmake-replacement.html",
    "faster-cmake.html",
    "best-cmake-alternative.html",
    "cmake-vs-wefti.html",
    "cmake-lsp.html",
    "cmake-linter-formatter.html",
    "debug-cmake.html",
    "cmake-ci-cache.html",
    "migrate-from-cmake.html",
    "benchmarks.html",
    "install.html",
    "playground.html",
    "dashboard.html",
    "cmake-vs-meson.html",
    "cmake-vs-bazel.html",
    "cmake-vs-xmake.html",
    "cmake-format-alternative.html",
    "cmake-lsp-neocmakelsp-alternative.html",
    "cmake-github-actions.html",
    "python-scikit-build-cmake.html",
    "cmake-slow-configure.html",
    "rust-cmake.html",
    "cmake-vs-muon.html",
)

WAVE_3F_PAGES = (
    "cmake-vs-meson.html",
    "cmake-vs-bazel.html",
    "cmake-vs-xmake.html",
    "cmake-format-alternative.html",
    "cmake-lsp-neocmakelsp-alternative.html",
    "cmake-github-actions.html",
    "python-scikit-build-cmake.html",
    "cmake-slow-configure.html",
)
WAVE_5E_PAGES = (
    "rust-cmake.html",
    "cmake-vs-muon.html",
)
GUIDE_PAGES = WAVE_3F_PAGES + WAVE_5E_PAGES

EXPECTED_GRAPHS = {
    "index.html": {"WebSite", "Organization", "SoftwareApplication", "SoftwareSourceCode", "FAQPage"},
    "better-cmake.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "cmake-replacement.html": {"TechArticle", "BreadcrumbList", "FAQPage"},
    "faster-cmake.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "best-cmake-alternative.html": {"TechArticle", "BreadcrumbList", "FAQPage"},
    "cmake-vs-wefti.html": {"TechArticle", "BreadcrumbList", "FAQPage"},
    "cmake-lsp.html": {"TechArticle", "SoftwareApplication", "SoftwareSourceCode", "HowTo", "BreadcrumbList", "FAQPage"},
    "cmake-linter-formatter.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "debug-cmake.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "cmake-ci-cache.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "migrate-from-cmake.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "benchmarks.html": {"TechArticle", "Dataset", "BreadcrumbList", "FAQPage"},
    "install.html": {"HowTo", "BreadcrumbList", "FAQPage"},
    "playground.html": {"WebApplication", "BreadcrumbList", "FAQPage"},
    "dashboard.html": {"Dataset", "BreadcrumbList", "FAQPage"},
    "cmake-vs-meson.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "cmake-vs-bazel.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "cmake-vs-xmake.html": {"TechArticle", "BreadcrumbList", "FAQPage"},
    "cmake-format-alternative.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "cmake-lsp-neocmakelsp-alternative.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "cmake-github-actions.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "python-scikit-build-cmake.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "cmake-slow-configure.html": {"TechArticle", "HowTo", "BreadcrumbList", "FAQPage"},
    "rust-cmake.html": {"TechArticle", "BreadcrumbList", "FAQPage"},
    "cmake-vs-muon.html": {"TechArticle", "BreadcrumbList", "FAQPage"},
}

# The shared footer of every page, in order. The primary row stays short.
FOOTER_LINKS = (
    ("./", "Overview"),
    ("./benchmarks.html", "Benchmarks"),
    ("./install.html", "Install"),
    ("./playground.html", "Playground"),
    ("./dashboard.html", "Compatibility"),
    (REPO_URL, "GitHub"),
    (f"{REPO_URL}/blob/main/docs/README.md", "Docs"),
)

# Topic guides and machine-readable feeds sit in a collapsed <details> in the footer.
# They are real links in the HTML, so crawlers and readers can both follow them.
FOOTER_MORE_LINKS = (
    ("./better-cmake.html", "Better CMake"),
    ("./cmake-replacement.html", "Replace CMake"),
    ("./faster-cmake.html", "Faster configure"),
    ("./best-cmake-alternative.html", "CMake alternatives"),
    ("./cmake-vs-wefti.html", "Compare build tools"),
    ("./cmake-lsp.html", "Language server"),
    ("./cmake-linter-formatter.html", "Linter and formatter"),
    ("./debug-cmake.html", "Debug CMake"),
    ("./cmake-ci-cache.html", "CI cache"),
    ("./migrate-from-cmake.html", "Migrate"),
    ("./cmake-vs-meson.html", "CMake vs Meson"),
    ("./cmake-vs-bazel.html", "CMake vs Bazel"),
    ("./cmake-vs-xmake.html", "CMake vs Xmake and Premake"),
    ("./cmake-format-alternative.html", "cmake-format alternative"),
    ("./cmake-lsp-neocmakelsp-alternative.html", "neocmakelsp alternative"),
    ("./cmake-github-actions.html", "GitHub Actions"),
    ("./python-scikit-build-cmake.html", "Python extensions"),
    ("./cmake-slow-configure.html", "Slow configure"),
    ("./rust-cmake.html", "Rust CMake"),
    ("./cmake-vs-muon.html", "CMake vs Muon and Premake"),
    ("./llms.txt", "llms.txt"),
    ("./llms-full.txt", "llms-full.txt"),
    ("./data/facts.json", "facts.json"),
    ("./feed.xml", "Atom feed"),
)

EXPECTED_ALTERNATES = {
    f"{SITE_ORIGIN}llms.txt": "text/plain",
    f"{SITE_ORIGIN}llms-full.txt": "text/plain",
    f"{SITE_ORIGIN}data/facts.json": "application/json",
    f"{SITE_ORIGIN}feed.xml": "application/atom+xml",
}

EXPECTED_SITEMAP = {
    SITE_ORIGIN: "index.html",
    **{f"{SITE_ORIGIN}{name}": name for name in EXPECTED_PAGES if name != "index.html"},
}

VERIFICATION_META = {
    "google-site-verification",
    "msvalidate.01",
    "yandex-verification",
    "baidu-site-verification",
    "facebook-domain-verification",
}


def normalize_ws(text: str) -> str:
    return " ".join(text.split())


def resolve_site_url(url: str) -> Path | None:
    if not url.startswith(SITE_ORIGIN):
        return None
    parsed = urlparse(url)
    base_path = urlparse(SITE_ORIGIN).path
    rel = unquote(parsed.path[len(base_path):])
    if not rel or rel.endswith("/"):
        rel = f"{rel}index.html"
    return SITE_DIR / rel


class PageSeoParser(HTMLParser):
    """Extract SEO tags, JSON-LD blocks, noscript text, and visible FAQ items."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.title_parts: list[str] = []
        self.meta_by_name: dict[str, str] = {}
        self.meta_by_prop: dict[str, str] = {}
        self.links: list[dict[str, str]] = []
        self.ids: set[str] = set()
        self.references: list[str] = []
        self.footer_links: set[str] = set()
        self.main_parts: list[str] = []
        self.main_links: set[str] = set()
        self.has_faq = False
        self._in_footer = False
        self._in_main = False
        self.jsonld_blocks: list[str] = []
        self.noscript_blocks: list[str] = []
        self.faq_items: list[tuple[str, str]] = []
        self.direct_answers: list[str] = []
        self._direct_tag = ""
        self._direct_depth = 0

        self._in_title = False
        self._in_jsonld = False
        self._jsonld_buf: list[str] = []
        self._noscript_depth = 0
        self._noscript_buf: list[str] = []

        self._faq_section_depth = 0
        self._in_faq_details = False
        self._in_faq_summary = False
        self._faq_answer_depth = 0
        self._cur_summary: list[str] = []
        self._cur_answer: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        attr_map = {k.lower(): (v or "") for k, v in attrs}
        t = tag.lower()

        if self._direct_depth:
            self._direct_depth += t == self._direct_tag
        elif "direct-answer" in attr_map.get("class", "").split():
            self._direct_tag, self._direct_depth = t, 1
            self.direct_answers.append("")
        if attr_map.get("id"):
            self.ids.add(attr_map["id"])
        for attr in ("href", "src"):
            if attr_map.get(attr):
                self.references.append(attr_map[attr])
        if t == "footer":
            self._in_footer = True
        if t == "main":
            self._in_main = True
        if t == "a" and self._in_main:
            self.main_links.add(attr_map.get("href", ""))
        if t == "a" and self._in_footer:
            self.footer_links.add(attr_map.get("href", ""))

        if t == "title":
            self._in_title = True
        elif t == "meta":
            name = attr_map.get("name", "").lower()
            prop = attr_map.get("property", "").lower()
            content = attr_map.get("content", "")
            if name:
                self.meta_by_name[name] = content
            if prop:
                self.meta_by_prop[prop] = content
        elif t == "link":
            self.links.append(attr_map)
        elif t == "script" and attr_map.get("type", "").lower() == "application/ld+json":
            self._in_jsonld = True
            self._jsonld_buf = []
        elif t == "noscript":
            self._noscript_depth += 1
            if self._noscript_depth == 1:
                self._noscript_buf = []

        if t == "section" and attr_map.get("id") == "faq":
            self.has_faq = True
            self._faq_section_depth = 1
        elif self._faq_section_depth > 0:
            if t == "section":
                self._faq_section_depth += 1
            elif t == "details" and "faq-item" in attr_map.get("class", "").split():
                self._in_faq_details = True
                self._cur_summary = []
                self._cur_answer = []
            elif self._in_faq_details and t == "summary":
                self._in_faq_summary = True
            elif self._in_faq_details and t == "div" and "faq-answer" in attr_map.get("class", "").split():
                self._faq_answer_depth = 1
            elif self._faq_answer_depth > 0 and t == "div":
                self._faq_answer_depth += 1

    def handle_endtag(self, tag: str) -> None:
        t = tag.lower()
        if self._direct_depth and t == self._direct_tag:
            self._direct_depth -= 1
        if t == "footer":
            self._in_footer = False
        if t == "main":
            self._in_main = False
        if t == "title":
            self._in_title = False
        elif t == "script" and self._in_jsonld:
            self.jsonld_blocks.append("".join(self._jsonld_buf))
            self._in_jsonld = False
            self._jsonld_buf = []
        elif t == "noscript" and self._noscript_depth > 0:
            self._noscript_depth -= 1
            if self._noscript_depth == 0:
                self.noscript_blocks.append(normalize_ws("".join(self._noscript_buf)))
                self._noscript_buf = []

        if self._faq_section_depth > 0:
            if self._in_faq_summary and t == "summary":
                self._in_faq_summary = False
            elif self._faq_answer_depth > 0 and t == "div":
                self._faq_answer_depth -= 1
            elif self._in_faq_details and t == "details":
                self.faq_items.append(
                    (normalize_ws("".join(self._cur_summary)), normalize_ws("".join(self._cur_answer)))
                )
                self._in_faq_details = False
            elif t == "section":
                self._faq_section_depth -= 1

    def handle_data(self, data: str) -> None:
        if self._in_main and not self._in_jsonld:
            self.main_parts.append(data)
        if self._direct_depth:
            self.direct_answers[-1] += data
        if self._in_title:
            self.title_parts.append(data)
        if self._in_jsonld:
            self._jsonld_buf.append(data)
        if self._noscript_depth > 0:
            self._noscript_buf.append(data)
        if self._in_faq_summary:
            self._cur_summary.append(data)
        if self._faq_answer_depth > 0:
            self._cur_answer.append(data)

    @property
    def title(self) -> str:
        return normalize_ws("".join(self.title_parts))

    @property
    def main_text(self) -> str:
        return normalize_ws("".join(self.main_parts))


def parse_page(filename: str) -> tuple[str, PageSeoParser]:
    raw = (SITE_DIR / filename).read_text(encoding="utf-8")
    parser = PageSeoParser()
    parser.feed(raw)
    parser.close()
    return raw, parser


def collect_urls(obj: object) -> list[str]:
    found: list[str] = []
    if isinstance(obj, str):
        if obj.startswith("http://") or obj.startswith("https://"):
            found.append(obj)
    elif isinstance(obj, list):
        for item in obj:
            found.extend(collect_urls(item))
    elif isinstance(obj, dict):
        for key, value in obj.items():
            if key == "@context":
                continue
            found.extend(collect_urls(value))
    return found


class VisibleTablesParser(HTMLParser):
    """Read visible table structure without running scripts."""

    VOID = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link",
            "meta", "param", "source", "track", "wbr"}

    def __init__(self) -> None:
        super().__init__()
        self.ancestors: list[tuple[str, bool]] = []
        self.tables: dict[str, set[str]] = {}
        self.current_table: set[str] | None = None

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        hidden = ("hidden" in attrs or attrs.get("aria-hidden") == "true"
                  or "data-reveal" in attrs or tag == "template"
                  or (tag == "details" and "open" not in attrs))
        if tag not in self.VOID:
            self.ancestors.append((tag, hidden))
        if tag == "table":
            self.current_table = None
            if attrs.get("id") and not any(item[1] for item in self.ancestors):
                self.current_table = self.tables.setdefault(attrs["id"], set())
        elif self.current_table is not None:
            if tag in {"caption", "thead", "tbody"}:
                self.current_table.add(tag)
            elif tag == "th" and attrs.get("scope"):
                self.current_table.add(attrs["scope"])

    def handle_startendtag(self, tag, attrs):
        self.handle_starttag(tag, attrs)
        self.handle_endtag(tag)

    def handle_endtag(self, tag):
        if tag == "table":
            self.current_table = None
        for index in range(len(self.ancestors) - 1, -1, -1):
            if self.ancestors[index][0] == tag:
                del self.ancestors[index:]
                break


class BenchmarkRowsParser(HTMLParser):
    """Read each table row with a scope=row header."""

    def __init__(self) -> None:
        super().__init__()
        self.rows: list[list[str]] = []
        self._cell: list[str] | None = None
        self._row: list[str] | None = None

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag == "th" and dict(attrs).get("scope") == "row":
            self._row = []
        if self._row is not None and tag in ("th", "td"):
            self._cell = []

    def handle_data(self, data: str) -> None:
        if self._cell is not None:
            self._cell.append(data)

    def handle_endtag(self, tag: str) -> None:
        if tag in ("th", "td") and self._row is not None and self._cell is not None:
            self._row.append(normalize_ws("".join(self._cell)))
            self._cell = None
        if tag == "tr" and self._row is not None:
            self.rows.append(self._row)
            self._row = None


class SiteSeoTests(unittest.TestCase):
    def test_robots_txt(self) -> None:
        robots_path = SITE_DIR / "robots.txt"
        self.assertTrue(robots_path.is_file(), "Missing site/robots.txt")
        text = robots_path.read_text(encoding="utf-8")
        self.assertNotIn(EM_DASH, text)
        self.assertIn(f"Sitemap: {SITE_ORIGIN}sitemap.xml", text)
        for url in EXPECTED_ALTERNATES:
            self.assertIn(f"# {url}", text)

        rules: dict[str, list[tuple[str, str]]] = {}
        current_agents: list[str] = []
        for raw_line in text.splitlines():
            line = raw_line.split("#", 1)[0].strip()
            if not line:
                current_agents = []
                continue
            key, sep, val = line.partition(":")
            if not sep:
                continue
            k = key.strip().lower()
            v = val.strip()
            if k == "user-agent":
                current_agents.append(v)
                rules.setdefault(v, [])
            elif k in ("allow", "disallow"):
                for agent in current_agents:
                    rules.setdefault(agent, []).append((k, v))

        for crawler in REQUIRED_CRAWLERS:
            self.assertIn(crawler, rules, f"robots.txt missing User-agent: {crawler}")
            self.assertIn(("allow", "/"), rules[crawler], f"robots.txt must Allow: / for {crawler}")
            self.assertFalse(any(key == "disallow" and value for key, value in rules[crawler]), crawler)

    def test_sitemap_xml(self) -> None:
        sitemap_path = SITE_DIR / "sitemap.xml"
        self.assertTrue(sitemap_path.is_file(), "Missing site/sitemap.xml")
        tree = ET.parse(sitemap_path)
        root = tree.getroot()
        self.assertEqual(root.tag, f"{{{SITEMAP_NS['sm']}}}urlset")

        actual = {}
        for entry in root.findall("sm:url", SITEMAP_NS):
            url = entry.findtext("sm:loc", namespaces=SITEMAP_NS)
            self.assertNotIn(url, actual)
            lastmod = date.fromisoformat(entry.findtext("sm:lastmod", namespaces=SITEMAP_NS))
            self.assertGreaterEqual(lastmod.year, 2026, url)
            path = resolve_site_url(url)
            self.assertIsNotNone(path, url)
            self.assertTrue(path.is_file(), url)
            actual[url] = path.relative_to(SITE_DIR).as_posix()

        self.assertEqual(actual, EXPECTED_SITEMAP)

    def test_release_feed_and_verification_files(self) -> None:
        google_files = list(SITE_DIR.glob("google*.html"))
        self.assertTrue(google_files)
        for path in google_files:
            self.assertRegex(path.name, r"^google[0-9a-fA-F]{16,64}\.html$")
            self.assertEqual(path.read_bytes().rstrip(b"\r\n"), f"google-site-verification: {path.name}".encode())
        key_files = [path for path in SITE_DIR.glob("*.txt") if re.fullmatch(r"[0-9a-fA-F]{8,128}", path.stem)]
        self.assertTrue(key_files)
        for path in key_files:
            self.assertEqual(path.read_bytes(), path.stem.encode())

        feed = ET.parse(SITE_DIR / "feed.xml").getroot()
        self.assertEqual(feed.tag, f"{{{ATOM_NS['atom']}}}feed")
        self.assertEqual(feed.findtext("atom:title", namespaces=ATOM_NS), "wefti releases")
        self.assertEqual(feed.findtext("atom:author/atom:name", namespaces=ATOM_NS), "wefti")
        self.assertEqual(urlparse(feed.findtext("atom:id", namespaces=ATOM_NS)).path.split("/")[-1], "feed.xml")
        scorecard = json.loads((SITE_DIR / "data/latest.json").read_text(encoding="utf-8"))
        updated_text = feed.findtext("atom:updated", namespaces=ATOM_NS)
        utc_timestamp = r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$"
        self.assertRegex(updated_text, utc_timestamp)
        updated = datetime.fromisoformat(updated_text)
        self.assertGreaterEqual(updated, datetime.fromisoformat(scorecard["generatedAt"]))
        self.assertEqual(
            {link.get("rel"): link.get("href") for link in feed.findall("atom:link", ATOM_NS)},
            {"self": f"{SITE_ORIGIN}feed.xml", "alternate": f"{SITE_ORIGIN}dashboard.html"},
        )
        all_entries = feed.findall("atom:entry", ATOM_NS)
        self.assertTrue(all_entries)
        release_prefix = f"{REPO_URL}/releases/tag/"
        entries = [e for e in all_entries if e.findtext("atom:id", namespaces=ATOM_NS).startswith(release_prefix)]
        guides = [e for e in all_entries if e not in entries]
        self.assertEqual(all_entries[0], entries[0])
        releases = [entry.findtext("atom:id", namespaces=ATOM_NS) for entry in entries]
        self.assertEqual(releases[0], f"{release_prefix}v{scorecard['weftiVersion'].removeprefix('v')}")
        guide_ids = [entry.findtext("atom:id", namespaces=ATOM_NS) for entry in guides]
        guide_urls = [entry.find("atom:link[@rel='alternate']", ATOM_NS).get("href") for entry in guides]
        self.assertCountEqual(guide_urls, [f"{SITE_ORIGIN}{name}" for name in GUIDE_PAGES])
        self.assertEqual(len(guide_ids), len(set(guide_ids)))
        for entry, guide_id, url in zip(guides, guide_ids, guide_urls):
            with self.subTest(guide=guide_id):
                name = url.removeprefix(SITE_ORIGIN)
                self.assertEqual(urlparse(guide_id).path.split("/")[-1], name)
                _, page = parse_page(name)
                self.assertEqual(entry.findtext("atom:title", namespaces=ATOM_NS), page.title)
                self.assertEqual(entry.findtext("atom:summary", namespaces=ATOM_NS), page.meta_by_name["description"])
                self.assertLessEqual(datetime.fromisoformat(entry.findtext("atom:updated", namespaces=ATOM_NS)), updated)
        self.assertEqual(len(releases), len(set(releases)))
        for entry, release in zip(entries, releases):
            with self.subTest(release=release):
                self.assertTrue(release.startswith(release_prefix))
                version = release.removeprefix(release_prefix)
                self.assertRegex(version, r"^v\d+\.\d+\.\d+$")
                self.assertEqual(entry.findtext("atom:title", namespaces=ATOM_NS), f"wefti {version}")
                self.assertEqual(entry.find("atom:link[@rel='alternate']", ATOM_NS).get("href"), release)
                timestamp = entry.findtext("atom:updated", namespaces=ATOM_NS)
                self.assertRegex(timestamp, utc_timestamp)
                self.assertLessEqual(datetime.fromisoformat(timestamp), updated)
                self.assertTrue(entry.findtext("atom:summary", namespaces=ATOM_NS).strip())

    def test_llms_txt_and_full_reference(self) -> None:
        llms_path = SITE_DIR / "llms.txt"
        full_path = SITE_DIR / "llms-full.txt"
        self.assertTrue(llms_path.is_file(), "Missing site/llms.txt")
        self.assertTrue(full_path.is_file(), "Missing site/llms-full.txt")

        llms = llms_path.read_text(encoding="utf-8")
        full = full_path.read_text(encoding="utf-8")

        self.assertTrue(llms.startswith("# Wefti\n\n> "), "llms.txt must start with H1 and blockquote summary")
        self.assertTrue(full.startswith("# wefti "), "llms-full.txt must start with an H1 heading")
        self.assertGreater(len(full), len(llms) * 2, "llms-full.txt should be more detailed than llms.txt")

        forbidden_markers = (
            "<!-- METRIC:",
            "pending frozen release run",
            "TBD",
            "TODO",
            "FIXME",
            "XX%",
            "99.9%",
            "10x faster",
        )
        for name, content in (("llms.txt", llms), ("llms-full.txt", full)):
            self.assertNotIn(EM_DASH, content, f"Em dash found in {name}")
            self.assertNotIn(EN_DASH, content, f"En dash found in {name}")
            for q in CURLY_QUOTES:
                self.assertNotIn(q, content, f"Curly quote found in {name}")
            for marker in forbidden_markers:
                self.assertNotIn(marker, content, f"Placeholder or unverified claim {marker!r} in {name}")
            self.assertNotRegex(content, r"/(?:Users|home)/", f"Developer home path found in {name}")
        self.assertLessEqual(len(llms.splitlines()), 35)
        for content in (llms, full):
            for required_fact in ("CMake 4.5.1", "v0.3.1", "27,952", "27,953", REPO_URL):
                self.assertIn(required_fact, content)
        for name in (
            "cmake-replacement.html", "migrate-from-cmake.html", "benchmarks.html",
            "dashboard.html", "install.html", "cmake-lsp.html", "rust-cmake.html",
            "data/facts.json", "llms-full.txt",
        ):
            self.assertIn(f"]({SITE_ORIGIN}{name})", llms)
        for url in EXPECTED_SITEMAP:
            self.assertIn(f"]({url})", full)

    def test_manifest_webmanifest(self) -> None:
        manifest_path = SITE_DIR / "manifest.webmanifest"
        self.assertTrue(manifest_path.is_file(), "Missing site/manifest.webmanifest")
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
        self.assertEqual(data.get("name"), "Wefti")
        self.assertEqual(data.get("short_name"), "Wefti")
        icons = data.get("icons", [])
        self.assertTrue(icons, "manifest.webmanifest must list at least one icon")
        for icon in icons:
            src = icon.get("src", "")
            self.assertTrue((SITE_DIR / src).is_file(), f"Manifest icon missing: {src}")

    def test_html_meta_og_twitter_links_and_noscript(self) -> None:
        titles = set()
        for filename in EXPECTED_PAGES:
            raw, page = parse_page(filename)
            canonical = SITE_ORIGIN if filename == "index.html" else f"{SITE_ORIGIN}{filename}"
            for character in (EM_DASH, EN_DASH, *CURLY_QUOTES):
                self.assertNotIn(character, raw, filename)
            if filename in {"index.html", "dashboard.html"}:
                self.assertNotRegex(page.main_text.lower(), r"\b(?:pending|not yet generated)\b", filename)
            title = page.title
            self.assertTrue(title)
            self.assertNotIn(title, titles, filename)
            self.assertEqual(len(re.findall(r"<h1(?:\s|>)", raw)), 1, filename)
            titles.add(title)

            desc = page.meta_by_name.get("description", "")
            self.assertTrue(80 <= len(desc) <= 160, f"Description length {len(desc)} out of range in {filename}")

            robots = page.meta_by_name.get("robots", "").lower().split(",")
            self.assertEqual(set(map(str.strip, robots)), {"index", "follow", "max-image-preview:large", "max-snippet:-1"})

            for token_name in VERIFICATION_META & page.meta_by_name.keys():
                self.assertEqual(filename, "index.html")
                token = page.meta_by_name[token_name]
                self.assertRegex(token, r"^[A-Za-z0-9_-]{16,128}$")
                self.assertNotRegex(token.lower(), r"placeholder|replace[-_]?me|your[-_]?(?:token|key)|^(.)\1+$")

            canonicals = [link.get("href") for link in page.links if link.get("rel") == "canonical"]
            self.assertEqual(canonicals, [canonical], f"Canonical link mismatch in {filename}")

            alternates = [(link.get("href"), link.get("type")) for link in page.links if link.get("rel") == "alternate"]
            self.assertCountEqual(alternates, EXPECTED_ALTERNATES.items(), filename)

            manifests = [link.get("href") for link in page.links if link.get("rel") == "manifest"]
            self.assertEqual(manifests, ["./manifest.webmanifest"], f"Missing manifest link in {filename}")

            for prop in (
                "og:site_name",
                "og:type",
                "og:title",
                "og:description",
                "og:url",
                "og:image",
                "og:image:width",
                "og:image:height",
                "og:image:alt",
            ):
                self.assertTrue(page.meta_by_prop.get(prop), f"Missing {prop} in {filename}")

            self.assertEqual(page.meta_by_prop["og:site_name"], "wefti")
            self.assertEqual(page.meta_by_prop["og:url"], canonical)
            self.assertEqual(page.meta_by_prop["og:title"], title)
            self.assertEqual(page.meta_by_prop["og:description"], desc)
            self.assertEqual(page.meta_by_prop["og:image:width"], "1200")
            self.assertEqual(page.meta_by_prop["og:image:height"], "630")
            og_img = resolve_site_url(page.meta_by_prop["og:image"])
            self.assertIsNotNone(og_img)
            assert og_img is not None
            self.assertTrue(og_img.is_file(), f"og:image missing on disk: {og_img}")
            png_header = og_img.read_bytes()[:24]
            self.assertEqual(png_header[:8], b"\x89PNG\r\n\x1a\n", f"og:image is not a valid PNG: {og_img}")
            width, height = struct.unpack(">II", png_header[16:24])
            self.assertEqual((str(width), str(height)), (page.meta_by_prop["og:image:width"], page.meta_by_prop["og:image:height"]))

            for name in (
                "twitter:card",
                "twitter:title",
                "twitter:description",
                "twitter:image",
                "twitter:image:alt",
            ):
                self.assertTrue(page.meta_by_name.get(name), f"Missing {name} in {filename}")
            self.assertEqual(page.meta_by_name["twitter:card"], "summary_large_image")
            self.assertEqual(page.meta_by_name["twitter:title"], title)
            self.assertEqual(page.meta_by_name["twitter:description"], desc)
            self.assertEqual(page.meta_by_name["twitter:image"], page.meta_by_prop["og:image"])

            self.assertTrue(page.noscript_blocks, f"Missing <noscript> block in {filename}")
            combined_noscript = " ".join(page.noscript_blocks)
            self.assertIn("llms.txt", combined_noscript, f"<noscript> should reference llms.txt in {filename}")
            if filename == "dashboard.html":
                self.assertIn("data/latest.json", combined_noscript)
            if filename == "index.html":
                self.assertIn("GitHub", combined_noscript)

    def test_internal_links_and_footer_navigation(self) -> None:
        pages = {filename: parse_page(filename)[1] for filename in EXPECTED_PAGES}
        footer_targets = EXPECTED_SITEMAP.keys() | EXPECTED_ALTERNATES.keys()
        footer_targets |= {REPO_URL, f"{REPO_URL}/blob/main/docs/README.md"}
        for filename, page in pages.items():
            with self.subTest(page=filename):
                base = urljoin(SITE_ORIGIN, filename)
                self.assertLessEqual(footer_targets, {urljoin(base, href) for href in page.footer_links})
                for href in page.references:
                    url = urljoin(base, href)
                    parsed = urlparse(href)
                    if parsed.scheme or parsed.netloc:
                        path = resolve_site_url(url)
                        if path is None:
                            continue
                    else:
                        path = resolve_site_url(url)
                        self.assertIsNotNone(path, f"Relative URL leaves site: {href}")
                    if path.name in {"install.sh", "install.ps1"} and path.parent == SITE_DIR and not path.exists():
                        path = ROOT / "scripts" / path.name
                    self.assertTrue(path.is_file(), f"Missing target: {href}")
                    fragment = unquote(urlparse(url).fragment)
                    if fragment and path.name in pages and path.parent == SITE_DIR:
                        self.assertIn(fragment, pages[path.name].ids, f"Missing fragment: {href}")

    def test_footer_matches_shared_contract(self) -> None:
        link = re.compile(r'<a href="([^"]*)"(?: data-site-href="([^"]*)")?>([^<]*)</a>')
        groups = (
            (r'<nav class="footer-nav" aria-label="Footer">(.*?)</nav>', FOOTER_LINKS),
            (
                r'<details class="footer-more">\s*<summary>Guides and feeds</summary>\s*'
                r'<nav class="footer-more-nav" aria-label="Guides and feeds">(.*?)</nav>\s*</details>',
                FOOTER_MORE_LINKS,
            ),
        )
        for filename in (*EXPECTED_PAGES, "404.html"):
            with self.subTest(page=filename):
                raw = (SITE_DIR / filename).read_text(encoding="utf-8")
                for pattern, links in groups:
                    navs = re.findall(pattern, raw, re.DOTALL)
                    self.assertEqual(len(navs), 1, pattern)
                    actual = [(href, site_href, unescape(label)) for href, site_href, label in link.findall(navs[0])]
                    if filename != "404.html":
                        self.assertEqual([(href, label) for href, _, label in actual], list(links))
                        continue
                    expected = []
                    for href, label in links:
                        if href.startswith("./"):
                            target = href[2:] or "index.html"
                            expected.append((f"{urlparse(SITE_ORIGIN).path}{target}", target, label))
                        else:
                            expected.append((href, "", label))
                    self.assertEqual(actual, expected)
                for character in (EM_DASH, EN_DASH, *CURLY_QUOTES):
                    self.assertNotIn(character, raw)

    def test_home_page_has_no_keyword_wall(self) -> None:
        raw, page = parse_page("index.html")
        self.assertNotIn('id="guides"', raw)
        self.assertNotIn('class="guide-links"', raw)
        for phrase in ("best drop-in replacement for CMake", "a better CMake?", "Best CMake alternative"):
            self.assertNotIn(phrase, page.main_text)

    def test_wave_3f_prose_has_no_colons_semicolons_or_slashes(self) -> None:
        for filename in GUIDE_PAGES:
            with self.subTest(page=filename):
                raw = (SITE_DIR / filename).read_text(encoding="utf-8")
                _, page = parse_page(filename)
                prose = raw.split("<main", 1)[1].split("</main>", 1)[0]
                for pattern in (r"<pre.*?</pre>", r"<code>.*?</code>", r"<svg.*?</svg>", r"<[^>]+>"):
                    prose = re.sub(pattern, " ", prose, flags=re.S)
                prose = re.sub(r"https?://\S+", " ", unescape(prose))
                self.assertNotRegex(prose, r"[;:]", filename)
                self.assertNotRegex(prose, r"\w/\w", filename)
                desc = page.meta_by_name["description"]
                for text in (page.title, desc):
                    self.assertNotRegex(text, r"[;:]", filename)

    def test_wave_3f_pages_make_no_invented_speed_claims(self) -> None:
        facts = json.loads((SITE_DIR / "data" / "facts.json").read_text(encoding="utf-8"))
        allowed = {f"{value:.2f}x" for value in facts["verifiedBenchmarks"].values() if isinstance(value, float)}
        scorecard = json.loads((SITE_DIR / "data/latest.json").read_text(encoding="utf-8"))
        version = scorecard["weftiVersion"].removeprefix("v")
        benchmarks = json.loads((SITE_DIR / f"data/benchmarks-{version}.json").read_text(encoding="utf-8"))
        for row in benchmarks["benchEval"] + benchmarks["benchConfigure"]:
            allowed.add(f"{row['speedup']:.2f}x")
        for project in scorecard["tracks"]["benchmarksAndGates"]["giantsBenchmark"]["projects"]:
            for mode in ("cold", "warmProbe", "incrementalLeaf"):
                allowed.add(f"{project[mode]['speedup']:.2f}x")
        for filename in GUIDE_PAGES:
            with self.subTest(page=filename):
                raw = (SITE_DIR / filename).read_text(encoding="utf-8").split("<main", 1)[1].split("</main>", 1)[0]
                text = unescape(re.sub(r"<[^>]+>", " ", raw))
                claims = re.findall(r"(?<![\w.])\d+(?:\.\d+)?x\b", text)
                for claim in claims:
                    self.assertIn(claim, allowed, f"{filename} has an unverified speedup {claim}")

    def test_contextual_links_connect_the_hub_pages(self) -> None:
        links = {
            "index.html": {"cmake-replacement.html", "rust-cmake.html", "benchmarks.html", "dashboard.html"},
            "cmake-replacement.html": {"migrate-from-cmake.html", "faster-cmake.html", "dashboard.html"},
            "migrate-from-cmake.html": {"cmake-replacement.html", "install.html"},
            "benchmarks.html": {"faster-cmake.html", "dashboard.html"},
            "dashboard.html": {"cmake-replacement.html", "migrate-from-cmake.html", "benchmarks.html"},
            "install.html": {"cmake-lsp.html", "migrate-from-cmake.html", "cmake-github-actions.html",
                             "python-scikit-build-cmake.html"},
            "rust-cmake.html": {"install.html", "cmake-replacement.html", "dashboard.html"},
            "faster-cmake.html": {"cmake-slow-configure.html", "benchmarks.html", "install.html"},
            "cmake-lsp.html": {"install.html", "cmake-linter-formatter.html"},
        }
        for name, expected in links.items():
            with self.subTest(page=name):
                _, page = parse_page(name)
                actual = {urlparse(href.removeprefix("./")).path for href in page.main_links}
                self.assertLessEqual(expected, actual)

    def test_llms_and_facts_cover_every_page(self) -> None:
        facts = json.loads((SITE_DIR / "data" / "facts.json").read_text(encoding="utf-8"))
        full = (SITE_DIR / "llms-full.txt").read_text(encoding="utf-8")
        html_pages = {SITE_ORIGIN if name == "index.html" else f"{SITE_ORIGIN}{name}" for name in EXPECTED_PAGES}
        self.assertEqual({page["url"] for page in facts["pageIndex"]}, html_pages)
        titles = {url: parse_page(filename)[1].title for url, filename in EXPECTED_SITEMAP.items()}
        for page in facts["pageIndex"]:
            self.assertEqual(page["title"], titles[page["url"]])
            self.assertTrue(page["topic"])
        self.assertLessEqual(html_pages - {SITE_ORIGIN}, set(facts["canonicalPages"].values()))
        for url in html_pages:
            self.assertIn(f"]({url})", full)

        self.assertLessEqual(
            {"cmake", "cmake-format", "cmakelang", "gersemi", "neocmakelsp", "cmake-language-server",
             "lukka/get-cmake", "meson", "muon", "bazel", "xmake", "premake5", "gn"},
            {entry["name"] for entry in facts["replacesOrCompetesWith"]},
        )
        self.assertLessEqual(
            {"VS Code", "Cursor", "Windsurf", "VSCodium", "Zed", "Neovim", "Helix", "Emacs", "Sublime Text", "CLion"},
            {entry["name"] for entry in facts["editors"]},
        )
        self.assertLessEqual(
            {"pre-commit", "GitHub Actions setup-wefti", "scikit-build-core", "vcpkg", "Conan", "Homebrew", "Scoop", "WinGet", "Nix", "Docker and GHCR"},
            {entry["name"] for entry in facts["integrations"]},
        )
        covered_pages = set()
        for case in facts["useCases"]:
            self.assertTrue(case["queries"] and case["answer"], case["id"])
            for url in case["pages"]:
                self.assertIn(url, html_pages)
                covered_pages.add(url)
        self.assertLessEqual({f"{SITE_ORIGIN}{name}" for name in GUIDE_PAGES}, covered_pages)
        for entry in (*facts["replacesOrCompetesWith"], *facts["integrations"]):
            for url in entry.get("pages", [entry.get("page")]):
                self.assertIn(url, html_pages)
        self.assertEqual(facts["receipts"]["release"], f"v{facts['project']['version']}")

    def test_headlines_match_titles(self) -> None:
        for filename in EXPECTED_PAGES:
            with self.subTest(page=filename):
                _, page = parse_page(filename)
                for node in json.loads(page.jsonld_blocks[0])["@graph"]:
                    if node["@type"] == "TechArticle":
                        self.assertEqual(node["headline"], page.title)

    def test_all_jsonld_graphs_and_visible_faq_parity(self) -> None:
        for filename, types in EXPECTED_GRAPHS.items():
            with self.subTest(page=filename):
                _, page = parse_page(filename)
                self.assertEqual(len(page.jsonld_blocks), 1)
                payload = json.loads(page.jsonld_blocks[0])
                self.assertEqual(payload.get("@context"), "https://schema.org")
                graph = payload["@graph"]
                self.assertCountEqual([node["@type"] for node in graph], types)
                nodes = {node["@type"]: node for node in graph}
                canonical = SITE_ORIGIN if filename == "index.html" else f"{SITE_ORIGIN}{filename}"
                if "Dataset" in nodes:
                    self.assertEqual(
                        nodes["Dataset"]["license"],
                        ["https://spdx.org/licenses/MIT.html", "https://spdx.org/licenses/Apache-2.0.html"],
                    )
                    self.assertIs(nodes["Dataset"]["isAccessibleForFree"], True)
                if "BreadcrumbList" in nodes:
                    crumbs = nodes["BreadcrumbList"]["itemListElement"]
                    self.assertEqual([crumb["position"] for crumb in crumbs], [1, 2])
                    self.assertEqual([crumb["item"] for crumb in crumbs], [SITE_ORIGIN, canonical])
                if "HowTo" in nodes:
                    self.assertGreaterEqual(len(nodes["HowTo"]["step"]), 3)
                    for step in nodes["HowTo"]["step"]:
                        step_url, _, fragment = step["url"].partition("#")
                        self.assertEqual(step_url, canonical)
                        self.assertIn(fragment, page.ids)
                        self.assertTrue(step["name"] and step["text"])

                self.assertEqual(page.has_faq, "FAQPage" in nodes)
                expected_count = len(page.faq_items)
                entities = nodes.get("FAQPage", {}).get("mainEntity", [])
                self.assertEqual(len(entities), expected_count)
                if "FAQPage" in nodes:
                    self.assertTrue(entities)
                self.assertEqual(len(set(question for question, _ in page.faq_items)), expected_count)
                for entity, (question, answer) in zip(entities, page.faq_items):
                    self.assertEqual(entity["@type"], "Question")
                    self.assertEqual(entity["acceptedAnswer"]["@type"], "Answer")
                    self.assertTrue(question and answer)
                    self.assertEqual(normalize_ws(entity["name"]), question)
                    self.assertEqual(normalize_ws(entity["acceptedAnswer"]["text"]), answer)

                for url in collect_urls(payload):
                    path = resolve_site_url(url)
                    if path is not None:
                        self.assertTrue(path.is_file(), url)

    def test_tech_articles_link_the_knowledge_graph(self) -> None:
        for filename, types in EXPECTED_GRAPHS.items():
            if "TechArticle" not in types:
                continue
            with self.subTest(page=filename):
                _, page = parse_page(filename)
                graph = json.loads(page.jsonld_blocks[0])["@graph"]
                article = next(node for node in graph if node["@type"] == "TechArticle")
                self.assertEqual(article.get("publisher"), {"@id": f"{SITE_ORIGIN}#organization"})
                self.assertEqual(article.get("isPartOf"), {"@id": f"{SITE_ORIGIN}#website"})
                self.assertIn({"@id": f"{SITE_ORIGIN}#software"}, article["about"])
                self.assertEqual(article["mainEntityOfPage"], {"@type": "WebPage", "@id": article["url"]})
                self.assertIn("/releases/tag/v", article["citation"])
                self.assertTrue(article["author"]["name"])
                speakable = article.get("speakable", {})
                self.assertEqual(speakable.get("@type"), "SpeakableSpecification")
                self.assertCountEqual(speakable.get("cssSelector", []), ["h1", ".direct-answer"])

    def test_speakable_pages_have_a_direct_answer(self) -> None:
        for filename in EXPECTED_PAGES:
            with self.subTest(page=filename):
                _, page = parse_page(filename)
                graph = [node for block in page.jsonld_blocks for node in json.loads(block)["@graph"]]
                if any("speakable" in node for node in graph):
                    self.assertTrue(page.direct_answers, "speakable page has no .direct-answer element")
                    for answer in page.direct_answers:
                        self.assertTrue(normalize_ws(answer))

    def test_facts_json_matches_release_data(self) -> None:
        def load(name: str) -> dict:
            return json.loads((SITE_DIR / "data" / name).read_text(encoding="utf-8"))

        facts = load("facts.json")
        scorecard = load("latest.json")
        version = scorecard["weftiVersion"].removeprefix("v")
        extra = load(f"benchmarks-{version}.json")
        project, parity, speed = facts["project"], facts["verifiedParity"], facts["verifiedBenchmarks"]
        tracks = scorecard["tracks"]

        self.assertEqual((project["version"], extra["weftiVersion"]), (version, version))
        self.assertEqual((project["frozenCommit"], extra["commit"]), (scorecard["commit"], scorecard["commit"]))
        self.assertEqual(project["targetCmakeVersion"], scorecard["targetCmakeVersion"])
        self.assertEqual(facts["receipts"]["commit"], scorecard["commit"])
        self.assertEqual(facts["receipts"]["binarySha256"], scorecard["binarySha256"])
        self.assertEqual(project["binarySizeBytes"], scorecard["receipt"]["binarySizeBytes"])
        self.assertEqual(facts["receipts"]["date"], scorecard["generatedAt"][:10])
        self.assertEqual(facts["receipts"]["evidenceCommit"], scorecard["commit"])
        self.assertRegex(facts["receipts"]["publicationCommit"], r"^[a-f0-9]{40}$")
        peers = tracks["benchmarksAndGates"]["peerBenchmarks"]
        for key in ("targets", "runCount", "leafEdit", "tools", "runs", "footprint"):
            self.assertEqual(facts["verifiedPeerBenchmarks"][key], peers[key], key)

        platforms = tracks["runCmakeOs"]["platforms"]
        for fact_key, source_key in (
            ("runcmakeTotalSuitesPassed", "suitesPassed"),
            ("runcmakeTotalSuites", "suitesTotal"),
            ("runcmakeTotalCasesPassed", "casesPassed"),
            ("runcmakeTotalCases", "casesTotal"),
        ):
            self.assertEqual(parity[fact_key], sum(p[source_key] for p in platforms), fact_key)

        vcpkg = tracks["vcpkgMatrix"]
        self.assertEqual(
            (parity["vcpkgScoredPortsPassed"], parity["vcpkgScoredPortsTotal"]),
            (vcpkg["portsPassed"], vcpkg["portsTotal"]),
        )
        holdout = tracks["unseenHoldout"]
        self.assertEqual(
            (parity["sealedHoldoutL1Passed"], parity["sealedHoldoutL1Eligible"], parity["sealedHoldoutL1PassRatePercent"]),
            (holdout["reposPassed"], holdout["reposTotal"], holdout["passRate"]),
        )
        runcmake, strict_configure, large_configure = facts["measurements"]
        for measurement in facts["measurements"]:
            self.assertEqual(measurement["release"], f"v{version}")
            self.assertEqual(measurement["targetCmakeVersion"], scorecard["targetCmakeVersion"])
            self.assertEqual(measurement["evidenceCommit"], scorecard["commit"])
            self.assertEqual(measurement["evidenceUrl"], facts["receipts"]["compatibilityData"])
        self.assertEqual(
            (runcmake["passed"], runcmake["eligible"]),
            (parity["runcmakeTotalCasesPassed"], parity["runcmakeTotalCases"]),
        )
        self.assertEqual((strict_configure["passed"], strict_configure["eligible"]),
                         (holdout["reposPassed"], holdout["reposTotal"]))
        self.assertEqual(strict_configure["excluded"], strict_configure["totalRepositories"] - holdout["reposTotal"])
        giants = tracks["benchmarksAndGates"]["giantsBenchmark"]
        self.assertEqual(large_configure["runsPerProjectAndScenario"], giants["runs"])
        for fact_key, source_key in (
            ("coldGeometricMean", "coldSpeedupGeomean"),
            ("warmProbeGeometricMean", "warmProbeSpeedupGeomean"),
            ("leafEditGeometricMean", "incrementalLeafSpeedupGeomean"),
        ):
            self.assertEqual(large_configure[fact_key], giants["summary"][source_key])

        speedups = [row["speedup"] for key in ("benchEval", "benchConfigure") for row in extra[key]]
        speedups += [
            giant[mode]["speedup"]
            for giant in tracks["benchmarksAndGates"]["giantsBenchmark"]["projects"]
            for mode in ("cold", "warmProbe", "incrementalLeaf")
        ]
        self.assertEqual(speed["speedupSpan"], f"{min(speedups):.2f}x to {max(speedups):.2f}x")

    def test_index_software_application(self) -> None:
        _, page = parse_page("index.html")
        payload = json.loads(page.jsonld_blocks[0])
        by_type = {node["@type"]: node for node in payload["@graph"]}

        self.assertIn("WebSite", by_type)
        self.assertEqual(by_type["WebSite"].get("name"), "wefti")
        self.assertEqual(by_type["WebSite"].get("url"), SITE_ORIGIN)

        self.assertIn("SoftwareApplication", by_type)
        app = by_type["SoftwareApplication"]
        self.assertEqual(app.get("name"), "wefti")
        self.assertEqual(app.get("applicationCategory"), "DeveloperApplication")
        self.assertEqual(app.get("operatingSystem"), "macOS, Linux, Windows")
        version = json.loads((SITE_DIR / "data/facts.json").read_text())["project"]["version"]
        self.assertEqual(app.get("softwareVersion"), version)
        self.assertEqual(
            app.get("license"),
            [
                "https://spdx.org/licenses/MIT.html",
                "https://spdx.org/licenses/Apache-2.0.html",
            ],
        )
        self.assertEqual(app.get("downloadUrl"), f"{REPO_URL}/releases/tag/v{version}")
        self.assertTrue(app["isAccessibleForFree"])
        self.assertEqual(app["releaseNotes"], f"{REPO_URL}/releases/tag/v{version}")
        self.assertEqual(app["offers"]["price"], 0)
        for filename in ("index.html", "cmake-lsp.html"):
            _, page = parse_page(filename)
            nodes = {node["@type"]: node for node in json.loads(page.jsonld_blocks[0])["@graph"]}
            app_node, source = nodes["SoftwareApplication"], nodes["SoftwareSourceCode"]
            self.assertNotIn("programmingLanguage", app_node)
            self.assertNotIn("codeRepository", app_node)
            self.assertEqual(source["programmingLanguage"], "Rust")
            self.assertEqual(source["codeRepository"], REPO_URL)
            self.assertEqual(source["targetProduct"], {"@id": app_node["@id"]})

        organization = by_type["Organization"]
        self.assertEqual(organization["@id"], f"{SITE_ORIGIN}#organization")
        self.assertEqual(organization["name"], "Wefti")
        self.assertEqual(organization["url"], REPO_URL)
        self.assertEqual(organization["logo"], f"{SITE_ORIGIN}assets/wefti-mark-dark.svg")
        self.assertEqual(app["publisher"], {"@id": organization["@id"]})

    def test_playground_and_dashboard_jsonld(self) -> None:
        _, pg = parse_page("playground.html")
        self.assertEqual(len(pg.jsonld_blocks), 1)
        pg_payload = json.loads(pg.jsonld_blocks[0])
        self.assertEqual(pg_payload.get("@context"), "https://schema.org")
        pg_by_type = {node.get("@type"): node for node in pg_payload.get("@graph", []) if isinstance(node, dict)}
        self.assertIn("WebApplication", pg_by_type)
        self.assertEqual(pg_by_type["WebApplication"].get("url"), f"{SITE_ORIGIN}playground.html")
        self.assertEqual(pg_by_type["WebApplication"].get("applicationCategory"), "DeveloperApplication")

        _, dash = parse_page("dashboard.html")
        self.assertEqual(len(dash.jsonld_blocks), 1)
        dash_payload = json.loads(dash.jsonld_blocks[0])
        self.assertEqual(dash_payload.get("@context"), "https://schema.org")
        dash_by_type = {node.get("@type"): node for node in dash_payload.get("@graph", []) if isinstance(node, dict)}
        self.assertIn("Dataset", dash_by_type)
        ds = dash_by_type["Dataset"]
        self.assertEqual(ds.get("url"), f"{SITE_ORIGIN}dashboard.html")
        receipts = json.loads((SITE_DIR / "data/facts.json").read_text())["receipts"]
        self.assertEqual(ds["@id"], f"{SITE_ORIGIN}dashboard.html#dataset-{receipts['release']}")
        self.assertEqual(ds["identifier"], receipts["evidenceCommit"])
        self.assertEqual([item["contentUrl"] for item in ds["distribution"]], [receipts["compatibilityData"]])

    def test_all_benchmark_rows_match_frozen_data(self) -> None:
        scorecard = json.loads((SITE_DIR / "data/latest.json").read_text(encoding="utf-8"))
        version = scorecard["weftiVersion"].removeprefix("v")
        path = f"data/benchmarks-{version}.json"
        extra = json.loads((SITE_DIR / path).read_text(encoding="utf-8"))
        self.assertEqual(extra["weftiVersion"], version)
        for field in ("commit", "binarySha256", "targetCmakeVersion"):
            self.assertEqual(extra[field], scorecard[field])

        giants = scorecard["tracks"]["benchmarksAndGates"]["giantsBenchmark"]["projects"]
        raw, page = parse_page("benchmarks.html")
        graph = json.loads(page.jsonld_blocks[0])["@graph"]
        dataset = next(node for node in graph if node["@type"] == "Dataset")
        publication_commit = json.loads((SITE_DIR / "data/facts.json").read_text())["receipts"]["publicationCommit"]
        evidence_base = f"https://raw.githubusercontent.com/wefti/wefti/{publication_commit}/site/"
        self.assertCountEqual(
            [download["contentUrl"] for download in dataset["distribution"]],
            [evidence_base + "data/latest.json", evidence_base + path],
        )

        names = {"duckdb": "DuckDB", "opencv": "OpenCV", "protobuf": "Protobuf", "qtbase": "Qt Base", "llvm-project": "LLVM"}
        modes = {"cold": "Cold", "warmProbe": "Warm probe cache", "incrementalLeaf": "Leaf edit"}
        groups = {
            "bench-eval": extra["benchEval"],
            "bench-configure": extra["benchConfigure"],
            "bench-giants": [
                {"name": f"{names[project['name']]} {project['version']} ({label})", **project[mode]}
                for project in giants
                for mode, label in modes.items()
            ],
        }
        self.assertEqual([len(rows) for rows in groups.values()], [20, 5, 15])
        seen_speedups = []
        wins = 0
        for table, rows in groups.items():
            markup = raw.split(f'id="{table}">', 1)[1].split("</table>", 1)[0]
            parser = BenchmarkRowsParser()
            parser.feed(markup)
            expected = []
            for row in rows:
                self.assertGreater(row["weftiMedianMs"], 0, row["name"])
                self.assertGreater(row["cmakeMedianMs"], 0, row["name"])
                self.assertAlmostEqual(
                    row["cmakeMedianMs"] / row["weftiMedianMs"],
                    row["speedup"],
                    delta=0.02,
                    msg=row["name"],
                )
                if row["weftiMedianMs"] < row["cmakeMedianMs"]:
                    wins += 1
                seen_speedups.append(row["speedup"])
                expected.append([
                    row["name"], f"{row['weftiMedianMs']:.2f}", f"{row['cmakeMedianMs']:.2f}",
                    f"{row['speedup']:.2f}x", f"{row['weftiPeakRssMiB']:.2f}", f"{row['cmakePeakRssMiB']:.2f}",
                ])
            self.assertEqual(parser.rows, expected, table)
        self.assertIn(f"{wins} of {len(seen_speedups)}", page.main_text)
        markup = raw.split('id="synthetic-configure">', 1)[1].split("</table>", 1)[0]
        parser = BenchmarkRowsParser()
        parser.feed(markup)
        self.assertEqual(
            [row[1:] for row in parser.rows],
            [
                [f"{row['weftiMedianMs']:,.1f}", f"{row['cmakeMedianMs']:,.1f}", f"{row['speedup']:.2f}x"]
                for row in extra["benchConfigure"] if row["name"].startswith("synthetic (")
            ],
        )
        span = f"{min(seen_speedups):.2f}x to {max(seen_speedups):.2f}x"
        for name in ("benchmarks.html", "index.html", "dashboard.html", "llms-full.txt"):
            self.assertIn(span, (SITE_DIR / name).read_text(encoding="utf-8"), name)

    def test_static_scorecard_has_completed_results(self) -> None:
        scorecard = json.loads((SITE_DIR / "data/latest.json").read_text(encoding="utf-8"))
        tracks = scorecard["tracks"]
        platforms = tracks["runCmakeOs"]["platforms"]
        cases = sum(p["casesPassed"] for p in platforms)
        total = sum(p["casesTotal"] for p in platforms)
        ports = tracks["vcpkgMatrix"]
        expected = (
            f"{cases:,} / {total:,}",
            f"{ports['portsPassed']:,} / {ports['portsTotal']:,}",
            f"{tracks['bossFight']['l2Passed']} / {tracks['bossFight']['projectsTotal']}",
        )
        for filename in ("index.html", "dashboard.html", "cmake-replacement.html"):
            _, page = parse_page(filename)
            for fact in expected:
                self.assertIn(fact, page.main_text, filename)
        for filename in ("index.html", "dashboard.html"):
            _, page = parse_page(filename)
            for platform in platforms:
                self.assertIn(f"{platform['passRate']:.2f}%", page.main_text, filename)

    def test_static_home_snapshot_matches_scorecard(self) -> None:
        raw, page = parse_page("index.html")
        scorecard = json.loads((SITE_DIR / "data/latest.json").read_text(encoding="utf-8"))
        tracks = scorecard["tracks"]
        gates = {gate["id"]: gate for gate in tracks["benchmarksAndGates"]["gates"]}
        fuzz, wasi = gates["fuzz"], gates["wasi"]
        core, hold = tracks["coreConformance"], tracks["unseenHoldout"]
        self.assertIn(f"{hold['reposPassed']} / {hold['reposTotal']}", page.main_text)
        expected = [
            ("gauge-fuzz", "Seeded fuzz inputs", f"{fuzz['passed']:,}", fuzz["status"], "0 panics"),
            ("gauge-wasi", "WASI smoke", f"{wasi['passed']} / {wasi['total']}", wasi["status"], ""),
            ("gauge-core", "Core conformance", f"{core['suitesAt100']} / {core['suitesTotal']}", core["status"], "at 100%"),
            ("gauge-holdout", "Sealed holdout", f"{hold['reposPassed']} / {hold['reposTotal']}", hold["status"], "L1 strict parity"),
        ]
        grid = re.search(r'<div\b[^>]*\bid="gauge-grid"[^>]*>(.*?</figure>)\s*</div>', raw, re.DOTALL)
        self.assertIsNotNone(grid)
        markup = grid[1].replace(" data-value>", ' data-value="">')
        tiles = ET.fromstring(f"<grid>{markup}</grid>")
        actual = []
        for tile in tiles:
            self.assertEqual(tile.tag, "figure")
            self.assertEqual(tile.get("class"), "tile")
            value = "".join(tile.find("div[@class='tile-num']").itertext())
            label = tile.findtext("figcaption[@class='tile-label']")
            detail = tile.find("div[@class='tile-foot']")[-1].text or ""
            actual.append((tile.get("data-test"), label, value, tile.get("data-status"), detail))
        self.assertEqual(actual, expected)


    def test_ai_crawlers_are_welcomed_explicitly(self) -> None:
        text = (SITE_DIR / "robots.txt").read_text(encoding="utf-8")
        groups: dict[str, list[str]] = {}
        agents: list[str] = []
        for raw_line in text.splitlines():
            line = raw_line.split("#", 1)[0].strip()
            if not line:
                agents = []
                continue
            key, _, value = line.partition(":")
            if key.strip().lower() == "user-agent":
                agents.append(value.strip())
                groups.setdefault(value.strip(), [])
            elif key.strip().lower() in ("allow", "disallow"):
                for agent in agents:
                    groups[agent].append(f"{key.strip().lower()}: {value.strip()}")
        for crawler in AI_CRAWLERS:
            self.assertEqual(groups.get(crawler), ["allow: /"], f"{crawler} needs its own group with only Allow: /")
        self.assertEqual(text.count(f"Sitemap: {SITE_ORIGIN}sitemap.xml"), 1)
        self.assertIn(f"# {SITE_ORIGIN}llms.txt", text)

    def test_benchmarks_dataset_describes_the_reproducible_suite(self) -> None:
        _, page = parse_page("benchmarks.html")
        graph = json.loads(page.jsonld_blocks[0])["@graph"]
        dataset = next(node for node in graph if node["@type"] == "Dataset")
        receipts = json.loads((SITE_DIR / "data/facts.json").read_text())["receipts"]
        self.assertEqual(dataset["@id"], f"{SITE_ORIGIN}benchmarks.html#dataset-{receipts['release']}")
        self.assertEqual(dataset["identifier"], receipts["evidenceCommit"])
        script_base = f"{REPO_URL}/blob/{receipts['evidenceCommit']}/tools/measure/"
        scripts = {"bench_eval.py", "bench_configure.py", "bench_giants.py", "bench_alternatives.py"}
        self.assertCountEqual(dataset["isBasedOn"], [script_base + name for name in scripts])
        self.assertEqual([item["encodingFormat"] for item in dataset["distribution"]], ["application/json"] * 2)
        self.assertIn("three runs per tool and scenario", dataset["measurementTechnique"])
        self.assertIn("GN, which was unavailable", dataset["description"])

    def test_site_share_images_use_the_current_receipt(self) -> None:
        facts = json.loads((SITE_DIR / "data/facts.json").read_text())
        parity = facts["verifiedParity"]
        counts = f"{parity['runcmakeTotalCasesPassed']:,} / {parity['runcmakeTotalCases']:,}"
        for name in ("og-card", "social-preview"):
            with self.subTest(asset=name):
                svg = ET.parse(SITE_DIR / "assets" / f"{name}.svg").getroot()
                visible_text = " ".join(svg.itertext())
                self.assertIn(counts, visible_text)
                self.assertIn(f"RunCMake cases in v{facts['project']['version']}", visible_text)
                self.assertIn(urlparse(SITE_ORIGIN).netloc, visible_text)
                size = struct.unpack(">II", (SITE_DIR / "assets" / f"{name}.png").read_bytes()[16:24])
                self.assertEqual(size, (int(svg.get("width")), int(svg.get("height"))))
        self.assertEqual(
            (SITE_DIR / "assets/wefti-mark-512.png").read_bytes(),
            (ROOT / "assets/brand/wefti-mark-512.png").read_bytes(),
        )
        expected = [f"{SITE_ORIGIN}assets/{name}" for name in ("og-card.png", "social-preview.png", "wefti-mark-512.png")]
        for filename, types in EXPECTED_GRAPHS.items():
            if "TechArticle" not in types:
                continue
            with self.subTest(page=filename):
                _, page = parse_page(filename)
                article = next(n for n in json.loads(page.jsonld_blocks[0])["@graph"] if n["@type"] == "TechArticle")
                self.assertEqual(article["image"], expected)
        _, home = parse_page("index.html")
        by_type = {node["@type"]: node for node in json.loads(home.jsonld_blocks[0])["@graph"]}
        self.assertEqual(by_type["SoftwareApplication"]["image"], expected)
        self.assertEqual(by_type["Organization"]["image"], expected[2])

    def test_rust_cmake_page_explains_the_three_integration_paths(self) -> None:
        _, page = parse_page("rust-cmake.html")
        answer = normalize_ws(page.direct_answers[0])
        for term in ("cmake-rs", "Cargo", "Corrosion", "CMake executable itself written in Rust"):
            self.assertIn(term, answer)
        self.assertIn("https://github.com/rust-lang/cmake-rs", page.main_links)
        self.assertIn("https://github.com/corrosion-rs/corrosion", page.main_links)

    def test_core_tables_are_visible_in_static_html(self) -> None:
        tables = {
            "index.html": "release-summary", "benchmarks.html": "synthetic-configure",
            "dashboard.html": "compatibility-results", "cmake-replacement.html": "replacement-results",
            "rust-cmake.html": "rust-cmake-comparison", "faster-cmake.html": "large-configure-results",
            "best-cmake-alternative.html": "alternative-matrix",
        }
        for filename, ident in tables.items():
            with self.subTest(page=filename):
                raw, _ = parse_page(filename)
                parser = VisibleTablesParser()
                parser.feed(raw)
                self.assertEqual(parser.tables.get(ident), {"caption", "thead", "tbody", "row", "col"})

    def test_channel_status_matches_install_page(self) -> None:
        facts = json.loads((SITE_DIR / "data/facts.json").read_text())
        raw, page = parse_page("install.html")
        markup = raw.split('id="channel-status">', 1)[1].split("</table>", 1)[0]
        parser = BenchmarkRowsParser()
        parser.feed(markup)
        actual = {row[0]: row[1].lower() for row in parser.rows}
        expected = {}
        for entry in facts["availability"]["channels"]:
            expected[entry["channel"]] = entry["status"]
            self.assertIn(entry["verificationUrl"], page.main_links)
            date.fromisoformat(entry["checkedAt"])
        self.assertEqual(actual, expected)
        self.assertEqual(actual["VS Code extension package"], "downloadable artifact")
        self.assertEqual(actual["WinGet"], "pending")
        for name in ("VS Code Marketplace", "Open VSX", "Zed extension directory", "crates.io"):
            self.assertEqual(actual[name], "planned")
        self.assertNotIn("winget install Wefti.Wefti", page.main_text)

    def test_404_uses_the_site_base_on_nested_paths(self) -> None:
        raw, page = parse_page("404.html")
        self.assertEqual(page.meta_by_name.get("robots"), "noindex,follow")
        site_path = urlparse(SITE_ORIGIN).path
        self.assertIn(f'var base = "{site_path}";', raw)
        self.assertFalse(any(link["rel"] == "canonical" for link in page.links))
        for href in page.references:
            if href.startswith("/"):
                path = resolve_site_url(urljoin(SITE_ORIGIN, href))
                self.assertIsNotNone(path, href)
                self.assertTrue(path.is_file(), href)

    def test_compatibility_mode_probe_cache_note_is_current(self) -> None:
        stale = (
            r"compatibility mode(?:[^.]|(?<=\d)\.(?=\d))*\bturns? (?:off )?the probe cache(?: off)?",
            r"only the native (?:wefti )?(?:command )?uses (?:the|that) (?:probe )?cache",
        )
        names = [*EXPECTED_PAGES, "llms.txt", "llms-full.txt", "data/facts.json"]
        for name in names:
            with self.subTest(file=name):
                raw = (SITE_DIR / name).read_text(encoding="utf-8")
                text = " ".join(unescape(re.sub(r"<[^>]+>", "", raw)).lower().split())
                for pattern in stale:
                    self.assertIsNone(re.search(pattern, text), f"{name} has an outdated probe cache note")
        facts = json.loads((SITE_DIR / "data" / "facts.json").read_text(encoding="utf-8"))
        note = facts["availability"]["nativeModeNote"]
        for needle in ("WEFTI_PROBE_CACHE=on", "ADR-067", "WEFTI_ORACLE_MODE=1"):
            self.assertIn(needle, note)
        for name in ("llms-full.txt", "cmake-ci-cache.html", "cmake-github-actions.html"):
            raw = (SITE_DIR / name).read_text(encoding="utf-8")
            self.assertIn("WEFTI_PROBE_CACHE=on", raw, name)
        self.assertIn("ADR-067", (SITE_DIR / "llms-full.txt").read_text(encoding="utf-8"))

    def test_home_page_stays_free_of_seo_clutter(self) -> None:
        raw, page = parse_page("index.html")
        self.assertNotIn('name="keywords"', raw)
        self.assertEqual(raw.count('class="footer-more"'), 1)
        self.assertEqual(raw.count('class="footer-more-nav"'), 1)
        footer = raw.split("<footer", 1)[1]
        self.assertIn('class="footer-more"', footer)
        text = page.main_text.lower()
        for phrase in (
            "rust cmake", "memory safe cmake", "single binary cmake", "cmake vs muon", "cmake vs premake",
            "fastest c++ build configure", "muon alternative", "scikit-build-core cmake", "cmake slow configure",
        ):
            self.assertNotIn(phrase, text, f"keyword wall phrase {phrase!r} on the home page")
        self.assertEqual(len(re.findall(r'class="guide-link"', raw)), 0)


if __name__ == "__main__":
    unittest.main()
