#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Compare upstream CMake with the Wefti 4.5.1 baseline.

The default mode checks stable release tags and master. Use --offline-dir
to compare local CMake source trees. Exit status 1 means an upstream delta
was found with --exit-on-delta. Status 2 means an error.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tomllib
from urllib.request import Request, urlopen

import runcmake_eval


ROOT = Path(__file__).resolve().parents[2]
BASELINE = (4, 5, 1)
BASELINE_TAG = "v" + ".".join(map(str, BASELINE))
VENDORED = ROOT / "modules/cmake-4.5"
POLICY_TABLE = ROOT / "crates/wefti-diag/src/generated_policies.rs"
SUITE_MANIFEST = ROOT / "conformance/runcmake/manifest.toml"
UPSTREAM = "https://github.com/Kitware/CMake"
TREE_API = "https://api.github.com/repos/Kitware/CMake/git/trees"
RELEASE = re.compile(r"v(\d+)\.(\d+)\.(\d+)")
POLICY_DOC = re.compile(r"CMP\d{4}\.rst")
SUITE_DRIVER = re.compile(r"([^/]+)/RunCMakeTest\.cmake")
SCOPES = {
    "modules": "Modules",
    "templates": "Templates",
    "policies": "Help/policy",
    "runcmake": "Tests/RunCMake",
}
MARKER = "<!-- wefti-upstream-cmake-tracker -->"
LEGACY_MARKER = "<!-- rcmake-upstream-cmake-tracker -->"
REPORT_START = "<!-- wefti-upstream-report:start -->"
REPORT_END = "<!-- wefti-upstream-report:end -->"
ISSUE_DATA = re.compile(r"<!-- wefti-upstream-state:(.+) -->")


def local_version(source):
    """Read the source version and any release candidate suffix."""
    contents = (source / "Source/CMakeVersion.cmake").read_text(encoding="utf-8")
    parts = dict(re.findall(r"(?m)^\s*set\(CMake_VERSION_(MAJOR|MINOR|PATCH|RC) (\d+)\)", contents))
    version = tuple(int(parts[key]) for key in ("MAJOR", "MINOR", "PATCH"))
    stable = "RC" not in parts and version[2] < 20_000_000
    suffix = f"-rc{parts['RC']}" if "RC" in parts else ""
    return version, ".".join(map(str, version)) + suffix, stable


def local_files(directory):
    """Map relative file paths to Git modes and blob hashes."""
    if not directory.is_dir():
        raise ValueError(f"Missing source directory {directory}")
    files = {}
    for path in directory.rglob("*"):
        if path.name.startswith("._") or path.name == ".DS_Store":
            continue
        if path.is_symlink():
            data = os.fsencode(os.readlink(path))
            mode = "120000"
        elif path.is_file():
            data = path.read_bytes()
            mode = "100755" if path.stat().st_mode & stat.S_IXUSR else "100644"
            if path.name.endswith((".bat", ".bat.in")):
                # Source archives use CRLF for batch files. Git stores LF.
                data = data.replace(b"\r\n", b"\n")
        else:
            continue
        header = f"blob {len(data)}\0".encode("ascii")
        files[path.relative_to(directory).as_posix()] = (
            mode, hashlib.sha1(header + data, usedforsecurity=False).hexdigest(),
        )
    return files


def tracked_suites():
    """Read the explicit suite manifest or the evaluator's current profiles."""
    if SUITE_MANIFEST.is_file():
        with SUITE_MANIFEST.open("rb") as manifest:
            return set(tomllib.load(manifest)["suites"]), str(SUITE_MANIFEST.relative_to(ROOT))
    return (
        set(runcmake_eval.SUITE_GROUPS["all"] + runcmake_eval.WIDE_SUITES),
        "tools/measure/runcmake_eval.py (core and wide profiles)",
    )


def vendor_policies():
    """Read the policy IDs from the generated registry."""
    contents = POLICY_TABLE.read_text(encoding="utf-8")
    ids = {int(number) for number in re.findall(r"id:\s*PolicyId::new\((\d+)\)", contents)}
    maximum = re.search(r"MAX_POLICY_ID:\s*u16\s*=\s*(\d+)", contents)
    if not maximum or ids != set(range(int(maximum[1]) + 1)):
        raise ValueError("The generated policy registry has missing policy IDs.")
    return {f"CMP{number:04d}" for number in ids}


def remote_refs(timeout):
    """Read stable tags and the master commit in one Git request."""
    listing = subprocess.run(
        ["git", "ls-remote", f"{UPSTREAM}.git", "refs/heads/master", "refs/tags/v*"],
        check=True, capture_output=True, text=True, timeout=timeout,
        env={**os.environ, "GIT_TERMINAL_PROMPT": "0"},
    )
    refs = {ref: sha for sha, ref in (line.split() for line in listing.stdout.splitlines())}
    tags = {}
    for ref, sha in refs.items():
        tag = ref.removeprefix("refs/tags/")
        if match := RELEASE.fullmatch(tag):
            version = tuple(map(int, match.groups()))
            if version >= BASELINE:
                tags[tag] = (version, refs.get(f"{ref}^{{}}", sha))
    return tags, refs["refs/heads/master"]


def remote_tree(commit, timeout):
    """Get the complete GitHub tree for a commit and read its blob identities."""
    headers = {"Accept": "application/vnd.github+json", "User-Agent": "Wefti-upstream-tracker"}
    if token := os.environ.get("GH_TOKEN"):
        headers["Authorization"] = f"Bearer {token}"
    request = Request(f"{TREE_API}/{commit}?recursive=1", headers=headers)
    limit = 32 * 1024 * 1024
    with urlopen(request, timeout=timeout) as response:
        payload = response.read(limit + 1)
    if len(payload) > limit:
        raise ValueError(f"The GitHub tree for {commit} exceeds {limit} bytes.")
    data = json.loads(payload)
    if data["truncated"]:
        raise ValueError(f"GitHub returned an incomplete tree for {commit}.")
    return {
        entry["path"]: (entry["mode"], entry["sha"])
        for entry in data["tree"] if entry["type"] == "blob"
    }


def offline_baseline(source):
    """Find the pinned source tree for offline comparison."""
    candidates = [source, Path(os.environ.get("WEFTI_ORACLE_SRC", source)),
                  source.with_name(f"cmake-{BASELINE_TAG[1:]}")]
    for candidate in candidates:
        if (candidate / "Source/CMakeVersion.cmake").is_file():
            version, _, stable = local_version(candidate)
            if version == BASELINE and stable:
                return candidate
    raise ValueError("Set WEFTI_ORACLE_SRC to the pinned CMake 4.5.1 source for offline comparison.")


def suite_names(files):
    """Find the suite directories that contain a RunCMake driver."""
    return {match[1] for path in files if (match := SUITE_DRIVER.fullmatch(path))}


def inventory(groups):
    """Validate each source inventory and keep files within the tracked scopes."""
    docs = {path: blob for path, blob in groups["policies"].items() if POLICY_DOC.fullmatch(path)}
    ids = {int(path[3:7]) for path in docs}
    if not ids or ids != set(range(max(ids) + 1)):
        raise ValueError("The upstream policy documentation has missing policy IDs.")
    suites = suite_names(groups["runcmake"])
    if not all((groups["modules"], groups["templates"], suites)):
        raise ValueError("A required module, template, or RunCMake suite inventory is empty.")
    return {
        **groups,
        "policies": docs,
        "runcmake": {path: blob for path, blob in groups["runcmake"].items()
                     if path.partition("/")[0] in suites},
    }


def upstream_snapshots(offline, timeout):
    """Read the pinned baseline and each relevant upstream target."""
    if offline is not None:
        version, label, stable = local_version(offline)
        baseline_dir = offline_baseline(offline)
        baseline = inventory({key: local_files(baseline_dir / path) for key, path in SCOPES.items()})
        # Extracted source archives have no Git commit metadata.
        baseline_ref = {"ref": BASELINE_TAG, "commit": None, "source": str(baseline_dir)}
        if baseline_dir == offline:
            return baseline_ref, baseline, [], None
        target = inventory({key: local_files(offline / path) for key, path in SCOPES.items()})
        snapshot = ({"ref": f"v{label}" if stable else label, "commit": None, "source": str(offline)}, target)
        releases = [snapshot] if stable and version > BASELINE else []
        return baseline_ref, baseline, releases, snapshot if not stable else None

    tags, head = remote_refs(timeout)
    trees = {}

    def snapshot(ref, commit):
        if commit not in trees:
            tree = remote_tree(commit, timeout)
            trees[commit] = inventory({
                key: {path[len(prefix) + 1:]: blob for path, blob in tree.items()
                      if path.startswith(f"{prefix}/")}
                for key, prefix in SCOPES.items()
            })
        return {"ref": ref, "commit": commit, "source": UPSTREAM}, trees[commit]

    baseline_ref, baseline = snapshot(BASELINE_TAG, tags[BASELINE_TAG][1])
    releases = [snapshot(tag, commit) for tag, (version, commit) in sorted(tags.items(), key=lambda item: item[1][0])
                if version > BASELINE]
    return baseline_ref, baseline, releases, snapshot("master", head)


def file_changes(old, new):
    """List changed paths and their old and new Git identities in path order."""
    return [(path, old.get(path), new.get(path)) for path in sorted(old.keys() | new.keys())
            if old.get(path) != new.get(path)]


def file_delta(changes):
    """Group file changes by operation."""
    return {
        "added": [path for path, old, _ in changes if old is None],
        "changed": [path for path, old, new in changes if old is not None and new is not None],
        "removed": [path for path, _, new in changes if new is None],
    }


def inventory_counts(files):
    """Count files and RunCMake suites in one source tree."""
    return {**{key: len(files[key]) for key in SCOPES if key != "runcmake"},
            "runcmake": len(suite_names(files["runcmake"]))}


def compare_snapshot(baseline, metadata, target, known_suites):
    """Compare a target with the upstream baseline and hash its changed blobs."""
    changes = {key: file_changes(baseline[key], target[key]) for key in SCOPES}
    delta = {key: file_delta(changes[key]) for key in ("modules", "templates", "policies")}
    delta["policies"] = {kind: [Path(path).stem for path in paths]
                         for kind, paths in delta["policies"].items()}
    old_suites, new_suites = suite_names(baseline["runcmake"]), suite_names(target["runcmake"])
    changed_suites = {path.partition("/")[0] for path, _, _ in changes["runcmake"]}
    delta["runcmake"] = {
        kind: [{"name": name, "tracked": name in known_suites} for name in sorted(names)]
        for kind, names in {
            "added": new_suites - old_suites,
            "changed": old_suites & new_suites & changed_suites,
            "removed": old_suites - new_suites,
        }.items()
    }
    entries = sorted((f"{SCOPES[key]}/{path}", old, new)
                     for key, group in changes.items() for path, old, new in group)
    fingerprint = hashlib.sha256(json.dumps(entries, separators=(",", ":")).encode()).hexdigest()
    return {**metadata, "counts": inventory_counts(target), "delta": delta,
            "fingerprint": fingerprint, "has_delta": bool(entries)}


def compare(offline, timeout):
    """Report each upstream comparison and the separate local vendor drift."""
    baseline_ref, baseline, releases, development = upstream_snapshots(offline, timeout)
    known_suites, suite_source = tracked_suites()
    stable = [compare_snapshot(baseline, *target, known_suites) for target in releases]
    dev = compare_snapshot(baseline, *development, known_suites) if development else None
    drift = {key: file_delta(file_changes(baseline[key], local_files(VENDORED / SCOPES[key])))
             for key in ("modules", "templates")}
    upstream_policies = {Path(path).stem for path in baseline["policies"]}
    local_policies = vendor_policies()
    drift["policies"] = {"added": sorted(local_policies - upstream_policies),
                         "removed": sorted(upstream_policies - local_policies)}
    return {
        "baseline": {**baseline_ref, "counts": inventory_counts(baseline)},
        "discovery_mode": "offline" if offline is not None else "online",
        "checked_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "stable": {"releases": stable},
        "development": dev,
        "vendor_drift": drift,
        "tracked_runcmake": {"source": suite_source, "count": len(known_suites)},
        "has_delta": bool(stable or (dev and dev["has_delta"])),
    }


def snapshot_link(snapshot):
    """Link to a pinned commit when the report has one."""
    if commit := snapshot["commit"]:
        return f"[{snapshot['ref']} at `{commit}`]({UPSTREAM}/commit/{commit})"
    return f"`{snapshot['ref']}` from `{snapshot['source']}`"


def delta_lines(delta, level):
    """List every changed entry in a Markdown report."""
    lines = []
    for scope, operations in delta.items():
        label = {"runcmake": "RunCMake suites"}.get(scope, scope.capitalize())
        for operation, entries in operations.items():
            if entries:
                lines += ["", f"{level} {label} {operation} ({len(entries)})", ""]
                for entry in entries:
                    if scope == "runcmake":
                        tracked = "tracked" if entry["tracked"] else "untracked"
                        lines.append(f"- `{entry['name']}` ({tracked})")
                    else:
                        lines.append(f"- `{entry}`")
    return lines or ["", "No changes in the tracked files."]


def markdown(report):
    """Show the stable and development comparisons and local vendor drift."""
    baseline = report["baseline"]
    lines = [
        "# Upstream CMake report",
        "",
        f"Baseline {snapshot_link(baseline)}. Checked {report['checked_at']}.",
        f"Discovery mode `{report['discovery_mode']}`.",
        "",
        f"Wefti tracks {report['tracked_runcmake']['count']} explicit RunCMake suites "
        f"using `{report['tracked_runcmake']['source']}`.",
        "",
        "## Stable releases",
    ]
    if report["discovery_mode"] == "offline":
        lines += ["", "Only the supplied source was checked. Remote release status is unknown."]
    elif not report["stable"]["releases"]:
        lines += ["", f"No stable release after {baseline['ref']} was found."]

    def add_snapshot(snapshot):
        lines.extend([
            "", snapshot_link(snapshot), "",
            "| Inventory | Baseline | Target |",
            "| --- | ---: | ---: |",
        ])
        labels = {"modules": "Modules", "templates": "Templates",
                  "policies": "Policies", "runcmake": "RunCMake suites"}
        for key, label in labels.items():
            lines.append(f"| {label} | {baseline['counts'][key]} | {snapshot['counts'][key]} |")
        lines.extend(delta_lines(snapshot["delta"], "####"))

    for release in report["stable"]["releases"]:
        lines += ["", f"### {release['ref']}"]
        add_snapshot(release)
    lines += ["", "## Development"]
    if report["development"]:
        lines += ["", f"### {report['development']['ref']}"]
        add_snapshot(report["development"])
    else:
        lines += ["", "No development source was checked."]
    if not report["stable"]["releases"] and not report["development"]:
        counts = baseline["counts"]
        lines += ["", f"The baseline contains {counts['modules']} modules, {counts['templates']} templates, "
                  f"{counts['policies']} policy documents, and {counts['runcmake']} RunCMake suites."]
    lines += ["", "## Local vendor drift"]
    lines.extend(delta_lines(report["vendor_drift"], "###"))
    return "\n".join(lines) + "\n"


def select_issue(issues):
    """Prefer a canonical issue and adopt an open legacy issue only if needed."""
    eligible = [issue for issue in issues
                if not issue.get("pull_request") and issue.get("state_reason") != "duplicate"]
    canonical = [issue for issue in eligible if MARKER in (issue["body"] or "")]
    if canonical:
        return max(canonical, key=lambda issue: issue["number"])
    legacy = [issue for issue in eligible if issue["state"] == "open"
              and LEGACY_MARKER in (issue["body"] or "")]
    return max(legacy, key=lambda issue: issue["number"], default=None)


def issue_summary(report, run_url):
    """Write a persistent summary with links to the exact upstream commits."""
    baseline = report["baseline"]
    lines = [f"Upstream CMake watch for {snapshot_link(baseline)}.",
             "", f"Last checked {report['checked_at']}.",
             "", f"[Workflow report]({run_url})", ""]
    releases = report["stable"]["releases"]
    if releases:
        lines += ["Stable releases after the baseline:", "",
                  *(f"- {snapshot_link(release)}" for release in releases)]
    else:
        lines.append(f"No stable release after {baseline['ref']} was found.")

    dev = report["development"]
    lines += ["", f"Development snapshot {snapshot_link(dev)}.", ""]
    if not dev["has_delta"]:
        lines.append("No changes in the tracked development files.")
    else:
        for scope, operations in dev["delta"].items():
            label = {"runcmake": "RunCMake suites"}.get(scope, scope.capitalize())
            counts = ", ".join(f"{len(entries)} {kind}" for kind, entries in operations.items())
            lines.append(f"- {label} ({counts})")
        for operation in ("added", "removed"):
            ids = dev["delta"]["policies"][operation]
            if ids:
                lines.append(f"- Policies {operation} ({', '.join(ids)})")
    return "\n".join(lines)


def issue_update(report, issue, run_url):
    """Return the API fields to change and the reason for an alert, if any."""
    if issue is None and not report["has_delta"]:
        return {}, None
    body = (issue["body"] or "") if issue else ""
    before, start, remainder = body.partition(REPORT_START)
    previous = None
    after = ""
    if start:
        managed, end, after = remainder.partition(REPORT_END)
        if not end or REPORT_START in remainder or REPORT_END in after:
            raise ValueError("The tracking issue has invalid report markers.")
        match = ISSUE_DATA.search(managed)
        if not match:
            raise ValueError("The tracking issue has no saved report state.")
        previous = json.loads(match[1])
    elif REPORT_END in body:
        raise ValueError("The tracking issue has invalid report markers.")

    old_tags = set(previous["stable_tags"]) if previous else set()
    stable_tags = {release["ref"] for release in report["stable"]["releases"]}
    dev = report["development"]
    dev_fingerprint = dev["fingerprint"] if dev["has_delta"] else None
    alert = None
    if stable_tags - old_tags:
        alert = "New stable CMake release"
    elif dev_fingerprint and (issue is None or (previous and dev_fingerprint != previous["development"])):
        alert = "New upstream CMake development changes"

    state = json.dumps({"stable_tags": sorted(old_tags | stable_tags), "development": dev_fingerprint})
    block = "\n".join((REPORT_START, f"<!-- wefti-upstream-state:{state} -->",
                        "", issue_summary(report, run_url), REPORT_END))
    if start:
        updated_body = before + block + after
    else:
        updated_body = block + (f"\n\n## Previous issue text\n\n{body}" if body else "")
    if MARKER not in updated_body:
        updated_body = f"{MARKER}\n{updated_body}"
    fields = {"body": updated_body} if updated_body != body else {}
    if issue is None:
        fields["title"] = "Track upstream CMake changes"
    elif issue["state"] == "closed" and alert:
        fields["state"] = "open"
    elif issue["state"] == "open" and not report["has_delta"]:
        fields.update(state="closed", state_reason="completed")
    return fields, alert


def update_github_issue(report, timeout):
    """Apply the issue transition after a successful online report."""
    if report["discovery_mode"] != "online":
        raise ValueError("Issue updates require an online report.")
    repository = os.environ["GITHUB_REPOSITORY"]
    run_url = f"{os.environ['GITHUB_SERVER_URL']}/{repository}/actions/runs/{os.environ['GITHUB_RUN_ID']}"
    endpoint = f"repos/{repository}/issues"
    listing = subprocess.run(
        ["gh", "api", "--paginate", "--slurp",
         f"{endpoint}?state=all&creator=github-actions%5Bbot%5D&per_page=100"],
        check=True, capture_output=True, text=True, timeout=timeout,
    )
    issue = select_issue(issue for page in json.loads(listing.stdout) for issue in page)
    fields, alert = issue_update(report, issue, run_url)
    if fields:
        method, target = ("PATCH", f"{endpoint}/{issue['number']}") if issue else ("POST", endpoint)
        subprocess.run(
            ["gh", "api", "--method", method, target, "--input", "-", "--silent"],
            input=json.dumps(fields), check=True, text=True, timeout=timeout,
        )
    if alert:
        print(f"::notice::{alert}. See the upstream tracking issue and workflow report.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--offline-dir", type=Path, help="Read a local CMake source tree without network access.")
    mode.add_argument("--update-issue", type=Path, metavar="REPORT", help="Update the issue from an online JSON report.")
    parser.add_argument("--out-json", type=Path, metavar="OUT")
    parser.add_argument("--out-md", type=Path, metavar="OUT")
    parser.add_argument("--exit-on-delta", action="store_true", help="Exit with status 1 if an upstream delta is present.")
    parser.add_argument("--timeout", type=int, default=60, help="Timeout in seconds for network operations.")
    args = parser.parse_args()
    if args.timeout < 1:
        parser.error("Use a positive timeout.")
    offline = args.offline_dir
    if (offline and not offline.exists()
            and offline.resolve() == ROOT / f"env/oracle/cmake-{BASELINE_TAG[1:]}"
            and (shared_source := os.environ.get("WEFTI_ORACLE_SRC"))):
        offline = Path(shared_source)
    try:
        if args.update_issue:
            update_github_issue(json.loads(args.update_issue.read_text(encoding="utf-8")), args.timeout)
            return 0
        report = compare(offline, args.timeout)
        output = markdown(report)
        if args.out_json:
            args.out_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if args.out_md:
            args.out_md.write_text(output, encoding="utf-8")
        print(output, end="")
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
        print(f"Upstream tracking failed. {exc}", file=sys.stderr)
        return 2
    return int(args.exit_on_delta and report["has_delta"])


if __name__ == "__main__":
    raise SystemExit(main())
