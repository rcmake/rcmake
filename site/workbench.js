/* Wefti command workbench. Real commands, flags, and output. Updated for wefti 0.4.0. MIT OR Apache-2.0. */

import { copyWithFeedback, escapeHtml, initRovingGroup, initSegPill } from "./app.js";

/* These output excerpts come from small CMake projects. Temporary project paths are shown as ~/demo. */
const GROUPS = {
  explain: [
    {
      id: "why", icon: "i-route", name: "explain --why-rebuilt",
      cmd: "wefti explain --why-rebuilt -B build",
      flags: [["--why-rebuilt", "Compare the last two configure receipts"], ["-B <dir>", "Build directory"], ["--json", "wefti-explain-v1 output"]],
      out: `Configure
  - The last configure ran the listfiles and replayed the parts that did not change.
  - The generation ran in full.
  - Listfiles changed
      changed  ~/demo/src/net/CMakeLists.txt

Build
  - Ninja gave 5 reasons
      src/net/CMakeFiles/net_core.dir/net.cpp.o is dirty
      src/app/CMakeFiles/app.dir/main.cpp.o is dirty
      src/net/libnet_core.a is dirty`,
      marks: [["^(Configure|Build)$", "hi"], ["\\bchanged\\b(?=  )", "warn"], ["is dirty$", "dim"]]
    },
    {
      id: "target", icon: "i-explain", name: "explain <target>",
      cmd: "wefti explain app -B build --define USE_TLS",
      flags: [["--define <name>", "Trace one definition"], ["--flag <flag>", "Trace a compile flag"], ["--include <dir>", "Trace an include directory"], ["--dep <target>", "Find the link path"], ["--config <cfg>", "Pick a configuration"], ["--var", "Treat the name as a variable"]],
      out: `USE_TLS (in "-DUSE_TLS") <- target_compile_definitions at src/net/CMakeLists.txt:2 via app ->
  PRIVATE net_core
app (EXECUTABLE)
  At src/app/CMakeLists.txt:1 (add_executable)
  Configuration (default)
    Compile definition  -DUSE_TLS
      app -> PRIVATE net_core
        At src/app/CMakeLists.txt:2 (target_link_libraries)
      At src/net/CMakeLists.txt:2 (target_compile_definitions)`,
      marks: [["^USE_TLS", "hi"], ["^app \\(EXECUTABLE\\)", "hi"], ["At [\\w/.]+:\\d+", "ok"]]
    },
    {
      id: "find", icon: "i-find", name: "explain --find",
      cmd: "wefti explain --find Threads -B build",
      flags: [["--find <pkg>", "How find_package() found it"], ["why-not <pkg>", "Why a package was rejected"], ["--all-candidates", "List every searched file"], ["--fresh", "Ignore the saved trace"]],
      out: `Threads was found.  CMakeLists.txt:4  find_package(Threads REQUIRED)
  Selected <CMAKE_ROOT>/Modules/FindThreads.cmake (module)`,
      marks: [["^Threads was found\\.", "ok"], ["\\(module\\)", "dim"]]
    },
    {
      id: "eval", icon: "i-genex", name: "explain --eval",
      cmd: "wefti explain --eval '$<$<CONFIG:Debug>:-DTRACE>' -B build --config Debug",
      flags: [["--eval '<genex>'", "Evaluate step by step"], ["--target <t>", "Evaluate for a target"], ["--config <cfg>", "Pick a configuration"], ["--lang <lang>", "Pick a language"]],
      out: `$<$<CONFIG:Debug>:-DTRACE>

Debug    -DTRACE
  $<$<CONFIG:Debug>:-DTRACE>                   -DTRACE
    $<CONFIG:Debug>                              1

Depends on: configuration or language`,
      marks: [["^Debug", "hi"], ["-DTRACE$", "ok"], ["\\s1$", "ok"], ["^Depends on:.*", "dim"]]
    },
    {
      id: "targets", icon: "i-list", name: "explain --targets",
      cmd: "wefti explain --targets -B build",
      flags: [["--all", "Include imported and utility targets"], ["--config <cfg>", "Pick a configuration"], ["--json", "Structured output"]],
      out: `NAME      TYPE            DIRECTORY
app       EXECUTABLE      src/app
net_core  STATIC_LIBRARY  src/net`,
      marks: [["^NAME.*", "dim"]]
    },
    {
      id: "diff", icon: "i-diff", name: "diff-config",
      cmd: "wefti diff-config build-debug build-release",
      flags: [["--prepare", "Plant File API queries first"], ["--save <file>", "Write a portable snapshot"], ["--portable", "Normalize paths"], ["--only <sections>", "targets, compile, link, toolchain, packages, cache"], ["--json", "Structured output"]],
      out: `build-debug (wefti 4.5.1, Ninja, compile data complete)
  vs  build-release (wefti 4.5.1, Ninja, compile data complete)

app  [Debug -> Release]
  sources    \${source}/src/app/main.cpp
  flags      + -O3   + -DNDEBUG   - -g
net_core  [Debug -> Release]
  sources    \${source}/src/net/net.cpp
  flags      + -O3   + -DNDEBUG   - -g
Cache
  ~ CMAKE_BUILD_TYPE             Debug -> Release

0 targets added, 0 removed, 2 changed, 0 packages changed, 0 toolchain changes, 1 cache entries changed.`,
      marks: [["\\+ -\\S+", "ok"], ["- -g", "fail"], ["^(app|net_core|Cache)\\b", "hi"], ["^0 targets.*", "dim"]]
    },
    {
      id: "preset", icon: "i-preset", name: "preset show",
      cmd: "wefti preset show release --kind configure",
      flags: [["--kind <kind>", "configure, build, test, package, workflow"], ["--json", "Structured output"], ["--show-secrets", "Show redacted values"], ["-S <dir>", "Source directory"]],
      out: `Preset: release (configure) [enabled]
  Source: CMakePresets.json
  Inherits: base
  Generator: Ninja
  Binary dir: ~/demo/out/release
  Cache variables:
    CMAKE_BUILD_TYPE=Release`,
      marks: [["^Preset: release", "hi"], ["\\[enabled\\]", "ok"]]
    },
    {
      id: "doctor", icon: "i-doctor", name: "doctor",
      cmd: "wefti doctor -B build",
      flags: [["-B <dir>", "Check a build tree for drift"]],
      out: `wefti 0.4.0
Persona: native
Probe cache directory: ~/demo/.wefti-cache
Probe cache mode: read-write
Entries: 18

Build directory: ~/demo/build
CMAKE_C_COMPILER: /usr/bin/cc (/usr/bin/cc, sha256 34129c71a01a)
Drift receipt: CMakeFiles/wefti/toolchain-inputs-v1.json
CMAKE_C_COMPILER: unverified. The baseline was recorded without a compiler identification.
Drift: none found.`,
      marks: [["^Drift: none found\\.", "ok"], ["^wefti 0\\.4\\.0", "hi"], ["unverified\\.", "warn"]]
    }
  ],
  live: [
    {
      id: "watch", icon: "i-eye", name: "watch",
      cmd: "wefti watch --once -B build",
      flags: [["--preset <name>", "Configure with a preset"], ["--build", "Build after each configure"], ["--test", "Run ctest after the build"], ["--interval <ms>", "Poll interval, default 300"], ["--once", "Run one time and exit"], ["-S <dir>", "Source directory"]],
      out: `[watch] Watching 3 files in ~/demo.
-- Configuring done (0.0s)
-- Generating done (0.0s)
-- Build files have been written to: ~/demo/build
[watch] 16:31:57 start -> configured in 35 ms`,
      marks: [["^\\[watch\\]", "hi"], ["configured in \\d+ ms", "ok"], ["^--.*", "dim"]]
    },
    {
      id: "lsp", icon: "i-lsp", name: "lsp", editor: true,
      cmd: "wefti lsp",
      flags: [["VS Code", "editors/vscode"], ["Zed", "editors/zed"], ["Neovim", "stdio client"], ["Cursor and Windsurf", "VS Code extension"]]
    },
    {
      id: "build", icon: "i-bolt", name: "build",
      cmd: "wefti build build",
      flags: [["-j <n>", "Set the maximum number of parallel jobs"], ["-n", "Print commands without running them"], ["-v", "Print full command lines"], ["--profile[=<dir>]", "Write a build trace and summary"]],
      out: `[1/5] Building C object CMakeFiles/demo_test.dir/tests/demo_test.c.o
[2/5] Building C object CMakeFiles/demo_test.dir/src/main.c.o
[3/5] Building C object CMakeFiles/demo.dir/src/main.c.o
[4/5] Linking C executable demo_test
[5/5] Linking C executable demo`,
      marks: [["^\\[\\d+/\\d+\\]", "dim"], ["Linking C executable.*", "ok"]]
    },
    {
      id: "test", icon: "i-check", name: "test",
      cmd: "wefti test build",
      flags: [["-j <n>", "Set the maximum number of parallel tests"], ["--failed", "Run the tests that failed on the last run"], ["--watch", "Rebuild and test when source files change"], ["--repeat-until-fail <n>", "Repeat each test up to n times or until it fails"], ["--slow", "Show the slowest tests and a duration histogram"]],
      out: `PASS 28.03ms demo_test

1 passed, 0 failed, 0 skipped in 0.03s`,
      marks: [["^PASS", "ok"], ["^1 passed", "ok"]]
    },
    {
      id: "profile", icon: "i-flame", name: "--profile",
      cmd: "wefti -S . -B build --profile",
      flags: [["--profile[=<dir>]", "flamegraph.html, trace.json, stacks.folded"]],
      out: `-- Configuring done (0.1s)
-- Generating done (0.0s)
wefti profile: 100.2 ms invocation wall time, 1021 commands
Most time: execute_process (5 calls, 65.3 ms, 71.9%).

Phases
  Inclusive        Self % of total    Calls  Phase
    85.0 ms     <0.1 ms      93.5%        1  eval
     5.9 ms      5.9 ms       6.5%        1  generate`,
      marks: [["^wefti profile:.*", "hi"], ["^Most time:.*", "warn"], ["^--.*", "dim"]]
    },
    {
      id: "rich", icon: "i-flag", name: "--diagnostics=rich",
      cmd: "wefti -S . -B build --diagnostics=rich",
      flags: [["--diagnostics=rich", "Point at the source line"], ["--diagnostics=cmake", "Keep the CMake format"]],
      out: `Error[CMake.FatalError]: By not providing "FindZstdX.cmake" in CMAKE_MODULE_PATH this project has
  asked CMake to find a package configuration file provided by "ZstdX", but CMake did not find one.
  ╭─▶ CMakeLists.txt:3:1 (find_package)
  │
3 │ find_package(ZstdX REQUIRED)
  │ ^^^^^^^^^^^^
  = help: Run 'wefti explain why-not ZstdX' to see searched paths, or pass -DZstdX_DIR=<dir> /
    -DCMAKE_PREFIX_PATH=<prefix>.`,
      marks: [["^Error\\[[^\\]]+\\]", "fail"], ["\\^+", "fail"], ["= help:.*", "ok"]]
    }
  ],
  quality: [
    {
      id: "lint-diff", icon: "i-wand", name: "lint --diff",
      cmd: "wefti lint --diff",
      flags: [["--fix", "Apply safe fixes"], ["--unsafe-fixes", "Also apply unsafe fixes"], ["--dry-run", "Count fixes only"], ["--diff", "Print fixes as a diff"], ["--sarif", "SARIF 2.1.0 for code scanning"], ["--deny-warnings", "Exit 1 on warnings"], ["--list-rules", "Print the 12 rules"]],
      out: `Would fix 4 findings (4 safe, 0 unsafe) in 1 file; 1 would remain.
--- a/CMakeLists.txt
+++ b/CMakeLists.txt
@@ -1,7 +1,7 @@
-cmake_minimum_required(VERSION 3.28 FATAL_ERROR)
+cmake_minimum_required(VERSION 3.28)
 project(lintdemo C)
-file(GLOB SRCS src/*.c)
+file(GLOB SRCS CONFIGURE_DEPENDS src/*.c)
 add_library(core \${SRCS})
-target_link_libraries(core LINK_PUBLIC m)
+target_link_libraries(core PUBLIC m)
 if(\${USE_FAST})
-endif(\${USE_FAST})
+endif()`
    },
    {
      id: "lint", icon: "i-flag", name: "lint",
      cmd: "wefti lint",
      flags: [["--deny-warnings", "Exit 1 on warnings"], ["--sarif", "SARIF 2.1.0 output"], ["--list-rules", "Print the 12 rules"]],
      out: `CMakeLists.txt:1:37: note[redundant-fatal-error]: FATAL_ERROR in cmake_minimum_required() is ignored by CMake 2.6 and later.
  help: Remove FATAL_ERROR.
CMakeLists.txt:3:1: warning[glob-without-configure-depends]: file(GLOB) variable 'SRCS' feeds a build target without CONFIGURE_DEPENDS.
  help: List source files explicitly, or add CONFIGURE_DEPENDS to file(GLOB).
CMakeLists.txt:5:28: warning[deprecated-link-scope]: LINK_PUBLIC is a legacy target_link_libraries() keyword (CMP0023).
  help: Use PUBLIC instead of LINK_PUBLIC.`
    },
    {
      id: "fmt", icon: "i-align", name: "fmt --diff",
      cmd: "wefti fmt --diff",
      flags: [["--check", "Exit 1 if a file needs formatting"], ["--diff", "Print a unified diff"], ["--stdin", "Format standard input"]],
      out: `--- a/CMakeLists.txt
+++ b/CMakeLists.txt
@@ -1,8 +1,8 @@
 cmake_minimum_required(VERSION 3.28)
 PROJECT(fmtdemo C)
-add_library(core   lib/core.c)
+add_library(core lib/core.c)
 if(WIN32)
-Target_Compile_Definitions(core PRIVATE  WIN=1)
+  Target_Compile_Definitions(core PRIVATE WIN=1)
 endif()`
    },
    {
      id: "modernize", icon: "i-wand", name: "modernize --diff",
      cmd: "wefti modernize --diff",
      flags: [["--diff", "Show the proposed patch"], ["--apply", "Apply changes after verification"], ["--rule <id>", "Select a rewrite rule"], ["--allow-behavior-change", "Allow rules that can change the configuration"]],
      out: `--- a/CMakeLists.txt
+++ b/CMakeLists.txt
@@ -1,4 +1,4 @@
 cmake_minimum_required(VERSION 3.28)
 project(legacy C)
-add_definitions(-DTRACE)
+add_compile_definitions(TRACE)
 add_executable(app main.c)`
    },
    {
      id: "unused", icon: "i-unused", name: "unused",
      cmd: "wefti unused -B build",
      flags: [["--only <groups>", "packages, links, vars"], ["--sarif", "SARIF 2.1.0 output"], ["--deny", "Exit 1 on findings"], ["--json", "wefti-unused-v1 output"]],
      out: `CMakeLists.txt:9: duplicate link: core links shim more than once (PRIVATE).
CMakeLists.txt:9: empty interface link: core links the INTERFACE library shim, which has no usage requirements.
2 findings.`,
      marks: [["(duplicate link|empty interface link)", "warn"], ["^2 findings\\.", "hi"]]
    },
    {
      id: "graph", icon: "i-graph", name: "graph",
      cmd: "wefti graph -B build",
      flags: [["--target <name>", "One target and its deps"], ["--reverse", "Show dependents"], ["--format <f>", "tree, dot, mermaid, json"], ["--highlight-public-bloat", "Links that could be PRIVATE"], ["--check-headers", "Read public headers"], ["--cycles-only", "Show only cycles"]],
      out: `app (executable)
└── net_core (PRIVATE, static library)
    └── Threads::Threads (PUBLIC, imported interface library)

Deepest chain (2): app -> net_core -> Threads::Threads`,
      marks: [["^app", "hi"], ["\\((PRIVATE|PUBLIC)", "ok"], ["^Deepest chain.*", "dim"]]
    },
    {
      id: "mermaid", icon: "i-graph", name: "graph --format",
      cmd: "wefti graph -B build --format mermaid",
      flags: [["--format mermaid", "Paste into Markdown"], ["-o <file>", "Write to a file"]],
      out: `flowchart LR
  n0["Threads::Threads"]
  n1["app"]
  n2["net_core"]
  n1 -.-> n2
  n2 ==> n0`,
      marks: [["^flowchart LR", "hi"], ["(-\\.->|==>)", "ok"]]
    },
    {
      id: "new", icon: "i-spark", name: "new",
      cmd: "wefti new demo --lang c --test",
      flags: [["--exe", "Create an executable project"], ["--lib", "Create a static library project"], ["--lang c|cxx", "Select C or C++"], ["--test", "Add a test and enable CTest"], ["--no-preset", "Skip the Ninja presets"]],
      out: `Created project in ~/demo.`,
      marks: [["^Created project", "ok"]]
    },
    {
      id: "add", icon: "i-package", name: "add",
      cmd: "wefti add --find Threads --target demo --link Threads::Threads",
      flags: [["--find <package>", "Add a find_package() call"], ["--target <target>", "Select the target that uses the dependency"], ["--link <library>", "Select the library to link"], ["--dry-run", "Show the proposed CMakeLists.txt"]],
      out: `Added Threads to demo.`,
      marks: [["^Added Threads", "ok"]]
    }
  ],
  ops: [
    {
      id: "verify", icon: "i-verify", name: "verify",
      cmd: "wefti verify --oracle ../tools/cmake -- -S . -G Ninja",
      flags: [["--oracle <path>", "Your CMake 4.5.1 binary"], ["--timeout <s>", "Default 600"], ["--json", "Structured verdict"], ["-- <args>", "Configure arguments for both tools"]],
      out: `wefti verify: staging source
wefti verify: running oracle configure
wefti verify: running wefti configure
wefti verify: comparing artifacts
wefti verify: parity (exit 0)
  oracle: 4.5.1 (~/demo/tools/cmake)
  wefti: cmake version 4.5.1 (wefti 0.4.0) (~/demo/tools/wefti/bin/wefti, compat persona)
  generator: Ninja
  timing (single paired observation, order: oracle -> wefti): oracle 1192.9 ms, wefti 360.4 ms (3.31x)
  configure: equal (1 compared, 0 diff)
  codemodel: equal (3 compared, 0 diff)
  cache: equal (124 compared, 0 diff)
    note: Ignored 1 documented volatile cache entries (CMAKE_EDIT_COMMAND, *_GUID_CMAKE).
  compile_commands: equal (1 compared, 0 diff)
  ninja_dry_run: equal (2 compared, 0 diff)`,
      marks: [["parity \\(exit 0\\)", "ok"], [": equal", "ok"], ["^wefti verify: (staging|running|comparing).*", "dim"]]
    },
    {
      id: "cache", icon: "i-cache", name: "cache status",
      cmd: "wefti cache status",
      flags: [["status", "Show size, entry counts, and remote settings"], ["dir", "Print the directory"], ["clear", "Remove entries"], ["export <file>", "Write an archive"], ["import <file>", "Restore an archive"], ["--sha256 <hex>", "Verify the archive digest on import"]],
      out: `Cache directory: ~/demo/.wefti-cache
Size: 46946 bytes
Entries: 18
Blobs: 2
remote:
  backend: off
  offline: no`,
      marks: [["^Entries: \\d+", "ok"]]
    },
    {
      id: "cache-remote", icon: "i-cache", name: "cache remote",
      cmd: "wefti cache remote",
      flags: [["remote", "Show settings and test the connection"], ["pull", "Restore a remote archive"], ["push", "Save verified entries to a remote archive"]],
      out: `remote:
  backend: off
  offline: no
  probe: No remote cache is configured.`,
      marks: [["^remote:", "hi"], ["No remote cache is configured\\.", "dim"]]
    },
    {
      id: "sbom", icon: "i-json", name: "sbom",
      cmd: "wefti sbom build --format cyclonedx | head -n 8",
      flags: [["--format spdx|cyclonedx", "Select a software bill of materials format"], ["--output <file>", "Write the report to a file"], ["--source <dir>", "Select the source directory"]],
      out: `{
  "$schema" : "https://cyclonedx.org/schema/bom-1.6.schema.json",
  "bomFormat" : "CycloneDX",
  "components" :
  [
    {
      "bom-ref" : "fetch-0000",
      "name" : "Threads",`,
      marks: [["\"CycloneDX\"", "hi"], ["\"Threads\"", "ok"]]
    },
    {
      id: "audit", icon: "i-verify", name: "audit",
      cmd: "wefti audit build",
      flags: [["--source <dir>", "Select the source directory"], ["--json", "Write a JSON report"], ["--osv", "Query OSV for known vulnerabilities"]],
      out: `Audit found 0 errors and 0 warnings.`,
      marks: [["0 errors and 0 warnings", "ok"]]
    },
    {
      id: "env", icon: "i-terminal", name: "env",
      cmd: "wefti env",
      flags: [["--json", "Write the environment as JSON"], ["--shell <shell>", "Print shell commands to set the environment"], ["--arch <arch>", "Select the target architecture on Windows"], ["-- <command>", "Run a command with the detected environment"]],
      out: `CC=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
CXX=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang++
DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
MAKE=/usr/bin/make
NINJA=/opt/homebrew/bin/ninja
SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk`,
      marks: [["^[A-Z_]+=", "hi"]]
    },
    {
      id: "shim", icon: "i-shim", name: "shim",
      cmd: "wefti shim enable",
      flags: [["enable", "Create cmake, ctest, cpack, ccmake"], ["disable", "Remove only Wefti shims"], ["status", "Show what runs as cmake"], ["--dir <path>", "Pick the shim directory"], ["--write-rc", "Add PATH to your shell startup file"]],
      out: `Enabled 4 shims in ~/.local/share/wefti/shims.
They run ~/.local/bin/wefti.
Run this command to use the shims.
export PATH="~/.local/share/wefti/shims:$PATH"`,
      marks: [["^Enabled 4 shims", "ok"], ["^export PATH.*", "hi"]]
    },
    {
      id: "update", icon: "i-update", name: "self-update",
      cmd: "wefti self-update --check",
      flags: [["--check", "Compare versions, change nothing"], ["--version <v>", "Install a given release"], ["--force", "Reinstall the same version"]],
      out: `Current version  0.4.0
Latest version   0.4.0
Wefti is up to date.`,
      marks: [["^Current version.*", "hi"], ["^Wefti is up to date\\.$", "ok"]]
    },
    {
      id: "oracle", icon: "i-terminal", name: "WEFTI_ORACLE_MODE",
      cmd: "WEFTI_ORACLE_MODE=1 cmake -S . -B build",
      flags: [["WEFTI_ORACLE_MODE=1", "Compatibility persona, no native extras"], ["WEFTI_PROBE_CACHE=on", "Keep the probe cache in this mode"]],
      out: `-- The CXX compiler identification is AppleClang 21.0.0.21000401
-- Detecting CXX compiler ABI info
-- Detecting CXX compiler ABI info - done
-- Check for working CXX compiler: /usr/bin/c++ - skipped
-- Detecting CXX compile features
-- Detecting CXX compile features - done
-- Performing Test CMAKE_HAVE_LIBC_PTHREAD
-- Performing Test CMAKE_HAVE_LIBC_PTHREAD - Success
-- Found Threads: TRUE
-- Configuring done (1.1s)
-- Generating done (0.0s)
-- Build files have been written to: ~/demo/build`,
      marks: [["^-- Build files.*", "ok"]]
    }
  ]
};

const DIFF_MARKS = [["^\\+(?!\\+\\+).*", "ok"], ["^-(?!--).*", "fail"], ["^(@@.*|---.*|\\+\\+\\+.*)", "dim"], ["^Would fix.*", "hi"]];
const LINT_MARKS = [["warning\\[[^\\]]+\\]", "warn"], ["note\\[[^\\]]+\\]", "hi"], ["^  help:.*", "ok"]];

/* Escape a line, then wrap the first match of each mark in a colored span. Marks never overlap a span they already made. */
function paint(line, marks) {
  let html = escapeHtml(line);
  for (const [src, cls] of marks) {
    const re = new RegExp(src);
    const plain = line.match(re);
    if (!plain) continue;
    const esc = escapeHtml(plain[0]);
    const at = html.indexOf(esc);
    if (at < 0 || html.lastIndexOf("<span", at) > html.lastIndexOf("</span>", at)) continue;
    html = `${html.slice(0, at)}<span class="bo-${cls}">${esc}</span>${html.slice(at + esc.length)}`;
  }
  return html;
}

function outputHtml(item) {
  const marks = [...(item.marks || []), ...(/^[-+@]{3}|^Would fix/m.test(item.out) ? DIFF_MARKS : []), ...(/(warning|note)\[/.test(item.out) ? LINT_MARKS : [])];
  return item.out.split("\n").map((line, i) => `<span class="wb-line" style="--i:${Math.min(i, 14)}">${paint(line, marks) || " "}</span>`).join("\n");
}

function editorHtml() {
  const ln = (n, code, cls = "") => `<span class="ed-row${cls ? ` ${cls}` : ""}"><span class="ed-ln">${n}</span><span class="ed-code">${code}</span></span>`;
  return `<div class="wb-editor" aria-label="wefti-lsp in an editor showing an evaluated hover, target completion, and a dimmed inactive branch">`
    + `<div class="wb-editor-tab"><svg class="i" aria-hidden="true"><use href="#i-module"/></svg>CMakeLists.txt</div>`
    + ln(3, '<span class="tk-cmd">set</span>(<span class="tk-var is-hover">CMAKE_CXX_STANDARD</span> 20)')
    + `<span class="wb-pop wb-hover" style="--i:1"><b>CMAKE_CXX_STANDARD</b> = "20"<span>normal variable, set at CMakeLists.txt:3</span></span>`
    + ln(4, '<span class="tk-cmd">find_package</span>(Threads REQUIRED)')
    + ln(5, '<span class="tk-cmd">target_link_libraries</span>(app PRIVATE n<span class="tk-caret"></span>)')
    + `<span class="wb-pop wb-complete" style="--i:3"><span class="is-on"><svg class="i" aria-hidden="true"><use href="#i-cube"/></svg>net_core<em>STATIC_LIBRARY</em></span><span><svg class="i" aria-hidden="true"><use href="#i-cube"/></svg>net_tests<em>EXECUTABLE</em></span></span>`
    + ln(6, '<span class="tk-cmd">if</span>(WIN32)', "is-dim")
    + ln(7, '  <span class="tk-cmd">target_compile_definitions</span>(app PRIVATE WIN=1)', "is-dim")
    + ln(8, '<span class="tk-cmd">endif</span>()')
    + "</div>";
}

function flagsHtml(flags) {
  return (flags || []).map(([f, d], i) => `<li style="--i:${i}" title="${escapeHtml(d)}"><code>${escapeHtml(f)}</code><span>${escapeHtml(d)}</span></li>`).join("");
}

function listHtml(group, activeId) {
  return GROUPS[group].map((c) => `<button type="button" role="tab" class="wb-item" aria-selected="${c.id === activeId}" data-wb-cmd="${c.id}"${c.id === activeId ? "" : ' tabindex="-1"'}><svg class="i" aria-hidden="true"><use href="#${c.icon}"/></svg><span class="wb-item-name">${escapeHtml(c.name)}</span></button>`).join("");
}

function init(doc) {
  const groups = doc.getElementById("wb-groups");
  const list = doc.getElementById("wb-list");
  const panel = doc.getElementById("wb-panel");
  const cmdEl = doc.getElementById("wb-cmd");
  const flagsEl = doc.getElementById("wb-flags");
  const outEl = doc.getElementById("wb-out");
  const copy = doc.getElementById("wb-copy");
  if (!groups || !list || !panel || !cmdEl || !flagsEl || !outEl) return;
  let group = "explain";
  let current = GROUPS.explain[0];

  const show = (item) => {
    current = item;
    list.querySelectorAll("[data-wb-cmd]").forEach((b) => {
      const on = b.dataset.wbCmd === item.id;
      b.setAttribute("aria-selected", String(on));
      b.tabIndex = on ? 0 : -1;
    });
    cmdEl.innerHTML = `<span class="term-prompt">$ </span><span data-line>${escapeHtml(item.cmd)}</span>`;
    flagsEl.innerHTML = flagsHtml(item.flags);
    if (item.editor) {
      outEl.hidden = true;
      let ed = panel.querySelector(".wb-editor");
      if (ed) ed.remove();
      outEl.insertAdjacentHTML("afterend", editorHtml());
    } else {
      panel.querySelector(".wb-editor")?.remove();
      outEl.hidden = false;
      outEl.innerHTML = outputHtml(item);
    }
    panel.classList.remove("is-typing");
    void panel.offsetWidth;
    panel.classList.add("is-typing");
  };

  const setGroup = (id) => {
    if (!GROUPS[id]) return;
    group = id;
    groups.querySelectorAll("[data-wb-group]").forEach((b) => {
      const on = b.dataset.wbGroup === id;
      b.setAttribute("aria-selected", String(on));
      b.tabIndex = on ? 0 : -1;
    });
    list.innerHTML = listHtml(id, GROUPS[id][0].id);
    show(GROUPS[id][0]);
  };

  initSegPill(groups);
  initRovingGroup(groups, "[data-wb-group]", (b) => { if (b.dataset.wbGroup !== group) setGroup(b.dataset.wbGroup); });
  initRovingGroup(list, "[data-wb-cmd]", (b) => {
    const item = GROUPS[group].find((c) => c.id === b.dataset.wbCmd);
    if (item && item !== current) show(item);
  });
  copy?.addEventListener("click", () => copyWithFeedback(copy, current.cmd, "Copy", cmdEl));
  list.innerHTML = listHtml(group, current.id);
  outEl.innerHTML = outputHtml(current);
  flagsEl.innerHTML = flagsHtml(current.flags);
}

if (typeof document !== "undefined") init(document);
