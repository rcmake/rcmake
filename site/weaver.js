/* wefti guide page enhancements. Live benchmark charts and copy buttons on code blocks. MIT OR Apache-2.0. */

import { copyWithFeedback, escapeHtml, formatMiB, initRovingGroup, initSegPill, loadLatestData, revealScan } from "./app.js";
import { GIANT_VIEWS, chartLegendHtml, footprintRows, footprintSvg, giantViewNote, giantViewRows, giantViewSvg, mountChart, normalizeGiants, pairedBarsSvg, peerChartRows, speedupLollipopSvg, workloadChartRows } from "./charts.js";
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

function mountGiants(root, giants, reduced) {
  const views = Object.entries(GIANT_VIEWS).filter(([id]) => giantViewRows(giants, id).length);
  if (!views.length) return false;
  let view = views.some(([id]) => id === root.dataset.scenario) ? root.dataset.scenario : views.some(([id]) => id === "warmProbe") ? "warmProbe" : views[0][0];
  root.innerHTML = chartShell({
    seg: segHtml("Scenario", "data-chart-scenario", views.map(([id, v]) => ({ id, label: v.label })), view),
    legend: [{ kind: "base", label: "CMake 4.5.1" }, { kind: "wefti", label: "Wefti" }]
  });
  const chart = mountChart(root, (w) => giantViewSvg({ giants, view, width: w }), { reduced });
  setNote(root, giantViewNote(giants, view));
  bindSeg(root, (v) => { view = v; setNote(root, giantViewNote(giants, view)); chart?.replay(); });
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

/* Peer build tools. Speed and install size come from peerBenchmarks once a release stamps it.
   Until then the section shows the one fact the scorecard does record, the size of the single wefti binary. */
function mountPeers(root, peers, data, reduced) {
  const list = Array.isArray(peers) ? peers : Array.isArray(peers?.runs) ? peers.runs : [];
  const rows = peerChartRows(list);
  const sizes = footprintRows(peers);
  const title = root.closest("[data-chart-section]")?.querySelector("[data-peer-title]");
  const parts = [];
  if (rows.length) {
    const names = [...new Set(rows.map((r) => r.baseName))];
    parts.push(`<div class="chart peer-chart" data-peer-speed>${chartShell({ note: false, legend: [{ kind: "base", label: names.length === 1 ? names[0] : "Other tool" }, { kind: "wefti", label: "Wefti" }] })}</div>`);
  }
  if (sizes.length) {
    parts.push(`<div class="chart peer-chart" data-peer-size><div class="chart-head"><h3 class="strip-title">Install size</h3></div>${chartLegendHtml([{ kind: "wefti", label: "Binary" }, { kind: "install", label: "Rest of the install" }])}<div class="chart-canvas" data-chart-canvas></div></div>`);
  }
  const binary = data && "receipt" in data ? formatMiB(data.receipt?.binarySizeBytes) : null;
  if (!parts.length) {
    if (!binary) return false;
    if (title) title.textContent = "One binary for every command";
    root.innerHTML = `<div class="one-binary" data-reveal><div class="big-num">${escapeHtml(binary)}</div><ul class="one-binary-tools" aria-label="Commands in the one binary">${["cmake", "ctest", "cpack", "ccmake", "wefti-lsp"].map((t, i) => `<li style="--k:${i}">${t}</li>`).join("")}</ul></div>`;
    return true;
  }
  root.innerHTML = parts.join("");
  const speedRoot = root.querySelector("[data-peer-speed]");
  if (speedRoot) {
    const names = [...new Set(rows.map((r) => r.baseName))];
    mountChart(speedRoot, (w) => pairedBarsSvg({ rows, width: w, baseName: names.length === 1 ? names[0] : "other tools", label: "Wefti against other build tools" }), { reduced });
  }
  const sizeRoot = root.querySelector("[data-peer-size]");
  if (sizeRoot) mountChart(sizeRoot, (w) => footprintSvg({ rows: sizes, width: w }), { reduced });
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
