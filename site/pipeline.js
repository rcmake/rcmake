/* Wefti configure engine. Five stages, each one skips work an earlier configure finished. MIT OR Apache-2.0. */

import { escapeHtml, initRovingGroup } from "./app.js";

/* setData() replaces the v0.3.1 figures with values from the scorecard and benchmark data. */
export const PIPELINE_MODEL = {
  stages: [
    {
      id: "r0",
      icon: "i-skip",
      label: "No-op check",
      line: "An unchanged build tree skips every listfile.",
      facts: [["Reads", "one stamp and token digest per input file"], ["Record", "<code>CMakeFiles/wefti/noop.v1.bin</code>"], ["500 targets", "22.9 ms vs 3,190.3 ms (139.07×)"]],
      term: [
        '<span class="term-prompt">$ </span>wefti explain --why-rebuilt -B build',
        '<span class="bo-hi">Configure</span>',
        '  - <span class="bo-ok">The last configure was a no-op.</span> Wefti reused the previous result.',
        "  - The generation did not run because its inputs did not change.",
        "  - No listfile, cache entry, environment variable, or argument changed."
      ]
    },
    {
      id: "probe",
      icon: "i-hash",
      label: "Probe cache",
      line: "Compiler checks are keyed by their input digest and shared by every project.",
      facts: [["Key", "SHA-256 of the probe inputs"], ["Shared with", "<code>wefti cache export</code> and <code>import</code>"]],
      race: { label: "New build tree, warm cache", wefti: 511.47, base: 4344.48, speedup: 8.49 }
    },
    {
      id: "replay",
      icon: "i-lanes",
      label: "Parallel probes and replay",
      line: "Up to 16 compile probes run at once. Directories that did not change replay from the journal.",
      facts: [["Record", "<code>CMakeFiles/wefti/configure.v1.bin</code>"], ["Large projects", '<span data-metric="leaf-geomean">2.04×</span> faster after a leaf edit'], ["64 directories", "79.7 ms p95 after a leaf edit"]],
      race: { label: "DuckDB, one leaf CMakeLists.txt edited", wefti: 557.86, base: 3081.38, speedup: 5.52 }
    },
    {
      id: "f0",
      icon: "i-bolt",
      label: "Generation skip",
      line: "build.ninja is not written again when its five input digests match.",
      facts: [["Digests", "build, rerun, generator, cache, filegen"], ["Record", "<code>CMakeFiles/wefti/generation.v1.bin</code>"]],
      race: { label: "500 targets, unchanged tree with no-op configure", wefti: 22.94, base: 3190.33, speedup: 139.07 }
    },
    {
      id: "gen",
      icon: "i-layers",
      label: "Build files",
      line: "The same build trees CMake 4.5.1 writes, checked by Tests/RunCMake on three systems.",
      facts: [["Also writes", "File API v2.12, compile_commands.json, SARIF"]],
      chips: ["Ninja", "Ninja Multi-Config", "Unix Makefiles", "NMake Makefiles", "Xcode", "Visual Studio 17 2022", "Visual Studio 18 2026"]
    }
  ]
};

const fmtMs = (ms) => (ms >= 1000 ? `${(ms / 1000).toFixed(2)} s` : `${ms.toFixed(ms >= 100 ? 0 : 1)} ms`);
const finite = (v) => typeof v === "number" && Number.isFinite(v) && v > 0;

function raceHtml(race) {
  if (!race || !finite(race.wefti) || !finite(race.base)) return "";
  const speed = finite(race.speedup) ? race.speedup : race.base / race.wefti;
  const w = Math.max(0.012, Math.min(1, race.wefti / race.base));
  return `<div class="ed-race" role="img" aria-label="${escapeHtml(`${race.label}. Wefti ${fmtMs(race.wefti)}, CMake 4.5.1 ${fmtMs(race.base)}, ${speed.toFixed(2)} times faster.`)}">`
    + `<div class="ed-race-head"><span>${escapeHtml(race.label)}</span><strong>${escapeHtml(speed.toFixed(2))}×</strong></div>`
    + `<div class="ed-lane is-base"><span class="ed-lane-name">CMake 4.5.1</span><span class="ed-lane-track"><span class="ed-lane-fill" style="--v:1"></span></span><span class="ed-lane-ms">${escapeHtml(fmtMs(race.base))}</span></div>`
    + `<div class="ed-lane is-wefti"><span class="ed-lane-name">Wefti</span><span class="ed-lane-track"><span class="ed-lane-fill" style="--v:${w.toFixed(4)}"></span></span><span class="ed-lane-ms">${escapeHtml(fmtMs(race.wefti))}</span></div>`
    + "</div>";
}

export function renderDetail(model, id) {
  const s = model.stages.find((x) => x.id === id) || model.stages[0];
  const facts = (s.facts || []).map(([k, v]) => `<div><dt>${escapeHtml(k)}</dt><dd>${v}</dd></div>`).join("");
  const side = s.term
    ? `<pre class="ed-term">${s.term.join("\n")}</pre>`
    : s.race
      ? raceHtml(s.race)
      : `<ul class="ed-chips">${(s.chips || []).map((c, i) => `<li style="--k:${i}">${escapeHtml(c)}</li>`).join("")}</ul>`;
  return `<div class="ed"><div class="ed-text"><h3 class="ed-title"><svg class="i" aria-hidden="true"><use href="#${s.icon}"/></svg>${escapeHtml(s.label)}</h3><p class="ed-line">${escapeHtml(s.line)}</p><dl class="ed-facts">${facts}</dl></div>${side}</div>`;
}

/* Pull receipt values into the model: the configure lane rows and the large-project summary. */
function applyData(model, { bench, giants, extra } = {}) {
  const row = (list, name) => (Array.isArray(list) ? list.find((r) => String(r?.name || "") === name) : null);
  const set = (id, r, speedup) => {
    const s = model.stages.find((x) => x.id === id);
    if (!s?.race || !r || !finite(r.weftiMedianMs ?? r.weftiMs) || !finite(r.cmakeMedianMs ?? r.baseMs)) return;
    s.race = { ...s.race, wefti: r.weftiMedianMs ?? r.weftiMs, base: r.cmakeMedianMs ?? r.baseMs, speedup: finite(speedup) ? speedup : r.speedup };
  };
  const setFact = (id, label, value) => {
    const stage = model.stages.find((s) => s.id === id);
    stage.facts = stage.facts.map(([key, current]) => [key, key === label ? value : current]);
  };
  set("probe", row(extra?.benchConfigure, "synthetic (warm probe-cache configure)"), bench?.warmProbeSpeedup?.value);
  const noop = row(extra?.benchEval, "configure 500 targets (warm)");
  set("f0", noop);
  if (finite(noop?.weftiMedianMs) && finite(noop?.cmakeMedianMs) && finite(noop?.speedup)) {
    const ms = new Intl.NumberFormat("en-US", { minimumFractionDigits: 1, maximumFractionDigits: 1 });
    setFact("r0", "500 targets", `${ms.format(noop.weftiMedianMs)} ms vs ${ms.format(noop.cmakeMedianMs)} ms (${noop.speedup.toFixed(2)}×)`);
  }
  const duck = Array.isArray(giants?.projects) ? giants.projects.find((p) => String(p?.name || "").toLowerCase() === "duckdb") : null;
  if (duck?.incrementalLeaf) set("replay", { weftiMs: duck.incrementalLeaf.weftiMedianMs, baseMs: duck.incrementalLeaf.cmakeMedianMs, speedup: duck.incrementalLeaf.speedup });
  const geo = giants?.summary?.incrementalLeafSpeedupGeomean;
  if (finite(geo)) {
    setFact("replay", "Large projects", `<span data-metric="leaf-geomean">${geo.toFixed(2)}×</span> faster after a leaf edit`);
  }
  const p95 = bench?.incrementalLeafP95Ms?.value;
  if (finite(p95)) {
    setFact("replay", "64 directories", `${p95.toFixed(1)} ms p95 after a leaf edit`);
  }
}

export function initPipeline(root, motion) {
  if (!root || typeof root.querySelector !== "function") return null;
  const bar = root.querySelector("[data-pipe-stages]");
  const detail = root.querySelector("[data-pipe-inspector]");
  const bird = root.querySelector(".engine-bird");
  if (!bar || !detail) return null;
  const reduced = typeof window !== "undefined" && window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;
  const buttons = Array.from(bar.querySelectorAll("[data-stage-btn]"));
  const order = buttons.map((b) => b.dataset.stageBtn);
  let selected = order[0];
  let timer = null;
  let cycle = null;
  let userTook = false;

  const placeBird = () => {
    const btn = buttons.find((b) => b.dataset.stageBtn === selected);
    if (!bird || !btn) return;
    const track = bird.parentElement.getBoundingClientRect();
    const r = btn.getBoundingClientRect();
    bird.style.setProperty("--bx", `${Math.round(r.left - track.left + r.width / 2)}px`);
    bird.style.setProperty("--by", `${Math.round(r.top - track.top)}px`);
    root.style.setProperty("--done", String(order.indexOf(selected) / Math.max(1, order.length - 1)));
  };

  const hop = () => {
    if (!bird || reduced) return;
    bird.classList.remove("is-hop");
    void bird.offsetWidth;
    bird.classList.add("is-hop");
  };

  const select = (id, animate = true) => {
    if (!id) return;
    const changed = id !== selected;
    selected = id;
    buttons.forEach((b) => {
      const on = b.dataset.stageBtn === id;
      b.setAttribute("aria-selected", String(on));
      b.tabIndex = on ? 0 : -1;
      b.classList.toggle("is-passed", order.indexOf(b.dataset.stageBtn) < order.indexOf(id));
      if (on && b.id) detail.setAttribute("aria-labelledby", b.id);
    });
    placeBird();
    if (changed) hop();
    if (!animate || !changed || reduced) { detail.innerHTML = renderDetail(PIPELINE_MODEL, id); return; }
    detail.classList.add("is-swapping");
    clearTimeout(timer);
    timer = setTimeout(() => {
      detail.innerHTML = renderDetail(PIPELINE_MODEL, selected);
      detail.classList.remove("is-swapping");
    }, 150);
  };

  const stop = () => { clearInterval(cycle); cycle = null; };
  const start = () => {
    if (reduced || userTook || cycle) return;
    cycle = setInterval(() => select(order[(order.indexOf(selected) + 1) % order.length]), 4200);
  };
  const take = () => { userTook = true; stop(); };

  initRovingGroup(bar, "[data-stage-btn]", (b) => { take(); select(b.dataset.stageBtn); });
  bar.addEventListener("pointerdown", take);
  root.addEventListener("focusin", take);
  bird?.addEventListener("click", hop);
  select(selected, false);
  if (typeof window !== "undefined") window.addEventListener("resize", placeBird, { passive: true });
  if (typeof IntersectionObserver !== "undefined") {
    new IntersectionObserver((entries) => {
      const on = entries.some((e) => e.isIntersecting);
      root.classList.toggle("is-running", on);
      if (on) { placeBird(); start(); } else stop();
    }, { threshold: 0.35 }).observe(root);
  } else {
    root.classList.add("is-running");
  }
  motion?.observeLoop?.(root);
  return {
    setData(data) {
      applyData(PIPELINE_MODEL, data);
      detail.innerHTML = renderDetail(PIPELINE_MODEL, selected);
    }
  };
}
