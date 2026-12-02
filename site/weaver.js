/* wefti guide page enhancements. Live benchmark charts and copy buttons on code blocks. MIT OR Apache-2.0. */

import { copyWithFeedback, escapeHtml, formatMiB, initRovingGroup, initSegPill, loadBenchmarkData, loadLatestData, revealScan } from "./app.js";
import { GIANT_VIEWS, chartLegendHtml, footprintRows, footprintSvg, formatSpeed, giantViewNote, giantViewRows, giantViewSvg, mountChart, noopChartRows, normalizeGiants, pairedBarsSvg, peerScenarioRows, peerScenarios, speedupLollipopSvg, workloadChartRows } from "./charts.js";
import { countUpScan, prefersReducedMotion } from "./motion.js";

const COPY_ICON = '<svg class="i copy-icon" viewBox="0 0 20 20" aria-hidden="true"><rect x="7" y="7" width="9" height="9" rx="2"/><path d="M13 7V5.5A1.5 1.5 0 0 0 11.5 4h-6A1.5 1.5 0 0 0 4 5.5v6A1.5 1.5 0 0 0 5.5 13H7"/></svg>';
const CHECK_ICON = '<svg class="i check-icon" viewBox="0 0 20 20" aria-hidden="true"><path class="draw-path" pathLength="1" d="M4.5 10.5l3.5 3.5 7.5-8"/></svg>';

const WORKLOAD_GROUPS = [
  { id: "all", label: "All" },
  { id: "tools", label: "Scripts and tools" },
  { id: "configure", label: "Configure" },
  { id: "giants", label: "Large projects" }
];

function initCodeCopy(doc) {
  doc.querySelectorAll("pre.guide-code").forEach((pre) => {
    if (pre.parentElement?.classList.contains("code-wrap")) return;
    const wrap = doc.createElement("div");
    wrap.className = "code-wrap";
    pre.parentNode.insertBefore(wrap, pre);
    wrap.append(pre);
    const btn = doc.createElement("button");
    btn.type = "button";
    btn.className = "copy-btn code-copy";
    btn.innerHTML = `${COPY_ICON}${CHECK_ICON}<span class="visually-hidden" data-copy-label aria-live="polite">Copy</span>`;
    btn.setAttribute("aria-label", "Copy code");
    btn.addEventListener("click", () => copyWithFeedback(btn, pre.textContent.replace(/\n$/, ""), "Copy", pre));
    wrap.append(btn);
  });
}

function segHtml(label, attr, items, active) {
  return `<div class="seg" role="group" aria-label="${label}" ${attr}>${items.map((it) => `<button type="button" aria-pressed="${it.id === active}" data-value="${it.id}">${it.label}</button>`).join("")}</div>`;
}

function chartShell({ seg = "", note = true, legend }) {
  return `<div class="chart-head">${seg}${note ? '<p class="chart-note" data-chart-note></p>' : ""}</div>${chartLegendHtml(legend)}<div class="chart-canvas" data-chart-canvas></div><div class="ch-tip" data-chart-tip hidden></div>`;
}

function bindSeg(root, onPick) {
  const seg = root.querySelector(".seg");
  if (!seg) return;
  initSegPill(seg);
  initRovingGroup(seg, "[data-value]", (btn) => {
    if (btn.getAttribute("aria-pressed") === "true") return;
    seg.querySelectorAll("[data-value]").forEach((b) => b.setAttribute("aria-pressed", String(b === btn)));
    onPick(btn.dataset.value);
  });
}

function setNote(root, html) {
  const note = root.querySelector("[data-chart-note]");
  if (note) note.innerHTML = html;
}

const VIEW_ICONS = { cold: "i-target", warmProbe: "i-hash", incrementalLeaf: "i-journal", noop: "i-skip", peakRss: "i-memory" };

/* Large-project views plus the repeat configure view, which comes from the configure lane rows. */
function mountGiants(root, giants, reduced, extra) {
  const views = [];
  const giant = (id) => {
    if (giantViewRows(giants, id).length) views.push({ id, label: GIANT_VIEWS[id].label, note: () => giantViewNote(giants, id), svg: (w) => giantViewSvg({ giants, view: id, width: w }) });
  };
  ["cold", "warmProbe", "incrementalLeaf"].forEach(giant);
  const nr = noopChartRows(extra);
  if (nr.length) {
    const best = Math.max(...nr.map((r) => r.speedup || r.baseMs / r.weftiMs));
    views.push({ id: "noop", label: "No-op", note: () => `Up to <strong>${escapeHtml(formatSpeed(best))}×</strong> on a repeat configure`, svg: (w) => pairedBarsSvg({ rows: nr, width: w, label: "Repeat configure of an unchanged tree" }) });
  }
  giant("peakRss");
  if (!views.length) return false;
  let view = views.find((v) => v.id === root.dataset.scenario) || views.find((v) => v.id === "warmProbe") || views[0];
  root.innerHTML = chartShell({
    seg: `<div class="seg" role="group" aria-label="Scenario" data-chart-scenario>${views.map((v) => `<button type="button" aria-pressed="${v.id === view.id}" data-value="${v.id}"><svg class="i" aria-hidden="true"><use href="#${VIEW_ICONS[v.id]}"/></svg>${escapeHtml(v.label)}</button>`).join("")}</div>`,
    legend: [{ kind: "base", label: "CMake 4.5.1" }, { kind: "wefti", label: "Wefti" }]
  });
  const chart = mountChart(root, (w) => view.svg(w), { reduced });
  setNote(root, view.note());
  bindSeg(root, (id) => { view = views.find((v) => v.id === id) || view; setNote(root, view.note()); chart?.replay(); });
  return true;
}

function mountWorkloads(root, extra, giants, reduced) {
  const all = workloadChartRows(extra, giants);
  if (!all.length) return false;
  let group = "all";
  const groups = WORKLOAD_GROUPS.filter((g) => g.id === "all" || all.some((r) => r.group === g.id));
  root.innerHTML = chartShell({
    seg: segHtml("Workload group", "data-chart-group", groups, group),
    legend: [{ kind: "baseline", label: "CMake 4.5.1 at 1×" }, { kind: "dot", label: "Wefti speedup" }]
  });
  const rows = () => (group === "all" ? all : all.filter((r) => r.group === group));
  const syncNote = () => {
    const list = rows();
    const faster = list.filter((r) => (r.speedup ?? r.baseMs / r.weftiMs) > 1).length;
    setNote(root, `Faster in <strong>${faster} of ${list.length}</strong>`);
  };
  const chart = mountChart(root, (w) => speedupLollipopSvg({ rows: rows(), width: w }), { reduced });
  syncNote();
  bindSeg(root, (v) => { group = v; syncNote(); chart?.replay(); });
  return true;
}

const PEER_ROSTER = [["W", "Wefti", "CMakeLists.txt"], ["C", "CMake 4.5.1", "CMakeLists.txt"], ["Mu", "Muon", "meson.build"], ["Me", "Meson", "meson.build"], ["X", "Xmake", "xmake.lua"], ["P", "Premake5", "premake5.lua"]];

/* Peer build tools. Speed, memory, and install size come from peerBenchmarks once a release stamps it.
   Until then the section shows the roster, the reproducer, and the one fact the scorecard records, the binary size. */
function mountPeers(root, peers, data, reduced) {
  const scenarios = peerScenarios(peers);
  const sizes = footprintRows(peers);
  const title = root.closest("[data-chart-section]")?.querySelector("[data-peer-title]");
  const parts = [];
  if (scenarios.length) {
    parts.push(`<div class="chart peer-chart" data-peer-speed>${chartShell({ seg: segHtml("Peer scenario", "data-peer-seg", scenarios, scenarios[0].id), legend: [{ kind: "base", label: "Other tool" }, { kind: "wefti", label: "Wefti" }] })}</div>`);
  }
  if (sizes.length) {
    parts.push(`<div class="chart peer-chart" data-peer-size><div class="chart-head"><h3 class="strip-title">Install size</h3></div>${chartLegendHtml([{ kind: "wefti", label: "Binary" }, { kind: "install", label: "Rest of the install" }])}<div class="chart-canvas" data-chart-canvas></div></div>`);
  }
  const binary = data && "receipt" in data ? formatMiB(data.receipt?.binarySizeBytes) : null;
  if (!parts.length) {
    if (title) title.textContent = "Wefti and other build tools";
    const roster = `<ul class="peer-roster" aria-label="Build tools in the peer benchmark">${PEER_ROSTER.map(([m, n, f], i) => `<li class="${i === 0 ? "is-me" : ""}" style="--k:${i}"><span class="peer-mark">${m}</span><span class="peer-name">${n}</span><code>${f}</code></li>`).join("")}</ul>`;
    const one = binary ? `<div class="one-binary"><div class="big-num">${escapeHtml(binary)}</div><ul class="one-binary-tools" aria-label="Commands in the one binary">${["cmake", "ctest", "cpack", "ccmake", "wefti-lsp"].map((t, i) => `<li style="--k:${i}">${t}</li>`).join("")}</ul></div>` : "";
    root.innerHTML = `<div class="peer-panel card">${roster}<p class="peer-note"><svg class="i" aria-hidden="true"><use href="#i-terminal"/></svg><code>python3 tools/measure/bench_alternatives.py</code></p></div>${one}`;
    return true;
  }
  root.innerHTML = parts.join("");
  const speedRoot = root.querySelector("[data-peer-speed]");
  if (speedRoot) {
    let current = scenarios[0].id;
    const syncNote = () => {
      const rows = peerScenarioRows(peers, current);
      const mem = current === "memory";
      const wins = rows.filter((r) => (mem ? r.baseRss > r.weftiRss : r.baseMs > r.weftiMs)).length;
      setNote(speedRoot, rows.length ? `${mem ? "Less memory than" : "Faster than"} <strong>${wins} of ${rows.length}</strong>` : "");
    };
    const chart = mountChart(speedRoot, (w) => pairedBarsSvg({ rows: peerScenarioRows(peers, current), width: w, baseName: "other tools", label: "Wefti against other build tools", metric: current === "memory" ? "memory" : "time" }), { reduced });
    syncNote();
    bindSeg(speedRoot, (v) => { current = v; syncNote(); chart?.replay(); });
  }
  const sizeRoot = root.querySelector("[data-peer-size]");
  if (sizeRoot) mountChart(sizeRoot, (w) => footprintSvg({ rows: sizes, width: w }), { reduced });
  return true;
}

async function initCharts(doc) {
  const slots = Array.from(doc.querySelectorAll("[data-chart]"));
  if (!slots.length) return;
  const reduced = prefersReducedMotion();
  let data;
  try {
    data = await loadLatestData();
  } catch (err) {
    console.error("Failed to load data/latest.json:", err);
    return;
  }
  const track = data?.tracks?.benchmarksAndGates;
  const giants = normalizeGiants(track);
  const peers = track?.peerBenchmarks ?? ("peerBenchmarks" in (data || {}) ? data.peerBenchmarks : null);
  const extra = slots.some((s) => s.dataset.chart === "workloads" || s.dataset.chart === "giants") ? await loadBenchmarkData(data?.weftiVersion) : null;
  for (const root of slots) {
    let ok = false;
    const holder = root.closest("[data-chart-section]") || root;
    holder.hidden = false;
    try {
      if (root.dataset.chart === "giants") ok = mountGiants(root, giants, reduced, extra);
      else if (root.dataset.chart === "workloads") ok = mountWorkloads(root, extra, giants, reduced);
      else if (root.dataset.chart === "peers") ok = mountPeers(root, peers, data, reduced);
    } catch (err) {
      console.error("Failed to render chart:", err);
    }
    holder.hidden = !ok;
    if (!ok) continue;
    holder.classList.remove("is-revealed");
    revealScan(holder.parentElement);
    countUpScan(root);
  }
}

if (typeof document !== "undefined") {
  initCodeCopy(document);
  initCharts(document);
}
