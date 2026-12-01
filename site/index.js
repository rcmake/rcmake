/* wefti home page controller. MIT OR Apache-2.0. */

import { copyWithFeedback, escapeHtml, formatNumber, initRovingGroup, initSegPill, isPreFreezeGate, loadLatestData, normalizeStatus, statusHtml } from "./app.js";
import { GIANT_SCENARIOS, chartLegendHtml, formatSpeed, geomean, giantChartRows, isMeasured, mountChart, normalizeGiants, osStripsHtml, pairedBarsSvg, speedupBars, statRow, statTile } from "./charts.js";
import { createMotionController, prefersReducedMotion } from "./motion.js";
import { initPipeline } from "./pipeline.js";

const RACE_MODES = {
  warm: {
    cmakeCmd: '<span class="term-prompt">$ </span>cmake -S . -B build-2 -G Ninja',
    weftiCmd: '<span class="term-prompt">$ </span>wefti -S . -B build-2 -G Ninja',
    lines: [
      "-- The CXX compiler identification is AppleClang",
      "-- Detecting CXX compiler ABI info - done",
      "-- Configuring done",
      "-- Generating done",
      "-- Build files have been written to: <project>/build-2"
    ],
    caption: "Synthetic configure on a fresh build tree. wefti uses a warm probe cache.",
    key: "warmProbeSpeedup",
    kind: "ratio"
  },
  leaf: {
    cmakeCmd: '<span class="term-out"># edit src/net/CMakeLists.txt</span>\n<span class="term-prompt">$ </span>cmake -S . -B build',
    weftiCmd: '<span class="term-out"># edit src/net/CMakeLists.txt</span>\n<span class="term-prompt">$ </span>wefti -S . -B build',
    lines: [
      "-- Configuring done",
      "-- Generating done",
      "-- Build files have been written to: <project>/build"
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
      "-- Detecting C compiler ABI info - done",
      "-- Configuring done",
      "-- Generating done",
      "-- Build files have been written to: <project>/build"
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
  });
  copyBtn?.addEventListener("click", () => {
    const panel = doc.getElementById(`panel-${active}`);
    if (panel) copyWithFeedback(copyBtn, Array.from(panel.querySelectorAll("[data-line]"), (el) => el.textContent).join("\n"), "Copy", panel);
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

function speedStat({ label, value, unit, testId }) {
  if (!isMeasured(value) || value <= 0) return statRow({ label, value: null, testId });
  const text = unit === "x" ? `${formatSpeed(value)}\u00d7` : `${formatNumber(value)}${unit ? ` ${unit}` : ""}`;
  return `<figure class="stat-card" aria-label="${escapeHtml(`${label}. ${text}.`)}" data-status="pass" data-test="${escapeHtml(testId)}"><div class="stat-num" data-value>${escapeHtml(text)}</div><figcaption class="stat-label">${escapeHtml(label)}</figcaption></figure>`;
}

function giantsChartHtml(giants, scenario) {
  const buttons = Object.entries(GIANT_SCENARIOS).map(([id, s]) => `<button type="button" aria-pressed="${id === scenario}" data-scenario="${id}">${escapeHtml(s.label)}</button>`).join("");
  return `<div class="chart" data-chart-root data-test="speed-giants-chart"><div class="chart-head"><div class="seg" role="group" aria-label="Scenario" data-chart-scenario>${buttons}</div><p class="chart-note" data-chart-note></p></div>${chartLegendHtml([{ kind: "base", label: "CMake 4.5.1" }, { kind: "wefti", label: "Wefti" }])}<div class="chart-canvas" data-chart-canvas>${pairedBarsSvg({ rows: giantChartRows(giants, scenario) })}</div><div class="ch-tip" data-chart-tip hidden></div></div>`;
}

function bindGiantsChart(el, giants, scenario) {
  const root = typeof el.querySelector === "function" ? el.querySelector("[data-chart-root]") : null;
  if (!root) return;
  const note = root.querySelector("[data-chart-note]");
  const seg = root.querySelector("[data-chart-scenario]");
  let current = scenario;
  const syncNote = () => {
    const key = GIANT_SCENARIOS[current]?.summary;
    const g = isMeasured(giants?.summary?.[key]) ? giants.summary[key] : geomean(giantChartRows(giants, current).map((r) => r.speedup));
    if (note) note.innerHTML = isMeasured(g) ? `Geometric mean <strong>${escapeHtml(formatSpeed(g))}\u00d7</strong>` : "";
  };
  const chart = mountChart(root, (w) => pairedBarsSvg({ rows: giantChartRows(giants, current), width: w, label: `${GIANT_SCENARIOS[current].label} configure time on five large C++ projects` }), { reduced: prefersReducedMotion() });
  syncNote();
  if (!seg || !chart) return;
  initSegPill(seg);
  initRovingGroup(seg, "[data-scenario]", (btn) => {
    if (btn.dataset.scenario === current) return;
    current = btn.dataset.scenario;
    seg.querySelectorAll("[data-scenario]").forEach((b) => b.setAttribute("aria-pressed", String(b === btn)));
    syncNote();
    chart.replay();
  });
}

function renderSpeed(el, bench, motion, giants = null) {
  const b = bench || {};
  const w = b.warmProbeSpeedup || {};
  const c = b.coldConfigureSpeedup || {};
  const l = b.incrementalLeafP95Ms || {};
  const r = b.peakRssMiB || {};
  const table = renderGiantsTable(giants);
  if (table && giantChartRows(giants, "warmProbe").length) {
    const stats = `<div class="speed-stats is-four">${speedStat({ label: "New tree with shared probe cache", value: w.value, unit: "x", testId: "speed-warm" })}${speedStat({ label: "Cold configure on 500 targets", value: c.value, unit: "x", testId: "speed-cold" })}${speedStat({ label: l.label || "Leaf edit reconfigure p95", value: l.value, unit: l.unit || "ms", testId: "speed-leaf" })}${speedStat({ label: r.label || "Peak memory on 500 targets", value: r.value, unit: r.unit || "MiB", testId: "speed-rss" })}</div>`;
    el.innerHTML = `${giantsChartHtml(giants, "warmProbe")}${stats}<details class="chart-table"><summary>Show the table</summary>${table}</details>`;
    bindGiantsChart(el, giants, "warmProbe");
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
  initPipeline(document.getElementById("pipeline-widget"), motion);

  const [waffles, gauges, speed, errEl] = ["waffle-panel", "gauge-grid", "speed-panel", "home-load-error"].map((id) => document.getElementById(id));

  let data;
  try {
    data = await loadLatestData();
  } catch (err) {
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
    const giants = normalizeGiants(data?.tracks?.benchmarksAndGates);
    renderSpeed(speed, data?.tracks?.benchmarksAndGates?.benchmarks, motion, giants);
    race.setData(data?.tracks?.benchmarksAndGates?.benchmarks || null, giants);
    motion.scan(document);
  } catch (err) {
    console.error("Failed to render home dashboard snapshot:", err);
    if (errEl) { errEl.textContent = "Could not render the compatibility metrics."; errEl.hidden = false; }
  }
}

if (typeof document !== "undefined") init();
