/* wefti guide page enhancements. Live benchmark charts and copy buttons on code blocks. MIT OR Apache-2.0. */

import { copyWithFeedback, initRovingGroup, initSegPill, loadLatestData } from "./app.js";
import { GIANT_SCENARIOS, chartLegendHtml, formatSpeed, geomean, giantChartRows, isMeasured, mountChart, normalizeGiants, pairedBarsSvg, peerChartRows, speedupLollipopSvg, workloadChartRows } from "./charts.js";
import { prefersReducedMotion } from "./motion.js";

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

function mountGiants(root, giants, reduced) {
  let scenario = GIANT_SCENARIOS[root.dataset.scenario] ? root.dataset.scenario : "warmProbe";
  if (!giantChartRows(giants, scenario).length) return false;
  root.innerHTML = chartShell({
    seg: segHtml("Scenario", "data-chart-scenario", Object.entries(GIANT_SCENARIOS).map(([id, s]) => ({ id, label: s.label })), scenario),
    legend: [{ kind: "base", label: "CMake 4.5.1" }, { kind: "wefti", label: "Wefti" }]
  });
  const syncNote = () => {
    const key = GIANT_SCENARIOS[scenario].summary;
    const g = isMeasured(giants?.summary?.[key]) ? giants.summary[key] : geomean(giantChartRows(giants, scenario).map((r) => r.speedup));
    setNote(root, isMeasured(g) ? `Geometric mean <strong>${formatSpeed(g)}×</strong>` : "");
  };
  const chart = mountChart(root, (w) => pairedBarsSvg({ rows: giantChartRows(giants, scenario), width: w, label: `${GIANT_SCENARIOS[scenario].label} configure time on large C++ projects` }), { reduced });
  syncNote();
  bindSeg(root, (v) => { scenario = v; syncNote(); chart?.replay(); });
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

function mountPeers(root, list, reduced) {
  const rows = peerChartRows(list);
  if (!rows.length) return false;
  const peers = [...new Set(rows.map((r) => r.baseName))];
  root.innerHTML = chartShell({ note: false, legend: [{ kind: "base", label: peers.length === 1 ? peers[0] : "Other tool" }, { kind: "wefti", label: "Wefti" }] });
  mountChart(root, (w) => pairedBarsSvg({ rows, width: w, baseName: peers.length === 1 ? peers[0] : "other tools", label: "Wefti against other build tools" }), { reduced });
  return true;
}

async function loadExtra(version) {
  if (!version) return null;
  try {
    const res = await fetch(`./data/benchmarks-${encodeURIComponent(version)}.json`, { cache: "no-cache" });
    return res.ok ? await res.json() : null;
  } catch (_) {
    return null;
  }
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
  const extra = slots.some((s) => s.dataset.chart === "workloads") ? await loadExtra(data?.weftiVersion) : null;
  for (const root of slots) {
    let ok = false;
    const holder = root.closest("[data-chart-section]") || root;
    holder.hidden = false;
    try {
      if (root.dataset.chart === "giants") ok = mountGiants(root, giants, reduced);
      else if (root.dataset.chart === "workloads") ok = mountWorkloads(root, extra, giants, reduced);
      else if (root.dataset.chart === "peers") ok = mountPeers(root, peers, reduced);
    } catch (err) {
      console.error("Failed to render chart:", err);
    }
    holder.hidden = !ok;
  }
}

if (typeof document !== "undefined") {
  initCodeCopy(document);
  initCharts(document);
}
