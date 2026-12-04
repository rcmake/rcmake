#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Compare pinned upstream projects with CMake 4.5.1 through PATH.

The evaluator runs upstream build code.

L1 compares configure results. L2 compares Ninja dry runs. L3 compares the build,
CTest results, and installed files.
"""

import argparse
from collections import Counter
from contextlib import contextmanager
from functools import lru_cache
import json
import os
from pathlib import Path
import re
import shutil
import sys
import tempfile
import tomllib
import xml.etree.ElementTree as ET

from normalize import normalize_codemodel_abstract_target_ties
from unseen_pool import CORPUS
from unseen_select import validate_pin

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "measure"))
from corpus_eval import install_tree  # noqa: E402
from ninja_canon import Normalizer, canonicalize  # noqa: E402
from oracle_prop_test import clean_environment, executable, run_command, write_json  # noqa: E402
from path_swap_eval import EXE_SUFFIX, TOOLS, succeeded, support_path, verify_path  # noqa: E402

LEVELS = ("L1", "L2", "L3")
GENERATORS = ("Ninja", "Xcode", "Visual Studio 17 2022", "Visual Studio 18 2026")
# A difference in one of these artifacts causes a second oracle configure.
REPEAT_ARTIFACTS = frozenset({"cache", "codemodel", "ninja"})
SCRATCH = None if os.name == "nt" else "/tmp"
CACHE_ENTRY = re.compile(r'^((?:"[^"]*"|[^":]+):[A-Z]+)=(.*)$')
DRY_RUN_PREFIX = re.compile(r"^\[\d+/\d+\] ", re.MULTILINE)
DIAGNOSTIC_CATEGORIES = {
    "unknown-command": r"unknown cmake command|unknown command",
    "genex": r"generator expression",
    "find-module": r"could not find|find_package",
    "policy": r"\bCMP\d{4}\b",
}
# Limits for the difference samples in project records.
SAMPLE_ENTRIES = 12
SAMPLE_NINJA_EDGES = 8
SAMPLE_CHARS = 160
SAMPLE_STDERR_CHARS = 300
_MISSING = object()


def cache_entries(build):
    entries = {}
    for line in (build / "CMakeCache.txt").read_text(encoding="utf-8").splitlines():
        if line.startswith(("#", "//")):
            continue
        if match := CACHE_ENTRY.fullmatch(line):
            entries[match[1]] = match[2]
    return entries


def codemodel(build, normalize):
    """Resolve File API references before comparing their content."""
    reply = build / ".cmake/api/v1/reply"
    index = json.loads(next(reply.glob("index-*.json")).read_text(encoding="utf-8"))
    model = next(obj["jsonFile"] for obj in index["objects"] if obj["kind"] == "codemodel")
    active = set()

    @lru_cache(maxsize=None)
    def read_reply(name):
        if Path(name).name != name or not name.endswith(".json") or name in active:
            raise ValueError("Invalid File API reply reference.")
        active.add(name)
        try:
            data = json.loads((reply / name).read_text(encoding="utf-8"))
            return canonical(data)
        finally:
            active.remove(name)

    def canonical(value):
        if isinstance(value, dict):
            return {key: read_reply(item) if key == "jsonFile" else canonical(item)
                    for key, item in value.items()}
        if isinstance(value, list):
            return [canonical(item) for item in value]
        if isinstance(value, str):
            return normalize.text(value)
        return value

    return normalize_codemodel_abstract_target_ties(
        read_reply(model), dir_data_key="jsonFile"
    )


XCODE_PROJECT_GUID_RE = re.compile(r"^[0-9A-Fa-f]{24}$")
# `xcodebuild` emits a live NSLog timestamp, PID/TID, and temporary `.xcresult`
# bundle path on SDK failures even across two consecutive runs of the same
# upstream CMake binary. Mask only those volatile fields and keep the error
# body, SDK path, and line ordering intact.
XCODEBUILD_RESULT_BUNDLE_RE = re.compile(
    r"(?m)^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{3} "
    r"xcodebuild\[\d+:\d+\] "
    r"Writing error result bundle to [^\r\n]+/ResultBundle_[^\r\n]+\.xcresult$"
)


def normalize_volatile_stderr(text: str) -> str:
    return XCODEBUILD_RESULT_BUNDLE_RE.sub(
        "<timestamp> xcodebuild[<pid>:<tid>] Writing error result bundle to <xcodebuild-result-bundle>.xcresult",
        text,
    )


def capture_l1(build, source, tool_paths, configure, generator="Ninja"):
    errors = {}
    try:
        cache = cache_entries(build)
    except (OSError, ValueError) as error:
        cache, errors["cache"] = None, str(error)
    replacements = {}
    cache_tools = {}
    # Map tool locations and module roots to stable labels. The cmake label has
    # priority when all three shim names resolve to the same executable.
    for key, name in (("CMAKE_ROOT", "modules"), ("CMAKE_CPACK_COMMAND", "cpack"),
                      ("CMAKE_CTEST_COMMAND", "ctest"), ("CMAKE_EDIT_COMMAND", "ccmake"),
                      ("CMAKE_COMMAND", "cmake")):
        key += ":INTERNAL"
        label = f"<{name}>"
        if name in tool_paths:
            replacements[tool_paths[name]] = label
        path = (cache or {}).get(key, "")
        if Path(path).is_absolute():
            replacements[Path(path)] = label
            cache_tools[key] = label
    normalize = Normalizer(build, source, replacements)
    artifacts = {
        "exit": configure["returncode"],
        "stderr": normalize_volatile_stderr(normalize.text(configure["stderr"])).strip(),
    }
    if cache is not None:
        normalized_cache = {}
        for key, value in cache.items():
            # CMake's Xcode generator derives PROJECT_<name>_GUID_CMAKE from
            # CFUUIDCreate (cmGlobalXCodeGenerator.cxx:3886-3897, 5021-5026),
            # whereas target GUIDs are deterministic SHA-256 hashes.
            if (generator == "Xcode" and key.startswith("PROJECT_")
                    and key.endswith("_GUID_CMAKE:INTERNAL")
                    and XCODE_PROJECT_GUID_RE.fullmatch(value)):
                normalized_cache[key] = "<xcode-project-guid>"
            else:
                normalized_cache[key] = cache_tools.get(key, normalize.text(value))
        artifacts["cache"] = normalized_cache
    captures = [("codemodel", codemodel)]
    if generator == "Ninja":
        captures.append(("ninja", lambda build, normalize: canonicalize(normalize)))
    for name, capture in captures:
        try:
            artifacts[name] = capture(build, normalize)
        except (KeyError, OSError, ValueError, StopIteration, RecursionError) as error:
            errors[name] = str(error) or "Required File API or Ninja data is missing."
    return artifacts, errors, normalize


def clone(project, source, timeout, env, log):
    """Fetch one commit with no history and check out that exact tree."""
    source.mkdir()
    for command in (
        ["git", "init", "--quiet"],
        ["git", "fetch", "--quiet", "--no-tags", "--depth=1", project["url"], project["commit"]],
        ["git", "checkout", "--quiet", "--detach", "FETCH_HEAD"],
        ["git", "rev-parse", "HEAD"],
    ):
        result = run_command(command, source, timeout, env)
        log.append(result)
        if not succeeded(result):
            return False
    return result["stdout"].strip() == project["commit"] and (source / "CMakeLists.txt").is_file()


def classify(result, default, diagnostics=True):
    """Name a failure. Read diagnostic text only if the caller permits it."""
    code = result["returncode"]
    if result["error"]:
        return "timeout"
    if code < 0:
        return "crash"
    if diagnostics:
        for category, pattern in DIAGNOSTIC_CATEGORIES.items():
            if re.search(pattern, result["stderr"], re.IGNORECASE):
                return category
    return default


def run_lane_command(command, cwd, timeout, env):
    """Resolve argv[0] via lane PATH so Windows CreateProcessW uses the staged lane binary."""
    resolved = shutil.which(str(command[0]), path=env.get("PATH"))
    argv = [resolved or command[0], *command[1:]]
    return run_command(argv, cwd, timeout, env)


def configure_lane(run, args, env, tool_paths, log):
    source, build = run / "src", run / "build"
    (run / "home").mkdir()
    query = build / ".cmake/api/v1/query"
    query.mkdir(parents=True)
    (query / "codemodel-v2").touch()
    platform = ["-A", args.arch] if args.arch else []
    configure = run_lane_command(["cmake", "-S", source, "-B", build, "-G", args.generator, *platform],
                                 run, args.timeout, env)
    log["L1"] = configure
    if not succeeded(configure):
        return None, {}, None
    artifacts, errors, normalize = capture_l1(build, source, tool_paths, configure, args.generator)
    if errors:
        log["artifact_errors"] = errors
    return artifacts, errors, normalize


@contextmanager
def at_run_path(lane, run):
    """Move one configured lane to the shared path for the duration of a step."""
    lane.rename(run)
    try:
        yield
    finally:
        run.rename(lane)


def oracle_unstable(run, spent, commit, differences, oracle, candidate, args, env, tool_paths, git_env, log):
    """Check whether the oracle also changes every artifact (and cache key) that differs.

    Configure the oracle again at the same path with a clean source tree. The
    source tree comes from the candidate lane, so a passing project pays nothing.
    """
    run.rename(spent)
    run.mkdir()
    (spent / "src").rename(run / "src")
    for command in (["git", "reset", "--quiet", "--hard", commit], ["git", "clean", "-ffdxq"]):
        restored = run_command(command, run / "src", args.timeout, git_env)
        log["clone"].append(restored)
        if not succeeded(restored):
            return False
    repeat_log = {}
    repeat, errors, _ = configure_lane(run, args, env, tool_paths, repeat_log)
    log["oracle"]["L1_repeat"] = repeat_log["L1"]
    if repeat is None or errors:
        return False
    for key in differences:
        if key == "cache":
            ref_cache = oracle.get("cache", {})
            cand_cache = candidate.get("cache", {})
            rep_cache = repeat.get("cache", {})
            diff_keys = {k for k in set(ref_cache) | set(cand_cache) if ref_cache.get(k) != cand_cache.get(k)}
            if not diff_keys or not all(rep_cache.get(k) != ref_cache.get(k) for k in diff_keys):
                return False
        elif repeat.get(key) == oracle.get(key):
            return False
    return True


def junit_results(report, normalize):
    """Return the name and outcome of each CTest case, without times or output."""
    if not report.is_file():
        return []
    return sorted(
        (normalize.text(case.attrib["name"]), case.get("status", "run"),
         tuple(sorted(child.tag for child in case if child.tag in ("error", "failure", "skipped"))))
        for case in ET.parse(report).iter("testcase")
    )


def capture_install_tree(prefix, normalize):
    """Capture installed relative paths, entry types, symlink targets, and POSIX exec bits."""
    entries = []
    for entry in install_tree(prefix):
        item = dict(entry)
        full = prefix / entry["path"]
        if entry.get("type") == "symlink":
            item["target"] = normalize.text(os.readlink(full))
        elif entry.get("type") == "file" and os.name != "nt":
            item["executable"] = bool(full.lstat().st_mode & 0o111)
        entries.append(item)
    return entries


def l3_commands(args, run):
    multi_config = args.generator != "Ninja"
    config = ["--config", args.config] if multi_config else []
    return (
        ("build", ["cmake", "--build", "build", "--parallel", "2", *config]),
        ("ctest", ["ctest", "--test-dir", "build", *(["-C", args.config] if multi_config else []),
                   "--output-junit", str(run / "l3.xml"), "--timeout", str(args.timeout), "-j", "2",
                   "--no-tests=ignore"]),
        ("install", ["cmake", "--install", "build", "--prefix", str(run / "install"), *config]),
    )


def run_l3(lane, run, args, env, log, normalize):
    """Build, test, and install one lane. Stop at the first step that fails.

    Return the comparable artifacts and the failed (step, command result) or None.
    """
    artifacts = {}
    log["L3"] = {}
    with at_run_path(lane, run):
        for step, command in l3_commands(args, run):
            if step == "install" and not (run / "build/cmake_install.cmake").is_file():
                continue
            outcome = log["L3"][step] = run_lane_command(command, run, args.timeout, env)
            if not succeeded(outcome):
                return artifacts, (step, outcome)
            if step == "ctest":
                try:
                    artifacts[step] = junit_results(run / "l3.xml", normalize)
                except (ET.ParseError, KeyError) as error:
                    return artifacts, (step, {**outcome, "stderr": f"Invalid JUnit report: {error}"})
            elif step == "install":
                artifacts[step] = capture_install_tree(run / "install", normalize)
    return artifacts, None


def dry_commands(result, normalize):
    return {normalize.text(command.rstrip("\n"))
            for command in DRY_RUN_PREFIX.split(result["stdout"])[1:]}


def previews(oracle, wefti, limit=SAMPLE_CHARS):
    """Cut two texts to one window that shows their first difference. None stays None.

    The window starts at the first character if the difference is well inside the limit.
    Otherwise the window starts shortly before the difference, after a "…" mark.
    """
    start = 0
    if oracle is not None and wefti is not None and max(len(oracle), len(wefti)) > limit:
        common = len(os.path.commonprefix((oracle, wefti)))
        context = limit // 4
        if common >= limit - context:
            start = common - context

    def cut(text):
        if text is None:
            return None
        return ("…" + text[start:] if start else text)[:limit]

    return cut(oracle), cut(wefti)


def mapping_sample(oracle, wefti, label):
    """Sample the first differing keys of two maps that have text values."""
    sample = {"only_oracle": [], "only_wefti": [], "changed": []}
    differing = sorted(key for key in oracle.keys() | wefti.keys() if oracle.get(key) != wefti.get(key))
    for key in differing[:SAMPLE_ENTRIES]:
        name = key[:SAMPLE_CHARS]
        if key not in wefti:
            sample["only_oracle"].append(name)
        elif key not in oracle:
            sample["only_wefti"].append(name)
        else:
            before, after = previews(oracle[key], wefti[key])
            sample["changed"].append({label: name, "oracle": before, "wefti": after})
    return sample


def json_sample(oracle, wefti):
    """Sample the first differing JSON paths. A null preview means that the path is absent."""
    found = []

    def text(value):
        return None if value is _MISSING else json.dumps(value, sort_keys=True)

    def walk(before, after, path):
        if len(found) >= SAMPLE_ENTRIES or before == after:
            return
        if isinstance(before, dict) and isinstance(after, dict):
            for key in sorted(before.keys() | after.keys()):
                walk(before.get(key, _MISSING), after.get(key, _MISSING), f"{path}.{key}")
        elif isinstance(before, list) and isinstance(after, list):
            for index in range(max(len(before), len(after))):
                walk(before[index] if index < len(before) else _MISSING,
                     after[index] if index < len(after) else _MISSING, f"{path}[{index}]")
        else:
            left, right = previews(text(before), text(after))
            found.append({"path": path[:SAMPLE_CHARS], "oracle": left, "wefti": right})

    walk(oracle, wefti, "$")
    return found


def ninja_sample(oracle, wefti):
    """Sample the differing fields of canonical Ninja edges, matched by their outputs."""
    before, after = [{" ".join(row["outputs"] + row["implicit_outputs"]): row for row in rows}
                     for rows in (oracle, wefti)]
    differing = []
    for name in sorted(before.keys() | after.keys()):
        rows = before.get(name), after.get(name)
        if rows[0] == rows[1]:
            continue
        # An edge that only one lane has is identified by its command.
        fields = (["command"] if None in rows
                  else [field for field in sorted(rows[0]) if rows[0][field] != rows[1].get(field)])
        differing.extend((name, field, rows) for field in fields)

    sample = {"only_oracle": [], "only_wefti": []}
    for name, field, rows in differing[:SAMPLE_NINJA_EDGES]:
        label = f"{name[:70]} {field}: "
        values = [None if row is None else
                  row[field] if isinstance(row[field], str) else json.dumps(row[field])
                  for row in rows]
        for side, value in zip(sample, previews(*values, SAMPLE_CHARS - len(label))):
            if value is not None:
                sample[side].append(label + value)
    return sample


def l1_diff_sample(differences, oracle, candidate):
    """Show a bounded part of each L1 artifact that differs."""
    sample = {}
    if "cache" in differences:
        sample["cache"] = mapping_sample(oracle.get("cache", {}), candidate.get("cache", {}), "key")
    if "codemodel" in differences:
        sample["codemodel"] = json_sample(oracle.get("codemodel", _MISSING),
                                          candidate.get("codemodel", _MISSING))
    if "ninja" in differences:
        sample["ninja"] = ninja_sample(oracle.get("ninja", []), candidate.get("ninja", []))
    if "stderr" in differences:
        before, after = previews(oracle["stderr"], candidate["stderr"], SAMPLE_STDERR_CHARS)
        sample["stderr"] = {"oracle": before, "wefti": after}
    return sample


def install_sample(oracle, wefti):
    """Show a bounded set of the installed paths that differ."""
    before, after = [{entry["path"]: json.dumps({key: value for key, value in entry.items() if key != "path"},
                                                sort_keys=True)
                      for entry in entries}
                     for entries in (oracle, wefti)]
    return mapping_sample(before, after, "path")


def evaluate(project, root, args, envs, tool_paths):
    # Samples contain project content. A sealed holdout record must not have them.
    details = project["split"] == "dev" or args.show_holdout_details
    result ={"name": project["name"], "split": project["split"], "levels": {},
              "commands": {"clone": [], "oracle": {}, "wefti": {}}}
    levels, log = result["levels"], result["commands"]
    seed = root / "checkout"
    clone_env = {**clean_environment(), "GIT_TERMINAL_PROMPT": "0",
                 "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_SYSTEM": os.devnull}
    if not clone(project, seed, args.clone_timeout, clone_env, log["clone"]):
        last = log["clone"][-1]
        # Git messages are not CMake diagnostics.
        result["failure_category"] = ("clone-timeout" if last["error"]
                                      else classify(last, "source", diagnostics=False))
        return result

    run = root / "run"
    run.mkdir()
    oracle_dir, wefti_dir = root / "oracle-run", root / "wefti-run"
    oracle_env, wefti_env = [{**env, "HOME": str(run / "home"),
                              "XDG_CACHE_HOME": str(run / "home/.cache")}
                             for env in envs]
    shutil.copytree(seed, run / "src", symlinks=True)
    oracle, oracle_errors, oracle_norm = configure_lane(
        run, args, oracle_env, tool_paths[0], log["oracle"]
    )
    if oracle is None:
        levels["L1"] = "oracle-red"
        result["failure_category"] = "oracle-red"
        return result
    if oracle_errors:
        levels["L1"] = "unavailable"
        result["failure_category"] = "evaluation"
        return result
    run.rename(oracle_dir)
    run.mkdir()
    seed.rename(run / "src")
    candidate, candidate_errors, candidate_norm = configure_lane(
        run, args, wefti_env, tool_paths[1], log["wefti"]
    )
    result["configure_usable"] = candidate is not None and not candidate_errors
    if candidate is None:
        levels["L1"] = "fail"
        result["failure_category"] = classify(log["wefti"]["L1"], "configure")
        return result
    differences = sorted(key for key, value in oracle.items() if candidate.get(key) != value)
    if candidate_errors or differences:
        levels["L1"] = "fail"
        result["l1_differences"] = differences
        if (not candidate_errors and REPEAT_ARTIFACTS & set(differences)
                and oracle_unstable(run, wefti_dir, project["commit"], differences, oracle, candidate, args,
                                    oracle_env, tool_paths[0], clone_env, log)):
            levels["L1"] = result["failure_category"] = "oracle-unstable"
            return result
        if details and differences:
            result["l1_diff_sample"] = l1_diff_sample(differences, oracle, candidate)
        category = "generator" if {"codemodel", "ninja"} & set(differences) else "configure"
        result["failure_category"] = classify(
            log["wefti"]["L1"], category,
            diagnostics=candidate.get("stderr") != oracle["stderr"],
        )
        return result
    levels["L1"] = "pass"
    if args.level == "L1":
        return result

    run.rename(wefti_dir)
    if args.generator == "Ninja":
        command = ["ninja", "-C", "build", "-n", "-v"]
        with at_run_path(oracle_dir, run):
            reference = log["oracle"]["L2"] = run_lane_command(command, run, args.timeout, oracle_env)
        if not succeeded(reference):
            levels["L2"] = result["failure_category"] = "oracle-red"
            return result
        with at_run_path(wefti_dir, run):
            dry_run = log["wefti"]["L2"] = run_lane_command(command, run, args.timeout, wefti_env)
        if (not succeeded(dry_run)
                or dry_commands(reference, oracle_norm) != dry_commands(dry_run, candidate_norm)):
            levels["L2"] = "fail"
            result["failure_category"] = (classify(dry_run, "generator")
                                          if not succeeded(dry_run) else "generator")
            return result
        levels["L2"] = "pass"
    if args.level == "L2":
        return result

    reference, failure = run_l3(oracle_dir, run, args, oracle_env, log["oracle"], oracle_norm)
    if failure:
        levels["L3"] = result["failure_category"] = "oracle-red"
        return result
    observed, failure = run_l3(wefti_dir, run, args, wefti_env, log["wefti"], candidate_norm)
    for step, _ in l3_commands(args, run):
        if failure and failure[0] == step:
            category = classify(failure[1], step, diagnostics=False)
        elif reference.get(step) != observed.get(step):
            category = step
        else:
            continue
        levels["L3"] = "fail"
        result["l3_differences"] = [step]
        result["failure_category"] = category
        # A failed install step has no tree to compare.
        if details and step == "install" and not (failure and failure[0] == step):
            result["l3_diff_sample"] = install_sample(reference.get(step, []), observed.get(step, []))
        return result
    levels["L3"] = "pass"
    return result


def setup_paths(root, args):
    stage = args.stage.absolute()
    if not (stage / f"cmake{EXE_SUFFIX}").is_file():
        stage /= "bin"
    oracle = executable(args.oracle)
    tool_paths = [
        {name: executable(oracle if name == "cmake" else oracle.with_name(name + EXE_SUFFIX))
         for name in TOOLS},
        {name: executable(stage / (name + EXE_SUFFIX)) for name in TOOLS},
    ]
    if tool_paths[0]["cmake"].resolve() == tool_paths[1]["cmake"].resolve():
        raise ValueError("The oracle and stage must use different executables.")
    env = clean_environment()
    # Do not expose Cargo or rustc from the host PATH during project evaluation.
    path = os.pathsep.join(entry for entry in env["PATH"].split(os.pathsep) if entry
                           and not any(shutil.which(tool, path=entry) for tool in ("cargo", "rustc")))
    support = support_path(root, path)
    envs = []
    for lane, tools in zip(("oracle", "wefti"), tool_paths):
        if os.name == "nt":
            # Links need extra rights on Windows. Use the installation directory.
            bin_dir = tools["cmake"].parent
        else:
            bin_dir = root / lane
            bin_dir.mkdir()
            for name, path in tools.items():
                (bin_dir / name).symlink_to(path)
        lane_env = {**env, "PATH": os.pathsep.join(map(str, [bin_dir, *support])),
                    "NINJA_STATUS": "[%f/%t] "}
        verify_path(bin_dir, root, args.timeout, lane_env)
        envs.append(lane_env)
        tools.update({name: bin_dir / (name + EXE_SUFFIX) for name in TOOLS})
    if args.generator == "Ninja" and not shutil.which("ninja", path=envs[0]["PATH"]):
        raise ValueError("Ninja is required on PATH.")
    return envs, tool_paths


def shard(value):
    match = re.fullmatch(r"([1-9]\d*)/([1-9]\d*)", value)
    if match and (int(match[1]) <= int(match[2])):
        return int(match[1]), int(match[2])
    raise argparse.ArgumentTypeError("Use a one-based shard K/M with 1 <= K <= M.")


def select_projects(args):
    with args.manifest.open("rb") as file:
        projects = tomllib.load(file)["project"]
    names = set()
    for project in projects:
        validate_pin(project["name"], project["url"], project["commit"])
        key = project["name"].lower()
        if key in names or project["split"] not in {"dev", "holdout"}:
            raise ValueError("The manifest contains a duplicate repository or an invalid split.")
        names.add(key)
    selected = [project for project in projects
                if args.split == "all" or args.split == project["split"]]
    index, count = args.shard
    return selected[index - 1::count][:args.limit]


def summary(results, level):
    rates = {}
    for rung in LEVELS[:LEVELS.index(level) + 1]:
        counts = Counter(result["levels"].get(rung) for result in results)
        passed, eligible = counts["pass"], counts["pass"] + counts["fail"]
        rates[rung] = {"passed": passed, "eligible": eligible,
                       "rate": passed / eligible if eligible else None}
    histogram = Counter(result["failure_category"] for result in results if "failure_category" in result)
    # Only an oracle-green project has this field.
    usable = [result["configure_usable"] for result in results if "configure_usable" in result]
    usability = {"passed": sum(usable), "eligible": len(usable),
                 "rate": sum(usable) / len(usable) if usable else None}
    return {"configure_usability": usability, "pass_rates": rates,
            "failure_categories": dict(sorted(histogram.items()))}


def percent(rate):
    return "—" if rate is None else f"{rate:.1%}"


def markdown(report):
    lines = ["# Unseen corpus results", "",
             "Pass rates use the projects that reached each level and passed the oracle check.", ""]
    for split, data in report.items():
        usability = data["configure_usability"]
        lines.extend((f"## {split}", "",
                      f'Configure usability: {usability["passed"]} of {usability["eligible"]} '
                      f'oracle-green projects ({percent(usability["rate"])}).', "",
                      "| Level | Passed | Eligible | Pass rate |",
                      "| --- | ---: | ---: | ---: |"))
        for level, stats in data["pass_rates"].items():
            lines.append(f'| {level} | {stats["passed"]} | {stats["eligible"]} | '
                         f'{percent(stats["rate"])} |')
        lines.extend(("", "### Failure categories", ""))
        lines.extend(f"- {category} ({count})" for category, count in data["failure_categories"].items())
        if not data["failure_categories"]:
            lines.append("None.")
        if "projects" in data:
            lines.extend(("", "### Projects", ""))
            for result in data["projects"]:
                status = ", ".join(f"{level} {state}" for level, state in result["levels"].items())
                lines.append(f'- `{result["name"]}` — {status or result["failure_category"]}')
        lines.append("")
    return "\n".join(lines)


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=CORPUS / "unseen.toml")
    parser.add_argument("--split", choices=("dev", "holdout", "all"), default="dev")
    parser.add_argument("--limit", type=int, help="Limit the number of projects after sharding.")
    parser.add_argument("--shard", type=shard, default=(1, 1))
    parser.add_argument("--stage", type=Path, required=True)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--level", choices=LEVELS, default="L1")
    parser.add_argument("--generator", choices=GENERATORS, default="Ninja")
    parser.add_argument("--arch", help="Set the platform (-A) for a Visual Studio generator.")
    parser.add_argument("--config", default="Debug", help="Configuration for a multi-config generator.")
    parser.add_argument("--timeout", type=int, default=120, help="Set the time limit per command in seconds.")
    parser.add_argument("--clone-timeout", type=int,
                        help="Set the time limit per Git command. Default: max(--timeout, 240).")
    parser.add_argument("--out-json", type=Path, required=True)
    parser.add_argument("--out-md", type=Path, required=True)
    parser.add_argument("--show-holdout-details", action="store_true", help="Include holdout project details.")
    args = parser.parse_args(argv)
    if args.clone_timeout is None:
        args.clone_timeout = max(args.timeout, 240)
    if min(args.timeout, args.clone_timeout) <= 0 or (args.limit is not None and args.limit <= 0):
        parser.error("Use positive values for --timeout, --clone-timeout, and --limit.")
    if args.arch and not args.generator.startswith("Visual Studio"):
        parser.error("Use --arch only with a Visual Studio generator.")
    if args.level == "L2" and args.generator != "Ninja":
        parser.error("L2 requires the Ninja generator.")
    if args.out_json.resolve() == args.out_md.resolve():
        parser.error("Specify separate JSON and Markdown output files.")
    return parser, args


def main():
    parser, args = parse_args()
    results = {split: [] for split in ("dev", "holdout") if args.split in (split, "all")}
    try:
        projects = select_projects(args)
        if not projects:
            raise ValueError("The selection contains no projects.")
        with tempfile.TemporaryDirectory(prefix="wefti-unseen-tools-", dir=SCRATCH) as directory:
            envs, tool_paths = setup_paths(Path(directory).resolve(), args)
            for project in projects:
                split = project["split"]
                details = split == "dev" or args.show_holdout_details
                if details:
                    print(f'Evaluate {project["name"]}.', flush=True)
                with tempfile.TemporaryDirectory(prefix="wefti-unseen-project-", dir=SCRATCH) as work:
                    try:
                        result = evaluate(project, Path(work).resolve(), args, envs, tool_paths)
                    except (OSError, KeyError, TypeError, ValueError) as error:
                        result = {"name": project["name"], "levels": {},
                                  "failure_category": "evaluation", "error": str(error)}
                if not details:
                    public = ("levels", "failure_category", "configure_usable")
                    result = {key: result[key] for key in public if key in result}
                results[split].append(result)

        report = {split: summary(rows, args.level) for split, rows in results.items()}
        for split, rows in results.items():
            if split == "dev" or args.show_holdout_details:
                report[split]["projects"] = rows
        write_json(args.out_json, report)
        args.out_md.parent.mkdir(parents=True, exist_ok=True)
        args.out_md.write_text(markdown(report), encoding="utf-8")
        print(json.dumps({split: summary(rows, args.level) for split, rows in results.items()},
                         sort_keys=True))
    except (OSError, KeyError, TypeError, ValueError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
