/* wefti home page controller. MIT OR Apache-2.0. */

import { copyWithFeedback, escapeHtml, formatMiB, formatNumber, initRovingGroup, initSegPill, isPreFreezeGate, loadBenchmarkData, loadLatestData, normalizeStatus, revealScan, statusHtml } from "./app.js";
import { GIANT_VIEWS, WORKLOAD_GROUP_LABELS, chartLegendHtml, footprintRows, footprintSvg, formatSpeed, giantChartRows, giantViewNote, giantViewRows, giantViewSvg, isMeasured, mountChart, noopChartRows, normalizeGiants, osStripsHtml, pairedBarsSvg, peerScenarioRows, peerScenarios, speedupBars, speedupStripSvg, statRow, statTile, workloadChartRows } from "./charts.js";
import { countUpScan, createMotionController, prefersReducedMotion } from "./motion.js";
import { initPipeline } from "./pipeline.js";

const RACE_MODES = {
  warm: {
    cmakeCmd: '<span class="term-prompt">$ </span>cmake -S . -B build-2 -G Ninja',
    weftiCmd: '<span class="term-prompt">$ </span>wefti -S . -B build-2 -G Ninja',
    lines: [
      "-- The CXX compiler identification is AppleClang",
      "-- Configuring done",
      "-- Generating done"
    ],
    caption: "Synthetic project, fresh build tree, warm probe cache.",
    key: "warmProbeSpeedup",
    kind: "ratio"
  },
  leaf: {
    cmakeCmd: '<span class="term-out"># edit src/net/CMakeLists.txt</span>\n<span class="term-prompt">$ </span>cmake -S . -B build',
    weftiCmd: '<span class="term-out"># edit src/net/CMakeLists.txt</span>\n<span class="term-prompt">$ </span>wefti -S . -B build',
    lines: [
      "-- Configuring done",
      "-- Generating done"
    ],
    caption: "",
    key: "incrementalLeafP95Ms",
    kind: "leaf"
  },
  cold: {
    cmakeCmd: '<span class="term-prompt">$ </span>rm -rf build &amp;&amp; cmake -S . -B build -G Ninja',
    weftiCmd: '<span class="term-prompt">$ </span>rm -rf build &amp;&amp; wefti -S . -B build -G Ninja',
    lines: [
      "-- The C compiler identification is AppleClang",
      "-- Configuring done",
      "-- Generating done"
    ],
    caption: "",
    key: "coldConfigureSpeedup",
    kind: "ratio"
  }
};

const DEFAULT_PLATFORMS = [
  { id: "macos-arm64", name: "macOS arm64", toolchain: "AppleClang with Ninja, Unix Makefiles, and Xcode", suitesTotal: 371, suitesPassed: null, status: "pending" },
  { id: "linux-x86_64", name: "Linux x86_64", toolchain: "GCC and Clang with Ninja and Unix Makefiles", suitesTotal: 362, suitesPassed: null, status: "pending" },
  { id: "windows-x86_64", name: "Windows x86_64", toolchain: "MSVC with Ninja, NMake Makefiles, Visual Studio 17, and Visual Studio 18", suitesTotal: 366, suitesPassed: null, status: "pending" }
];

function initTerminal(doc) {
  const tabs = doc.getElementById("install-tabs");
  const copyBtn = doc.getElementById("term-copy-btn");
  if (!tabs) return;
  let active = "install";
  initRovingGroup(tabs, "[data-term-tab]", (btn) => {
    active = btn.dataset.termTab;
    tabs.querySelectorAll("[data-term-tab]").forEach((b) => {
      const on = b.dataset.termTab === active;
      b.setAttribute("aria-selected", String(on));
      const p = doc.getElementById(`panel-${b.dataset.termTab}`);
      if (!p) return;
      p.hidden = !on;
      if (on) { p.classList.add("is-fading"); requestAnimationFrame(() => p.classList.remove("is-fading")); }
    });
    const bird = tabs.parentElement?.querySelector?.(".weaver");
    if (bird && !prefersReducedMotion()) { bird.classList.remove("is-hop"); void bird.offsetWidth; bird.classList.add("is-hop"); }
  });
  copyBtn?.addEventListener("click", () => {
    const panel = doc.getElementById(`panel-${active}`);
    if (panel) copyWithFeedback(copyBtn, Array.from(panel.querySelectorAll("[data-line]"), (el) => el.textContent).join("\n"), "Copy", panel);
  });
  doc.querySelectorAll("[data-copy-target]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = doc.getElementById(btn.dataset.copyTarget);
      if (target) copyWithFeedback(btn, Array.from(target.querySelectorAll("[data-line]"), (el) => el.textContent).join("\n"), "Copy", target);
    });
  });
}

function initRace(doc, motion) {
  const $ = (id) => doc.getElementById(id);
  const [widget, modeTabs, cmCmdEl, rcCmdEl, cmLines, rcLines, cmBar, rcBar, caption, replayBtn] = [
    $("race-widget"), $("race-modes"), $("race-cmd-cmake"), $("race-cmd-wefti"),
    $("race-lines-cmake"), $("race-lines-wefti"),
    $("race-bar-cmake"), $("race-bar-wefti"), $("race-caption"), $("race-replay")
  ];
  if (!widget) return { setData() {} };
  let mode = "warm";
  let bench = null;
  let giants = null;
  let timer = null;

  const drawLines = (win) => {
    const lines = RACE_MODES[mode].lines;
    const lastIdx = lines.length - 1;
    const mk = (w) => lines.map((l, i) => `<li style="--line-idx:${i}">${escapeHtml(l)}${w && i === lastIdx ? '<span class="race-cursor" aria-hidden="true"></span>' : ""}</li>`).join("");
    cmLines.innerHTML = mk(win === "cmake");
    rcLines.innerHTML = mk(win === "wefti");
  };

  const render = () => {
    if (!bench) return;
    const cfg = RACE_MODES[mode];
    const m = bench?.[cfg.key];
    const val = m?.value;
    const st = normalizeStatus(m?.status === "pending" ? "pass" : m?.status);
    if (cmCmdEl) cmCmdEl.innerHTML = cfg.cmakeCmd;
    if (rcCmdEl) rcCmdEl.innerHTML = cfg.weftiCmd;
    if (!isMeasured(val) || val <= 0) {
      drawLines(null);
      cmBar.dataset.status = rcBar.dataset.status = "pending";
      cmBar.innerHTML = '<div class="bar-track is-pending" data-loop></div><div class="race-bar-meta"><span class="dim">cmake 4.5.1</span><span class="dim"><span data-value></span>pending</span></div>';
      rcBar.innerHTML = '<div class="bar-track is-pending" data-loop></div><div class="race-bar-meta"><span class="muted">wefti</span><span class="dim"><span data-value></span>pending</span></div>';
      caption.textContent = cfg.caption;
      motion.scan(widget);
      return;
    }
    cmBar.dataset.status = rcBar.dataset.status = st;
    if (cfg.kind === "leaf") {
      const leafSpeedup = giants?.summary?.incrementalLeafSpeedupGeomean;
      if (isMeasured(leafSpeedup) && leafSpeedup > 0) {
        const isFaster = leafSpeedup >= 1;
        const cmScale = isFaster ? "1" : String(Number(Math.min(1, Math.max(0.02, leafSpeedup)).toFixed(4)));
        const rcScale = isFaster ? String(Number(Math.min(1, Math.max(0.02, 1 / leafSpeedup)).toFixed(4))) : "1";
        const rcCls = isFaster ? "is-wefti" : st === "fail" ? "is-fail" : "is-partial";
        const spdTxt = leafSpeedup > 1 ? `${formatSpeed(leafSpeedup)}\u00d7 faster across 5 C++ giants` : leafSpeedup < 1 ? `${(1 / leafSpeedup).toFixed(2)}\u00d7 slower across 5 C++ giants` : "1.00\u00d7 across 5 C++ giants";
        drawLines(isFaster ? "wefti" : "cmake");
        rcBar.parentElement?.style?.setProperty?.("--race-v", rcScale);
        rcBar.parentElement?.style?.setProperty?.("--race-dur", `${Math.max(160, Math.round(800 / Math.max(0.2, leafSpeedup)))}ms`);
        cmBar.innerHTML = `<div class="bar-track"><div class="bar-fill is-cmake" style="--v:${cmScale};--bar-dur:800ms" data-scale="${cmScale}"></div></div><div class="race-bar-meta"><span class="dim">cmake 4.5.1</span><span class="dim" data-value>full reconfigure</span></div>`;
        rcBar.innerHTML = `<div class="bar-track"><div class="bar-fill ${rcCls}" style="--v:${rcScale};--bar-dur:${Math.max(160, Math.round(800 / Math.max(0.2, leafSpeedup)))}ms" data-scale="${rcScale}" data-test="race-fill-wefti"></div></div><div class="race-bar-meta"><span class="muted">wefti</span><span data-value>${escapeHtml(spdTxt)}</span></div>`;
        caption.textContent = `Geometric mean leaf-edit reconfigure speedup across five real C++ projects. Synthetic 64-directory p95 is ${formatNumber(val)} ms.`;
      } else {
        drawLines("wefti");
        cmBar.innerHTML = '<div class="race-bar-meta"><span class="dim">cmake 4.5.1</span><span class="dim">full reconfigure</span></div>';
        rcBar.innerHTML = `<div class="race-bar-meta"><span class="muted">wefti</span><span data-value>${escapeHtml(formatNumber(val))} ms p95</span></div>`;
        caption.textContent = m?.baseline || "p95 reconfigure time after editing one leaf CMakeLists.txt file.";
      }
      return;
    }
    const isFaster = val >= 1;
    const cmScale = isFaster ? "1" : String(Number(Math.min(1, Math.max(0.02, val)).toFixed(4)));
    const rcScale = isFaster ? String(Number(Math.min(1, Math.max(0.02, 1 / val)).toFixed(4))) : "1";
    const rcCls = isFaster ? "is-wefti" : st === "fail" ? "is-fail" : "is-partial";
    const rcLabel = val > 1 ? `${formatSpeed(val)}\u00d7 faster` : val < 1 ? `${(1 / val).toFixed(2)}\u00d7 slower` : "1.00\u00d7";
    const cmDur = isFaster ? 800 : Math.max(160, Math.round(800 * val));
    const rcDur = isFaster ? Math.max(160, Math.round(800 / val)) : 800;
    drawLines(isFaster ? "wefti" : "cmake");
    rcBar.parentElement?.style?.setProperty?.("--race-v", rcScale);
    rcBar.parentElement?.style?.setProperty?.("--race-dur", `${rcDur}ms`);
    cmBar.innerHTML = `<div class="bar-track"><div class="bar-fill is-cmake" style="--v:${cmScale};--bar-dur:${cmDur}ms" data-scale="${cmScale}"></div></div><div class="race-bar-meta"><span class="dim">cmake 4.5.1</span><span class="dim" data-value>1.00\u00d7</span></div>`;
    rcBar.innerHTML = `<div class="bar-track"><div class="bar-fill ${rcCls}" style="--v:${rcScale};--bar-dur:${rcDur}ms" data-scale="${rcScale}" data-test="race-fill-wefti"></div></div><div class="race-bar-meta"><span class="muted">wefti</span><span data-value>${escapeHtml(rcLabel)}</span></div>`;
    caption.textContent = cfg.caption || m?.baseline || "";
  };

  const play = () => {
    clearTimeout(timer);
    render();
    if (prefersReducedMotion()) { widget.classList.add("is-playing", "is-bars"); return; }
    widget.classList.remove("is-playing", "is-bars");
    void widget.offsetWidth;
    widget.classList.add("is-playing");
    timer = setTimeout(() => widget.classList.add("is-bars"), 460);
  };

  const buttons = modeTabs.querySelectorAll("[data-race-mode]");
  initRovingGroup(modeTabs, "[data-race-mode]", (b) => {
    if (!bench) return;
    mode = b.dataset.raceMode;
    buttons.forEach((x) => x.setAttribute("aria-pressed", String(x === b)));
    play();
  });
  replayBtn?.addEventListener("click", play);
  motion.observeReveal(widget, play);
  return {
    setData(d, g = null) {
      bench = d;
      giants = g;
      buttons.forEach((b) => { b.disabled = !bench; });
      widget.classList.contains("is-in") ? play() : render();
    }
  };
}

function renderSnapshot(el, data) {
  const gates = data?.tracks?.benchmarksAndGates?.gates || [];
  const g = (id, def) => gates.find((x) => x.id === id) || def;
  const fuzz = g("fuzz", { passed: null, failures: null, status: "pending" });
  const wasi = g("wasi", { passed: null, total: 6, status: "pending" });
  const core = data?.tracks?.coreConformance || { suitesAt100: null, suitesTotal: 62, status: "pending" };
  const hold = data?.tracks?.unseenHoldout || { reposPassed: null, reposTotal: 240, status: "pending" };
  const fuzzPre = isPreFreezeGate(fuzz, data);
  const wasiPre = isPreFreezeGate(wasi, data);
  const fails = fuzz.failures ?? 0;

  el.innerHTML = [
    statTile({ label: "Seeded fuzz inputs", value: fuzz.passed, detail: fails === 0 ? "0 panics" : fails === 1 ? "1 failure" : `${formatNumber(fails)} failures`, status: fuzzPre ? "partial" : fuzz.status, tag: fuzzPre ? "pre-freeze" : "", testId: "gauge-fuzz" }),
    statTile({ label: "WASI smoke", value: wasi.passed, total: wasi.total ?? 6, status: wasiPre ? "partial" : wasi.status, tag: wasiPre ? "pre-freeze" : "", testId: "gauge-wasi" }),
    statTile({ label: "Core conformance", value: core.suitesAt100, total: core.suitesTotal ?? 62, unit: isMeasured(core.suitesAt100) ? "" : "suites", detail: "at 100%", status: core.status, testId: "gauge-core" }),
    statTile({ label: "Sealed holdout", value: hold.reposPassed, total: hold.reposTotal ?? 240, unit: isMeasured(hold.reposPassed) ? "" : "repos", detail: hold.levelPassRates?.L2?.eligible ? "L2 build graph" : "L1 strict parity", status: hold.status, testId: "gauge-holdout" })
  ].join("");
}

function renderGiantsTable(giants) {
  if (!giants || !Array.isArray(giants.projects) || giants.projects.length === 0) return "";
  if (!giants.projects.some((p) => normalizeStatus(p?.status) !== "pending")) return "";
  const fmtRatio = (v) => {
    if (!formatSpeed(v)) return "-";
    return v < 1 ? `${(1 / v).toFixed(2)}\u00d7 slower` : `${formatSpeed(v)}\u00d7`;
  };
  const fmtRss = (p) => {
    const rc = [p?.cold?.weftiPeakRssMiB, p?.warmProbe?.weftiPeakRssMiB, p?.incrementalLeaf?.weftiPeakRssMiB].filter(isMeasured);
    const cm = [p?.cold?.cmakePeakRssMiB, p?.warmProbe?.cmakePeakRssMiB, p?.incrementalLeaf?.cmakePeakRssMiB].filter(isMeasured);
    if (rc.length && cm.length) return `${formatNumber(Math.max(...rc))} / ${formatNumber(Math.max(...cm))} MiB`;
    if (rc.length) return `${formatNumber(Math.max(...rc))} MiB`;
    return "-";
  };
  const rows = giants.projects.map((p) => {
    const st = normalizeStatus(p?.status);
    const leafP95 = isMeasured(p?.incrementalLeaf?.weftiP95Ms) ? ` (${formatNumber(p.incrementalLeaf.weftiP95Ms)} ms)` : "";
    const leafRatio = formatSpeed(p?.incrementalLeaf?.speedup) ? fmtRatio(p.incrementalLeaf.speedup) : "";
    const leaf = leafRatio ? `${leafRatio}${leafP95}` : (leafP95 ? leafP95.slice(2, -1) : "-");
    return `<tr data-status="${st}"><td>${escapeHtml(p?.name || "")}</td><td class="mono nowrap">${escapeHtml(fmtRatio(p?.cold?.speedup))}</td><td class="mono nowrap">${escapeHtml(fmtRatio(p?.warmProbe?.speedup))}</td><td class="mono nowrap">${escapeHtml(leaf)}</td><td class="mono nowrap">${escapeHtml(fmtRss(p))}</td><td>${statusHtml(st)}</td></tr>`;
  }).join("");
  return `<div style="border-top:1px solid var(--line);overflow-x:auto" data-test="home-giants-bench"><table class="runner-table"><thead><tr><th>Project</th><th>Cold</th><th>Warm probe</th><th>Leaf edit</th><th>Peak RSS</th><th>Status</th></tr></thead><tbody>${rows}</tbody></table></div>`;
}

const VIEW_ICONS = { cold: "i-target", warmProbe: "i-hash", incrementalLeaf: "i-journal", noop: "i-skip", peakRss: "i-memory" };

/* The chart views on the home page: three giant scenarios, the repeat configure when its rows are loaded, then memory. */
function speedViews(giants, extra) {
  const views = [];
  const giant = (id) => {
    const rows = giantViewRows(giants, id);
    if (rows.length) views.push({ id, label: GIANT_VIEWS[id].label, rows, metric: GIANT_VIEWS[id].metric, note: giantViewNote(giants, id), svg: (w) => giantViewSvg({ giants, view: id, width: w }) });
  };
  ["cold", "warmProbe", "incrementalLeaf"].forEach(giant);
  const nr = noopChartRows(extra);
  if (nr.length) {
    const best = Math.max(...nr.map((r) => r.speedup || r.baseMs / r.weftiMs));
    views.push({ id: "noop", label: "No-op", rows: nr, metric: "time", note: `Up to <strong>${escapeHtml(formatSpeed(best))}×</strong> on a repeat configure`, svg: (w) => pairedBarsSvg({ rows: nr, width: w, label: "Repeat configure of an unchanged tree" }) });
  }
  giant("peakRss");
  return views;
}

function giantsChartHtml(views, view) {
  const active = views.find((v) => v.id === view) || views[0];
  const buttons = views.map((v) => `<button type="button" aria-pressed="${v.id === active.id}" data-scenario="${v.id}"><svg class="i" aria-hidden="true"><use href="#${VIEW_ICONS[v.id] || "i-bolt"}"/></svg>${escapeHtml(v.label)}</button>`).join("");
  return `<div class="chart" data-chart-root data-test="speed-giants-chart"><div class="chart-head"><div class="seg" role="group" aria-label="Scenario" data-chart-scenario>${buttons}</div><p class="chart-note" data-chart-note aria-live="polite">${active.note}</p></div>${chartLegendHtml([{ kind: "base", label: "CMake 4.5.1" }, { kind: "wefti", label: "Wefti" }])}<div class="chart-canvas" data-chart-canvas>${active.svg(720)}</div><div class="ch-tip" data-chart-tip hidden></div></div>`;
}

function bindGiantsChart(el, views, view, onPick) {
  const root = typeof el.querySelector === "function" ? el.querySelector("[data-chart-root]") : null;
  if (!root) return;
  const note = root.querySelector("[data-chart-note]");
  const seg = root.querySelector("[data-chart-scenario]");
  let current = views.find((v) => v.id === view) || views[0];
  const chart = mountChart(root, (w) => current.svg(w), { reduced: prefersReducedMotion() });
  if (!seg || !chart) return;
  initSegPill(seg);
  initRovingGroup(seg, "[data-scenario]", (btn) => {
    if (btn.dataset.scenario === current.id) return;
    current = views.find((v) => v.id === btn.dataset.scenario) || current;
    seg.querySelectorAll("[data-scenario]").forEach((b) => b.setAttribute("aria-pressed", String(b === btn)));
    if (note) note.innerHTML = current.note;
    onPick?.(current.id);
    chart.replay();
  });
}

/* Show a hidden slot and let it join the scroll reveal from its real position. */
function unhide(el) {
  el.hidden = false;
  el.classList.remove("is-revealed");
  revealScan(el.parentElement);
}

/* Every measured workload on one log axis. Only the browser page has the slot, so the Node check never fetches. */
function renderStrip(doc, extra, giants) {
  const el = doc.getElementById("speed-strip");
  if (!el || typeof el.querySelector !== "function") return;
  const rows = workloadChartRows(extra, giants);
  if (rows.length < 2) return;
  const speeds = rows.map((r) => (isMeasured(r.speedup) && r.speedup > 0 ? r.speedup : r.baseMs / r.weftiMs));
  const faster = speeds.filter((v) => v > 1).length;
  const groups = Object.entries(WORKLOAD_GROUP_LABELS).filter(([id]) => rows.some((r) => r.group === id)).map(([id, label]) => ({ kind: `g-${id}`, label }));
  el.innerHTML = `<div class="chart" data-chart-root data-test="speed-strip-chart"><div class="chart-head"><h3 class="strip-title">Faster in ${faster} of ${rows.length} workloads</h3><p class="chart-note">${escapeHtml(formatSpeed(Math.min(...speeds)))}× to <strong>${escapeHtml(formatSpeed(Math.max(...speeds)))}×</strong></p></div>${chartLegendHtml(groups)}<div class="chart-canvas" data-chart-canvas></div><div class="ch-tip" data-chart-tip hidden></div></div>`;
  unhide(el);
  mountChart(el.querySelector("[data-chart-root]"), (w) => speedupStripSvg({ rows, width: w }), { reduced: prefersReducedMotion() });
}

/* Install footprint against other build tools. The slot stays hidden until a release stamps peerBenchmarks.footprint. */
function renderFootprint(doc, data) {
  const el = doc.getElementById("home-footprint");
  if (!el || typeof el.querySelector !== "function") return;
  const track = data?.tracks?.benchmarksAndGates;
  const peers = track && "peerBenchmarks" in track ? track.peerBenchmarks : "peerBenchmarks" in data ? data.peerBenchmarks : null;
  const rows = footprintRows(peers);
  if (!rows.length) return;
  el.innerHTML = `<div class="chart" data-chart-root data-test="home-footprint-chart"><div class="chart-head"><h3 class="strip-title">Install size</h3></div>${chartLegendHtml([{ kind: "wefti", label: "Binary" }, { kind: "install", label: "Rest of the install" }])}<div class="chart-canvas" data-chart-canvas></div></div>`;
  unhide(el);
  mountChart(el.querySelector("[data-chart-root]"), (w) => footprintSvg({ rows, width: w }), { reduced: prefersReducedMotion() });
}

/* Peer build tools from peerBenchmarks.runs: one chart per scenario, one row per tool, the largest target count each.
   Without a stamped report the static roster stays, with the command that produces the numbers. */
function renderPeers(doc, data) {
  const el = doc.getElementById("peer-panel");
  if (!el || typeof el.querySelector !== "function") return;
  const track = data?.tracks?.benchmarksAndGates;
  const peers = track && "peerBenchmarks" in track ? track.peerBenchmarks : "peerBenchmarks" in data ? data.peerBenchmarks : null;
  const scenarios = peerScenarios(peers);
  if (!scenarios.length) return;
  let current = scenarios[0].id;
  const tabs = scenarios.map((s) => `<button type="button" aria-pressed="${s.id === current}" data-peer-scenario="${s.id}">${escapeHtml(s.label)}</button>`).join("");
  el.classList.add("has-data");
  el.innerHTML = `<div class="chart" data-chart-root data-test="home-peers-chart"><div class="chart-head"><div class="seg" role="group" aria-label="Peer scenario" data-peer-seg>${tabs}</div><p class="chart-note" data-chart-note aria-live="polite"></p></div>${chartLegendHtml([{ kind: "base", label: "Other tool" }, { kind: "wefti", label: "Wefti" }])}<div class="chart-canvas" data-chart-canvas></div><div class="ch-tip" data-chart-tip hidden></div></div>`;
  const root = el.querySelector("[data-chart-root]");
  const note = root.querySelector("[data-chart-note]");
  const syncNote = () => {
    const rows = peerScenarioRows(peers, current);
    const mem = current === "memory";
    const wins = rows.filter((r) => (mem ? r.baseRss > r.weftiRss : r.baseMs > r.weftiMs)).length;
    note.innerHTML = rows.length ? `${mem ? "Less memory than" : "Faster than"} <strong>${wins} of ${rows.length}</strong>` : "";
  };
  const chart = mountChart(root, (w) => pairedBarsSvg({ rows: peerScenarioRows(peers, current), width: w, baseName: "other tools", label: "Wefti against other build tools", metric: current === "memory" ? "memory" : "time" }), { reduced: prefersReducedMotion() });
  syncNote();
  const seg = root.querySelector("[data-peer-seg]");
  initSegPill(seg);
  initRovingGroup(seg, "[data-peer-scenario]", (btn) => {
    if (btn.dataset.peerScenario === current) return;
    current = btn.dataset.peerScenario;
    seg.querySelectorAll("[data-peer-scenario]").forEach((b) => b.setAttribute("aria-pressed", String(b === btn)));
    syncNote();
    chart?.replay();
  });
}

/* Color the 64 vcpkg shard dots from the scorecard. */
function renderHeat(doc, data) {
  const el = doc.getElementById("vcpkg-heat");
  const shards = data?.tracks?.vcpkgMatrix?.shards;
  if (!el || typeof el.querySelectorAll !== "function" || !Array.isArray(shards) || !shards.length) return;
  const dots = Array.from(el.querySelectorAll(".hm-dot"));
  dots.forEach((dot, i) => {
    const s = shards[i];
    const st = normalizeStatus(s?.status);
    dot.dataset.status = s ? st : "pending";
    if (s && isMeasured(s.portsPassed) && isMeasured(s.portsTotal)) dot.title = `shard ${s.shard ?? i}, ${formatNumber(s.portsPassed)} / ${formatNumber(s.portsTotal)} ports`;
  });
}

function renderBinarySize(doc, data) {
  const size = "receipt" in data ? formatMiB(data.receipt?.binarySizeBytes) : null;
  if (!size || typeof doc.querySelectorAll !== "function") return;
  doc.querySelectorAll('[data-metric="binary-size"]').forEach((el) => { el.textContent = size; });
}

let speedView = "warmProbe";

function renderSpeed(el, bench, motion, giants = null, extra = null) {
  const b = bench || {};
  const w = b.warmProbeSpeedup || {};
  const c = b.coldConfigureSpeedup || {};
  const l = b.incrementalLeafP95Ms || {};
  const r = b.peakRssMiB || {};
  const table = renderGiantsTable(giants);
  if (table && giantChartRows(giants, "warmProbe").length) {
    const views = speedViews(giants, extra);
    el.innerHTML = `${giantsChartHtml(views, speedView)}<details class="chart-table"><summary>Raw numbers</summary>${table}</details>`;
    bindGiantsChart(el, views, speedView, (id) => { speedView = id; });
    motion.scan(el);
    return;
  }
  el.innerHTML = `${speedupBars({ label: w.label || "New tree with shared probe cache", baseline: w.baseline || "", value: w.value, unit: w.unit, status: w.status, testId: "speed-warm" })}${speedupBars({ label: c.label || "Cold configure on 500 targets", baseline: c.baseline || "", value: c.value, unit: c.unit, status: c.status, testId: "speed-cold" })}<div class="speed-stats">${statRow({ label: l.label || "Leaf edit reconfigure p95", baseline: l.baseline || "", value: l.value, unit: l.unit, status: l.status, testId: "speed-leaf" })}${statRow({ label: r.label || "Peak memory on 500 targets", baseline: r.baseline || "", value: r.value, unit: r.unit, status: r.status, testId: "speed-rss" })}</div>${table}`;
  motion.scan(el);
}

function initCompare(doc) {
  const filter = doc.getElementById("cmp-filter");
  const panel = doc.getElementById("cmp-panel");
  if (!filter || !panel) return;
  if (typeof requestAnimationFrame === "function") {
    requestAnimationFrame(() => {
      Array.from(panel.querySelectorAll("tbody tr")).filter((row) => row.offsetParent !== null)
        .forEach((row, i) => row.style.setProperty("--row-n", String(Math.min(i, 12))));
    });
  }
  initRovingGroup(filter, "[data-cmp-group]", (btn) => {
    const grp = btn.dataset.cmpGroup;
    filter.querySelectorAll("[data-cmp-group]").forEach((b) => b.setAttribute("aria-pressed", String(b.dataset.cmpGroup === grp)));
    if (panel.dataset.filter === grp) return;
    panel.dataset.filter = grp;
    if (prefersReducedMotion()) return;
    panel.querySelectorAll("tbody tr").forEach((row, i) => {
      row.classList.remove("row-in");
      row.style.setProperty("--row-i", String(Math.min(i, 12)));
    });
    void panel.offsetWidth;
    panel.querySelectorAll("tbody tr").forEach((row) => row.classList.add("row-in"));
  });
}

function initFaq(doc) {
  const items = Array.from(doc.querySelectorAll("#faq details.faq-item"));
  const reduced = prefersReducedMotion();
  items.forEach((item) => {
    const summary = item.querySelector("summary");
    const answer = item.querySelector(".faq-answer");
    if (!summary || !answer) return;
    if (item.open) item.classList.add("is-open");
    summary.addEventListener("click", (e) => {
      e.preventDefault();
      if (!item.open) {
        item.open = true;
        requestAnimationFrame(() => requestAnimationFrame(() => item.classList.add("is-open")));
        return;
      }
      item.classList.remove("is-open");
      if (reduced) { item.open = false; return; }
      const done = () => { if (!item.classList.contains("is-open")) item.open = false; };
      answer.addEventListener("transitionend", done, { once: true });
      setTimeout(done, 420);
    });
    item.addEventListener("toggle", () => { if (item.open) item.classList.add("is-open"); else item.classList.remove("is-open"); });
  });
}

function initHeroDepth(doc) {
  const glow = doc.querySelector(".hero-glow");
  if (!glow || typeof window === "undefined" || prefersReducedMotion()) return;
  let queued = false;
  const apply = () => {
    queued = false;
    const y = Math.min(window.scrollY, 900);
    glow.style.transform = `translate3d(0, ${(y * 0.18).toFixed(1)}px, 0)`;
    glow.style.opacity = String(Math.max(0, 1 - y / 900));
  };
  window.addEventListener("scroll", () => { if (!queued) { queued = true; requestAnimationFrame(apply); } }, { passive: true });
}

async function init() {
  const motion = createMotionController(document);
  initTerminal(document);
  const race = initRace(document, motion);
  initCompare(document);
  initFaq(document);
  initHeroDepth(document);
  const pipeline = initPipeline(document.getElementById("pipeline-widget"), motion);

  const [waffles, gauges, speed, errEl] = ["waffle-panel", "gauge-grid", "speed-panel", "home-load-error"].map((id) => document.getElementById(id));
  const raceEl = document.getElementById("race-widget");
  const hydrating = [raceEl, speed, waffles].filter(Boolean);
  hydrating.forEach((el) => el.classList.add("is-hydrating"));

  let data;
  try {
    data = await loadLatestData();
  } catch (err) {
    hydrating.forEach((el) => el.classList.remove("is-hydrating"));
    console.error("Failed to load data/latest.json:", err);
    if (errEl) { errEl.textContent = "Could not load data/latest.json. Serve the site over HTTP."; errEl.hidden = false; }
    return;
  }

  try {
    const range = data?.tracks?.policies?.activeRange;
    if (range) document.querySelectorAll("[data-policy-range]").forEach((el) => { el.textContent = range; });
    const syncCmpGate = (gateKey, trackStatus) => {
      const cell = document.querySelector(`[data-cmp-gate="${gateKey}"]`);
      if (!cell) return;
      const st = normalizeStatus(trackStatus);
      cell.classList.remove("st-pass", "st-partial", "st-fail", "st-pending");
      if (st === "pass") {
        cell.classList.add("st-pass");
        cell.innerHTML = '<svg class="i" aria-hidden="true"><use href="#i-check"/></svg><span class="visually-hidden">yes</span>';
      } else {
        cell.innerHTML = statusHtml(st);
      }
    };
    syncCmpGate("policies", data?.tracks?.policies?.status);
    syncCmpGate("generators", data?.tracks?.runCmakeOs?.status);
    waffles.innerHTML = osStripsHtml(data?.tracks?.runCmakeOs?.platforms || DEFAULT_PLATFORMS);
    renderSnapshot(gauges, data);
    countUpScan(gauges);
    const giants = normalizeGiants(data?.tracks?.benchmarksAndGates);
    renderSpeed(speed, data?.tracks?.benchmarksAndGates?.benchmarks, motion, giants);
    race.setData(data?.tracks?.benchmarksAndGates?.benchmarks || null, giants);
    renderFootprint(document, data);
    renderPeers(document, data);
    renderHeat(document, data);
    renderBinarySize(document, data);
    pipeline?.setData?.({ bench: data?.tracks?.benchmarksAndGates?.benchmarks, giants });
    hydrating.forEach((el) => {
      el.classList.remove("is-hydrating");
      el.classList.add("is-hydrated");
    });
    motion.scan(document);
    const strip = document.getElementById("speed-strip");
    if (strip && typeof strip.querySelector === "function") {
      const extra = await loadBenchmarkData("weftiVersion" in data ? data.weftiVersion : null);
      renderStrip(document, extra, giants);
      if (extra) {
        renderSpeed(speed, data?.tracks?.benchmarksAndGates?.benchmarks, motion, giants, extra);
        pipeline?.setData?.({ bench: data?.tracks?.benchmarksAndGates?.benchmarks, giants, extra });
      }
    }
  } catch (err) {
    hydrating.forEach((el) => el.classList.remove("is-hydrating"));
    console.error("Failed to render home dashboard snapshot:", err);
    if (errEl) { errEl.textContent = "Could not render the compatibility metrics."; errEl.hidden = false; }
  }
}

if (typeof document !== "undefined") init();
