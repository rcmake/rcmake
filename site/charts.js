/* wefti SVG and HTML chart builders, plus one small browser controller (mountChart) that binds them. MIT OR Apache-2.0. */

import { escapeHtml, formatNumber, formatPercent, normalizeStatus, statusHtml } from "./app.js";

const STATUS_META = {
  pass: { id: "i-check", word: "pass" },
  partial: { id: "i-differs", word: "partial" },
  fail: { id: "i-cross", word: "fail" },
  pending: { id: "i-unmeasured", word: "pending" }
};

export function isMeasured(v) {
  return typeof v === "number" && Number.isFinite(v);
}

const safeText = (v) => (typeof v === "string" ? escapeHtml(v) : isMeasured(v) ? escapeHtml(v) : "");

export function formatSpeed(v) {
  return isMeasured(v) && v > 0 ? v.toFixed(2) : null;
}

export function normalizeGiants(benchTrack) {
  const gb = benchTrack?.giantsBenchmark;
  if (gb && Array.isArray(gb.projects) && gb.projects.length > 0) return gb;
  const rg = benchTrack?.realGiants;
  if (!Array.isArray(rg) || rg.length === 0) return null;
  const projects = rg.map((item) => ({
    name: item?.project || item?.name || "",
    repository: item?.repository || "",
    version: item?.version || "",
    status: normalizeStatus(item?.status),
    note: item?.note || "",
    cold: {
      speedup: item?.coldConfigureSpeedup ?? null,
      weftiMedianMs: item?.weftiMedianMs ?? null,
      cmakeMedianMs: item?.oracleMedianMs ?? null,
      weftiPeakRssMiB: item?.peakRssMiB ?? null
    },
    warmProbe: {
      speedup: item?.warmProbeSpeedup ?? null
    },
    incrementalLeaf: {
      weftiP95Ms: item?.incrementalLeafP95Ms ?? null
    }
  }));
  const statuses = projects.map((p) => p.status);
  const status = statuses.includes("fail") ? "fail" : statuses.every((s) => s === "pass") ? "pass" : statuses.some((s) => s !== "pending") ? "partial" : "pending";
  return { label: "Real-world large projects", status, projects };
}

export function statusIcon(status) {
  const s = normalizeStatus(status);
  const m = STATUS_META[s];
  return `<span class="st st-${s}" data-status="${s}"><svg class="i" aria-hidden="true"><use href="#${m.id}"/></svg><span class="visually-hidden">${m.word}</span></span>`;
}

export function inlineBar(ratio, status) {
  const s = normalizeStatus(status);
  if (!isMeasured(ratio) || ratio < 0) return '<div class="bar-track inline-bar is-pending" data-loop data-status="pending" aria-hidden="true"></div>';
  const v = Number(Math.max(0.03, Math.min(1, ratio)).toFixed(4));
  const cls = s === "fail" ? "is-fail" : s === "partial" ? "is-partial" : "is-pass";
  return `<div class="bar-track inline-bar" data-status="${s}" aria-hidden="true"><div class="bar-fill ${cls}" style="--v:${v}"></div></div>`;
}

export function speedupBars({ label, baseline = "", value, unit = "x", status, testId } = {}) {
  const lbl = safeText(label);
  const sub = safeText(baseline);
  const nameBlock = sub ? `<div class="speed-name"><span>${lbl}</span><span class="speed-sub">${sub}</span></div>` : `<div class="speed-name">${lbl}</div>`;
  const measured = isMeasured(value) && value > 0;
  const attrs = testId ? ` data-test="${safeText(testId)}"` : "";
  if (!measured) {
    return `<figure class="speed-group" aria-label="${lbl}. Pending." data-status="pending"${attrs}>${nameBlock}<div class="speed-lanes"><div class="speed-lane"><span class="speed-bin">cmake 4.5.1</span><div class="bar-track is-pending" data-loop></div><span class="speed-val dim"><span data-value></span>pending</span></div><div class="speed-lane"><span class="speed-bin is-wefti">wefti</span><div class="bar-track is-pending" data-loop></div><span class="speed-val dim"><span data-value></span>pending</span></div></div></figure>`;
  }
  const st = normalizeStatus(status === "pending" ? "pass" : status);
  const isRatio = unit === "x";
  const u = isRatio ? "x" : safeText(unit) ? ` ${safeText(unit)}` : "";
  let cmScale = "1";
  let rcScale = "1";
  let spd = `${formatSpeed(value)}${u}`;
  let rcCls = "is-wefti";
  let ariaText = `${lbl}. CMake 4.5.1 is the 1.00 times baseline, and wefti is ${formatSpeed(value)}${isRatio ? " times" : ` ${unit}`}.`;
  if (isRatio) {
    if (value > 1) {
      rcScale = String(Number(Math.min(1, Math.max(0.02, 1 / value)).toFixed(4)));
      spd = `${formatSpeed(value)}x faster`;
      ariaText = `${lbl}. CMake 4.5.1 is the 1.00 times baseline, and wefti is ${formatSpeed(value)} times faster.`;
    } else if (value < 1) {
      const slower = (1 / value).toFixed(2);
      cmScale = String(Number(Math.min(1, Math.max(0.02, value)).toFixed(4)));
      rcScale = "1";
      spd = `${slower}x slower`;
      rcCls = st === "fail" ? "is-fail" : "is-partial";
      ariaText = `${lbl}. CMake 4.5.1 is the 1.00 times baseline, and wefti is ${slower} times slower.`;
    } else {
      spd = "1.00x";
      ariaText = `${lbl}. wefti matches CMake 4.5.1 at 1.00 times.`;
    }
  } else {
    rcScale = String(Number(Math.min(1, Math.max(0.02, 1 / value)).toFixed(4)));
  }
  return `<figure class="speed-group" aria-label="${escapeHtml(ariaText)}" data-status="${st}"${attrs}>${nameBlock}<div class="speed-lanes"><div class="speed-lane"><span class="speed-bin">cmake 4.5.1</span><div class="bar-track"><div class="bar-fill is-cmake" style="--v:${cmScale}" data-scale="${cmScale}"></div></div><span class="speed-val dim" data-value>1.00${u}</span></div><div class="speed-lane"><span class="speed-bin is-wefti">wefti</span><div class="bar-track"><div class="bar-fill ${rcCls}" style="--v:${rcScale}" data-scale="${rcScale}" data-test="speed-bar-wefti"></div></div><span class="speed-val" data-value>${spd}</span></div></div></figure>`;
}

export function statRow({ label, value, unit = "", baseline = "", status, testId } = {}) {
  const lbl = safeText(label);
  const base = safeText(baseline);
  const attrs = testId ? ` data-test="${safeText(testId)}"` : "";
  if (!isMeasured(value) || value < 0) {
    return `<figure class="stat-card" aria-label="${lbl}. Pending." data-status="pending"${attrs}><div class="stat-num is-pending"><span data-value></span>pending</div><figcaption class="stat-label">${lbl}</figcaption>${base ? `<div class="stat-base">${base}</div>` : ""}</figure>`;
  }
  const st = normalizeStatus(status === "pending" ? "pass" : status);
  const u = safeText(unit);
  const fmt = `${formatNumber(value)}${u ? ` ${u}` : ""}`;
  return `<figure class="stat-card" aria-label="${lbl}. wefti is ${fmt}." data-status="${st}"${attrs}><div class="stat-num" data-value>${fmt}</div><figcaption class="stat-label">${lbl}</figcaption>${base ? `<div class="stat-base">${base}</div>` : ""}</figure>`;
}

export function compactNumber(v) {
  if (!isMeasured(v)) return null;
  if (Math.abs(v) >= 1e6) return `${Number((v / 1e6).toFixed(v % 1e6 === 0 ? 0 : 1))}M`;
  if (Math.abs(v) >= 1e4) return `${Number((v / 1e3).toFixed(0))}K`;
  return formatNumber(v);
}

export function statTile({ label, value, total, unit = "", detail = "", status, tag = "", testId } = {}) {
  const lbl = safeText(label);
  const attrs = testId ? ` data-test="${safeText(testId)}"` : "";
  const ok = isMeasured(value);
  const st = ok ? normalizeStatus(status) : "pending";
  const main = ok
    ? `${escapeHtml(formatNumber(value))}${isMeasured(total) ? `<span class="tile-total"> / ${escapeHtml(formatNumber(total))}</span>` : ""}${unit ? `<span class="tile-unit">${safeText(unit)}</span>` : ""}`
    : `<span class="tile-pending">${isMeasured(total) ? `${escapeHtml(formatNumber(total))}${unit ? ` ${safeText(unit)}` : ""}` : "pending"}</span>`;
  const foot = ok ? safeText(detail) : "pending";
  const ariaParts = [
    `${lbl}.`,
    ok
      ? `${formatNumber(value)}${isMeasured(total) ? ` of ${formatNumber(total)}` : ""}${unit ? ` ${unit}` : ""}.`
      : "Pending."
  ];
  if (ok && detail) ariaParts.push(`${String(detail).replace(/\.$/, "")}.`);
  if (ok && tag) ariaParts.push(`${String(tag).replace(/\.$/, "")}.`);
  const aria = ariaParts.join(" ");
  return `<figure class="tile" data-status="${st}" aria-label="${escapeHtml(aria)}"${attrs}><div class="tile-num" data-value>${main}</div><figcaption class="tile-label">${lbl}</figcaption><div class="tile-foot">${statusIcon(st)}<span>${foot}</span>${tag ? `<span class="tile-tag">${safeText(tag)}</span>` : ""}</div></figure>`;
}

export function osStripsHtml(platforms, { testPrefix = "os-strip" } = {}) {
  return (platforms || []).map((p) => {
    const hasCases = isMeasured(p.casesPassed) && isMeasured(p.casesTotal) && p.casesTotal > 0;
    const hasCount = isMeasured(p.suitesPassed) && isMeasured(p.suitesTotal) && p.suitesTotal > 0;
    const pct = isMeasured(p.passRate)
      ? Math.min(100, Math.max(0, p.passRate))
      : hasCases ? (p.casesPassed / p.casesTotal) * 100
      : hasCount ? (p.suitesPassed / p.suitesTotal) * 100
      : null;
    const st = pct === null ? "pending" : normalizeStatus(p.status);
    const name = String(p.name || "").split(" ")[0];
    const arch = String(p.name || "").split(" ").slice(1).join(" ");
    const valLabel = hasCases
      ? (isMeasured(p.passRate) ? `${formatPercent(p.passRate)} \u00b7 ${formatNumber(p.casesPassed)} / ${formatNumber(p.casesTotal)} cases` : `${formatNumber(p.casesPassed)} / ${formatNumber(p.casesTotal)} cases`)
      : hasCount
        ? `${formatNumber(p.suitesPassed)} / ${formatNumber(p.suitesTotal)} suites`
        : formatPercent(pct);
    const value = pct === null
      ? `<span class="dim"><span data-value></span>${escapeHtml(formatNumber(p.suitesTotal) ?? "")} suites</span>`
      : `<span data-value>${escapeHtml(valLabel)}</span>`;
    const bar = pct === null
      ? '<div class="bar-track is-pending" data-loop aria-hidden="true"></div>'
      : `<div class="bar-track" aria-hidden="true"><div class="bar-fill ${st === "fail" ? "is-fail" : st === "partial" ? "is-partial" : "is-pass"}" style="--v:${Number(Math.max(0.01, pct / 100).toFixed(4))}"></div></div>`;
    const aria = pct === null
      ? `${p.name}. ${p.suitesTotal} Tests/RunCMake suites pending.`
      : `${p.name}. ${hasCases ? `${formatNumber(p.casesPassed)} of ${formatNumber(p.casesTotal)} Tests/RunCMake cases` : hasCount ? `${p.suitesPassed} of ${p.suitesTotal} Tests/RunCMake suites` : formatPercent(pct)} pass.`;
    return `<figure class="os-strip" data-status="${st}" aria-label="${escapeHtml(aria)}" data-test="${escapeHtml(testPrefix)}-${escapeHtml(p.id)}"><div class="os-head"><span class="os-name">${escapeHtml(name)}<span class="os-arch">${escapeHtml(arch)}</span></span><span class="os-val">${value}${statusIcon(st)}</span></div>${bar}</figure>`;
  }).join("");
}

export function horizontalBar({ label, passed, total, rate, status, testId, detail = "" } = {}) {
  const lbl = safeText(label);
  const hasCounts = isMeasured(passed) && isMeasured(total) && total > 0 && passed >= 0;
  const pct = isMeasured(rate) && rate >= 0 ? Math.min(100, rate) : hasCounts ? Math.min(100, (passed / total) * 100) : null;
  const attrs = testId ? ` data-test="${safeText(testId)}"` : "";
  const titleAttr = detail ? ` title="${safeText(detail)}"` : "";
  if (pct === null) {
    const scope = isMeasured(total) && total > 0 ? `/ ${formatNumber(total)}` : "pending";
    return `<div class="hbar-row" data-status="pending"${attrs}${titleAttr}><span class="hbar-label">${lbl}</span><div class="bar-track is-pending" data-loop></div><span class="hbar-val dim"><span data-value></span>${escapeHtml(scope)}</span><span class="hbar-status">${statusIcon("pending")}</span></div>`;
  }
  const st = normalizeStatus(status);
  const v = Number(Math.max(0.01, Math.min(1, pct / 100)).toFixed(4));
  const val = hasCounts ? `${formatNumber(passed)} / ${formatNumber(total)}` : formatPercent(pct);
  const cls = st === "fail" ? "is-fail" : st === "partial" ? "is-partial" : "is-pass";
  return `<div class="hbar-row" data-status="${st}"${attrs}${titleAttr}><span class="hbar-label">${lbl}</span><div class="bar-track"><div class="bar-fill ${cls}" style="--v:${v}"></div></div><span class="hbar-val" data-value>${escapeHtml(val)}</span><span class="hbar-status">${statusIcon(st)}</span></div>`;
}

export function arcPath(cx, cy, r, startDeg, endDeg) {
  const x = isMeasured(cx) ? cx : 44;
  const y = isMeasured(cy) ? cy : 44;
  const rad = isMeasured(r) && r > 0 ? r : 1;
  const s = isMeasured(startDeg) ? startDeg : 0;
  const span = Math.max(0.01, Math.min(359.99, (isMeasured(endDeg) ? endDeg : s) - s));
  const sR = ((s - 90) * Math.PI) / 180;
  const eR = ((s + span - 90) * Math.PI) / 180;
  return `M ${(x + rad * Math.cos(sR)).toFixed(2)} ${(y + rad * Math.sin(sR)).toFixed(2)} A ${rad.toFixed(2)} ${rad.toFixed(2)} 0 ${span > 180 ? 1 : 0} 1 ${(x + rad * Math.cos(eR)).toFixed(2)} ${(y + rad * Math.sin(eR)).toFixed(2)}`;
}

export function segmentRing({ passed, total, status, size = 88, stroke = 6, gapDeg = 1.25, preFreeze = false } = {}) {
  const sz = isMeasured(size) && size > 16 ? Math.round(size) : 88;
  const sw = isMeasured(stroke) && stroke > 0 ? stroke : 6;
  const gap = isMeasured(gapDeg) && gapDeg >= 0 ? gapDeg : 1.25;
  const rawTotal = isMeasured(total) && total > 0 ? Math.floor(total) : 0;
  const n = Math.min(64, rawTotal);
  const c = sz / 2;
  const r = Math.max(4, (sz - sw) / 2);
  const ok = rawTotal > 0 && isMeasured(passed) && passed >= 0;
  const rawPassed = ok ? Math.min(rawTotal, Math.floor(passed)) : 0;
  let segHit = 0;
  if (ok) {
    segHit = rawTotal === n ? rawPassed : Math.round((rawPassed / rawTotal) * n);
    if (rawPassed < rawTotal && n > 1 && segHit >= n) segHit = n - 1;
    if (rawPassed > 0 && segHit === 0) segHit = 1;
  }
  const step = n > 0 ? 360 / n : 0;
  const arc = n > 0 ? Math.max(0.8, step - gap) : 0;
  const len = Number((r * ((arc * Math.PI) / 180)).toFixed(2));
  const st = ok ? (preFreeze ? "partial" : normalizeStatus(status)) : "pending";
  let paths = "";
  for (let i = 0; i < n; i += 1) {
    const start = i * step + gap / 2;
    const d = arcPath(c, c, r, start, start + arc);
    if (!ok) paths += `<path class="ring-seg is-pending" data-seg-status="pending" d="${d}"/>`;
    else {
      const segSt = preFreeze ? "partial" : i < segHit ? "pass" : st === "partial" ? "partial" : "fail";
      paths += `<path class="ring-seg is-${segSt}" data-seg-status="${segSt}" d="${d}" stroke-width="${sw}" stroke-dasharray="${len}" style="--len:${len};--seg-i:${i}"/>`;
    }
  }
  const centerLabel = rawTotal > 0 ? `${compactNumber(rawPassed)}/${compactNumber(rawTotal)}` : "-";
  const pendingLabel = rawTotal > 0 ? compactNumber(rawTotal) : "-";
  const center = ok
    ? `<text class="ring-val" x="${c}" y="${(c + 6).toFixed(1)}" text-anchor="middle" data-value>${escapeHtml(centerLabel)}</text>`
    : `<text class="ring-val is-pending" x="${c}" y="${(c + 2).toFixed(1)}" text-anchor="middle">${escapeHtml(pendingLabel)}</text><text class="ring-sub" x="${c}" y="${(c + 16).toFixed(1)}" text-anchor="middle">pending</text>`;
  return `<svg class="ring-svg" width="${sz}" height="${sz}" viewBox="0 0 ${sz} ${sz}" data-status="${st}" aria-hidden="true">${paths}${center}</svg>`;
}

export function rateArc({ rate, status, size = 88, stroke = 6 } = {}) {
  const sz = isMeasured(size) && size > 16 ? Math.round(size) : 88;
  const sw = isMeasured(stroke) && stroke > 0 ? stroke : 6;
  const c = sz / 2;
  const r = Math.max(4, (sz - sw) / 2);
  if (!isMeasured(rate) || rate < 0) {
    return `<svg class="ring-svg" width="${sz}" height="${sz}" viewBox="0 0 ${sz} ${sz}" data-status="pending" aria-hidden="true"><path class="ring-seg is-pending" d="${arcPath(c, c, r, 0, 359.99)}"/><text class="ring-sub" x="${c}" y="${(c + 4).toFixed(1)}" text-anchor="middle">pending</text></svg>`;
  }
  const pct = Math.max(0, Math.min(100, rate));
  const deg = Math.max(0.5, (pct / 100) * 359.99);
  const len = Number((r * ((deg * Math.PI) / 180)).toFixed(2));
  const st = normalizeStatus(status);
  const cls = st === "fail" ? "is-fail" : st === "partial" ? "is-partial" : "is-pass";
  return `<svg class="ring-svg" width="${sz}" height="${sz}" viewBox="0 0 ${sz} ${sz}" data-status="${st}" aria-hidden="true"><path fill="none" stroke="var(--line)" stroke-width="${sw}" d="${arcPath(c, c, r, 0, 359.99)}"/><path class="ring-seg ${cls}" d="${arcPath(c, c, r, 0, deg)}" stroke-width="${sw}" stroke-dasharray="${len}" style="--len:${len}"/><text class="ring-val" x="${c}" y="${(c + 6).toFixed(1)}" text-anchor="middle" data-value>${escapeHtml(formatPercent(pct))}</text></svg>`;
}

export function waffle({ passed, attempted = null, total, cols = 53, rows = 7, status, cell = 7, gap = 2 } = {}) {
  const c = isMeasured(cols) && cols > 0 ? Math.min(100, Math.floor(cols)) : 53;
  const r = isMeasured(rows) && rows > 0 ? Math.min(40, Math.floor(rows)) : 7;
  const sz = isMeasured(cell) && cell > 0 ? cell : 7;
  const g = isMeasured(gap) && gap >= 0 ? gap : 2;
  const n = isMeasured(total) && total > 0 ? Math.min(c * r, Math.floor(total)) : 0;
  const ok = n > 0 && isMeasured(passed) && passed >= 0;
  const hit = ok ? Math.min(n, Math.floor(passed)) : 0;
  const cap = ok && isMeasured(attempted) && attempted >= hit ? Math.min(n, Math.floor(attempted)) : n;
  const st = ok ? normalizeStatus(status) : "pending";
  let rects = "";
  for (let i = 0; i < n; i += 1) {
    const col = i % c;
    const row = Math.floor(i / c);
    const cls = !ok || i >= cap ? "is-pending" : i < hit ? "is-pass" : "is-fail";
    rects += `<rect class="wf-cell ${cls}" x="${col * (sz + g)}" y="${row * (sz + g)}" width="${sz}" height="${sz}" rx="${(sz * 0.32).toFixed(1)}" style="--c:${col}"/>`;
  }
  return `<svg class="waffle-svg" viewBox="0 0 ${c * (sz + g) - g} ${r * (sz + g) - g}" data-status="${st}" data-cells="${n}" aria-hidden="true">${rects}</svg>`;
}

export function waffleRowsHtml(platforms, { cell = 7, gap = 2, testPrefix = "waffle" } = {}) {
  return (platforms || []).map((p) => {
    const ok = isMeasured(p.suitesPassed);
    const st = ok ? normalizeStatus(p.status) : "pending";
    const aria = ok ? `${p.name}. ${p.suitesPassed} of ${p.suitesTotal} Tests/RunCMake suites pass.` : `${p.name}. ${p.suitesTotal} Tests/RunCMake suites pending.`;
    const attempted = p.partial ? (p.reportedSuites ?? p.completedSuites) : p.suitesTotal;
    const visual = ok
      ? waffle({ passed: p.suitesPassed, attempted, total: p.suitesTotal, cols: 53, rows: 7, status: st, cell, gap })
      : '<div class="bar-track waffle-pending-bar is-pending" data-loop data-status="pending" aria-hidden="true"></div>';
    const footParts = [];
    if (ok) {
      if (isMeasured(p.passRate)) footParts.push(formatPercent(p.passRate));
      footParts.push(`${formatNumber(p.suitesPassed)} of ${formatNumber(p.suitesTotal)} suites pass`);
      if (isMeasured(p.casesPassed) && isMeasured(p.casesTotal)) {
        footParts.push(`${formatNumber(p.casesPassed)} / ${formatNumber(p.casesTotal)} cases`);
      }
      if (p.partial && isMeasured(p.completedSuites) && isMeasured(p.expectedSuites)) {
        if (isMeasured(p.reportedSuites) && p.reportedSuites > p.completedSuites) {
          const incomplete = p.reportedSuites - p.completedSuites;
          footParts.push(`partial run, ${formatNumber(p.completedSuites)} complete and ${formatNumber(incomplete)} incomplete of ${formatNumber(p.expectedSuites)} suites`);
        } else {
          footParts.push(`partial run, ${formatNumber(p.completedSuites)} of ${formatNumber(p.expectedSuites)} suites completed`);
        }
      }
    } else {
      footParts.push(`${formatNumber(p.suitesTotal)} RunCMake suites`);
    }
    return `<figure class="waffle-row${ok ? "" : " is-pending-row"}" aria-label="${escapeHtml(aria)}" data-status="${st}" data-test="${escapeHtml(testPrefix)}-${escapeHtml(p.id)}"><div class="waffle-head"><div class="waffle-os"><span class="waffle-name">${escapeHtml(p.name)}</span><span class="waffle-tc">${escapeHtml(p.toolchain)}</span></div>${statusHtml(st)}</div>${visual}<div class="waffle-foot"><span>${escapeHtml(footParts.join(" \u00b7 "))}</span></div></figure>`;
  }).join("");
}

export function fuzzGaugeCard({ label, passed, failures, status, summary, detail = "", testId, preFreeze = false } = {}) {
  const ok = isMeasured(passed);
  const st = ok ? (preFreeze ? "partial" : normalizeStatus(status)) : "pending";
  const lbl = safeText(label);
  const failCount = failures ?? 0;
  const subText = failCount === 0 ? "0 panics" : failCount === 1 ? "1 failure" : `${formatNumber(failCount)} failures`;
  const aria = ok ? `${lbl}. ${formatNumber(passed)} inputs, ${subText}.${preFreeze ? " Pre-freeze baseline." : ""}` : `${lbl}. Pending.`;
  const titleAttr = detail ? ` title="${safeText(detail)}"` : "";
  return `<div class="gauge-card" data-status="${st}"${testId ? ` data-test="${safeText(testId)}"` : ""}${titleAttr}><figure class="gauge-fig" aria-label="${escapeHtml(aria)}"><div class="fuzz-box">${ok ? `<span class="fuzz-num" data-fuzz-target="${passed}" data-value>${escapeHtml(formatNumber(passed))}</span><div class="fuzz-bar" aria-hidden="true"><div class="fuzz-bar-fill"></div></div><span class="gauge-sub">${escapeHtml(subText)}</span>` : '<span class="fuzz-num dim"><span data-value></span>pending</span>'}</div><figcaption class="gauge-label">${lbl}</figcaption></figure>${summary ? `<div class="gate-summary">${safeText(summary)}</div>` : ""}</div>`;
}

export function ringGaugeCard({ label, passed, total, status, summary, sub = "", detail = "", testId, preFreeze = false } = {}) {
  const ok = isMeasured(passed) && isMeasured(total) && total > 0;
  const st = ok ? (preFreeze ? "partial" : normalizeStatus(status)) : "pending";
  const lbl = safeText(label);
  const aria = ok ? `${lbl}. ${passed} of ${total} pass.${sub ? ` ${sub}.` : ""}${preFreeze ? " Pre-freeze baseline." : ""}` : `${lbl}. Pending.`;
  const titleAttr = detail ? ` title="${safeText(detail)}"` : "";
  return `<div class="gauge-card" data-status="${st}"${testId ? ` data-test="${safeText(testId)}"` : ""}${titleAttr}><figure class="gauge-fig" aria-label="${escapeHtml(aria)}">${segmentRing({ passed, total, status: st, preFreeze })}<figcaption class="gauge-label">${lbl}</figcaption></figure>${sub ? `<div class="gauge-sub">${safeText(sub)}</div>` : ""}${summary ? `<div class="gate-summary">${safeText(summary)}</div>` : ""}</div>`;
}

export function shardHeatmap(shards, { cols = 8 } = {}) {
  const c = isMeasured(cols) && cols > 0 ? Math.floor(cols) : 8;
  return (Array.isArray(shards) ? shards : []).map((s, idx) => {
    const id = isMeasured(s?.shard) ? Math.floor(s.shard) : idx;
    const st = normalizeStatus(s?.status);
    const hasScored = isMeasured(s?.portsPassed) && isMeasured(s?.portsTotal) && s.portsTotal > 0 && s.portsPassed >= 0;
    const measured = hasScored || st !== "pending";
    const pct = hasScored ? (s.portsPassed / s.portsTotal) * 100 : -1;
    const bucket = !measured ? "is-pending" : !hasScored ? "hm-0" : pct >= 100 ? "hm-4" : pct >= 99 ? "hm-3" : pct >= 95 ? "hm-2" : pct >= 80 ? "hm-1" : "hm-0";
    const cls = `hm-cell ${bucket}${st === "fail" ? " is-fail" : st === "partial" ? " is-partial" : ""}`;
    const tip = hasScored
      ? `shard ${id} \u00b7 ${formatNumber(s.portsPassed)} / ${formatNumber(s.portsTotal)} ports${isMeasured(s.durationSeconds) ? ` \u00b7 ${Math.round(s.durationSeconds)} s` : ""}`
      : measured
        ? `shard ${id} \u00b7 ${st}${isMeasured(s?.portsInspected) ? ` \u00b7 ${formatNumber(s.portsInspected)} inspected` : ""}`
        : `shard ${id} \u00b7 pending`;
    return `<button type="button" class="${cls}" data-shard="${id}" data-status="${st}" style="--diag:${Math.floor(idx / c) + (idx % c)}" tabindex="${idx === 0 ? 0 : -1}" aria-pressed="false" data-tip="${escapeHtml(tip)}" aria-label="${escapeHtml(tip)}">${String(id).padStart(2, "0")}</button>`;
  }).join("");
}

/* Benchmark comparison charts. The builders return SVG strings sized to a measured pixel width, so text stays crisp at every size. */

const PROJECT_NAMES = { duckdb: "DuckDB", opencv: "OpenCV", protobuf: "Protobuf", qtbase: "Qt Base", "llvm-project": "LLVM", llvm: "LLVM" };

export const GIANT_SCENARIOS = Object.freeze({
  cold: { label: "Cold", summary: "coldSpeedupGeomean" },
  warmProbe: { label: "Warm probe cache", summary: "warmProbeSpeedupGeomean" },
  incrementalLeaf: { label: "Leaf edit", summary: "incrementalLeafSpeedupGeomean" }
});

/* The chart toggle on the home and benchmark pages. Peak memory is a view, not a scenario, so the workload list stays time-only. */
export const GIANT_VIEWS = Object.freeze({
  cold: { label: "Cold", metric: "time" },
  warmProbe: { label: "Warm cache", metric: "time" },
  incrementalLeaf: { label: "Leaf edit", metric: "time" },
  peakRss: { label: "Memory", metric: "memory" }
});

export function formatMiBShort(mib) {
  if (!isMeasured(mib) || mib < 0) return null;
  return `${mib.toFixed(mib >= 100 ? 0 : 1)} MiB`;
}

const maxOf = (values) => {
  const v = values.filter((x) => isMeasured(x) && x > 0);
  return v.length ? Math.max(...v) : null;
};

/* One row per large project with the highest peak RSS of each tool across the three scenarios. */
export function giantMemoryRows(giants) {
  const projects = Array.isArray(giants?.projects) ? giants.projects : [];
  return projects.map((p) => {
    const runs = Object.keys(GIANT_SCENARIOS).map((k) => p?.[k] || {});
    const id = String(p?.name || "");
    return {
      id,
      label: PROJECT_NAMES[id.toLowerCase()] || id,
      sub: String(p?.version || ""),
      group: "giants",
      scenario: "Peak memory",
      weftiRss: maxOf(runs.map((r) => r.weftiPeakRssMiB)),
      baseRss: maxOf(runs.map((r) => r.cmakePeakRssMiB))
    };
  }).filter((r) => r.weftiRss !== null && r.baseRss !== null);
}

export function giantViewRows(giants, view) {
  return GIANT_VIEWS[view]?.metric === "memory" ? giantMemoryRows(giants) : giantChartRows(giants, view);
}

export function giantViewSvg({ giants, view = "warmProbe", width = 720 } = {}) {
  const v = GIANT_VIEWS[view] ? view : "warmProbe";
  const memory = GIANT_VIEWS[v].metric === "memory";
  const label = memory ? "Peak memory on five large C++ projects" : `${GIANT_SCENARIOS[v].label} configure time on five large C++ projects`;
  return pairedBarsSvg({ rows: giantViewRows(giants, v), width, label, metric: memory ? "memory" : "time" });
}

/* Short HTML note beside the toggle: the geometric mean speedup, or the largest peak memory of each tool. */
export function giantViewNote(giants, view) {
  if (GIANT_VIEWS[view]?.metric === "memory") {
    const rows = giantMemoryRows(giants);
    const w = isMeasured(giants?.summary?.weftiMaxPeakRssMiB) ? giants.summary.weftiMaxPeakRssMiB : maxOf(rows.map((r) => r.weftiRss));
    const b = isMeasured(giants?.summary?.cmakeMaxPeakRssMiB) ? giants.summary.cmakeMaxPeakRssMiB : maxOf(rows.map((r) => r.baseRss));
    return w !== null && b !== null ? `Largest peak <strong>${escapeHtml(formatMiBShort(w))}</strong> against ${escapeHtml(formatMiBShort(b))}` : "";
  }
  const key = GIANT_SCENARIOS[view]?.summary;
  const g = isMeasured(giants?.summary?.[key]) ? giants.summary[key] : geomean(giantChartRows(giants, view).map((r) => r.speedup));
  return isMeasured(g) ? `Geometric mean <strong>${escapeHtml(formatSpeed(g))}x</strong>` : "";
}

export function formatMsShort(ms) {
  if (!isMeasured(ms) || ms < 0) return null;
  if (ms >= 1000) return `${(ms / 1000).toFixed(ms >= 10000 ? 1 : 2)} s`;
  return `${ms.toFixed(ms >= 100 ? 0 : 1)} ms`;
}

export function formatMsExact(ms) {
  if (!isMeasured(ms) || ms < 0) return null;
  return `${ms.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })} ms`;
}

function rowSpeedup(row) {
  if (isMeasured(row?.speedup) && row.speedup > 0) return row.speedup;
  if (isMeasured(row?.weftiMs) && isMeasured(row?.baseMs) && row.weftiMs > 0) return row.baseMs / row.weftiMs;
  return null;
}

/* One row per large project for one scenario. Rows without both medians are dropped. */
export function giantChartRows(giants, scenario = "warmProbe") {
  const projects = Array.isArray(giants?.projects) ? giants.projects : [];
  return projects.map((p) => {
    const s = p?.[scenario] || {};
    const id = String(p?.name || "");
    return {
      id,
      label: PROJECT_NAMES[id.toLowerCase()] || id,
      sub: String(p?.version || ""),
      group: "giants",
      scenario: GIANT_SCENARIOS[scenario]?.label || "",
      weftiMs: s.weftiMedianMs ?? null,
      baseMs: s.cmakeMedianMs ?? null,
      speedup: s.speedup ?? null,
      weftiRss: s.weftiPeakRssMiB ?? null,
      baseRss: s.cmakePeakRssMiB ?? null
    };
  }).filter((r) => isMeasured(r.weftiMs) && isMeasured(r.baseMs) && r.weftiMs > 0 && r.baseMs > 0);
}

/* Every measured workload. `extra` is data/benchmarks-<version>.json and `giants` is the normalized giants track. */
export function workloadChartRows(extra, giants) {
  const rows = [];
  const push = (item, group) => {
    const name = String(item?.name || "");
    if (!name) return;
    rows.push({
      id: name,
      label: name,
      sub: "",
      group,
      weftiMs: item?.weftiMedianMs ?? null,
      baseMs: item?.cmakeMedianMs ?? null,
      speedup: item?.speedup ?? null,
      weftiRss: item?.weftiPeakRssMiB ?? null,
      baseRss: item?.cmakePeakRssMiB ?? null
    });
  };
  (Array.isArray(extra?.benchEval) ? extra.benchEval : []).forEach((item) => push(item, /^-[PE]\b/.test(String(item?.name || "")) ? "tools" : "configure"));
  (Array.isArray(extra?.benchConfigure) ? extra.benchConfigure : []).forEach((item) => push(item, "configure"));
  Object.keys(GIANT_SCENARIOS).forEach((scenario) => {
    giantChartRows(giants, scenario).forEach((r) => rows.push({ ...r, label: `${r.label} ${GIANT_SCENARIOS[scenario].label.toLowerCase()}`, id: `${r.id}-${scenario}` }));
  });
  return rows.filter((r) => rowSpeedup(r) !== null);
}

/* Rows for an optional peerBenchmarks list: [{ name, peer, weftiMs, peerMs, speedup?, weftiPeakRssMiB?, peerPeakRssMiB? }]. */
export function peerChartRows(list) {
  return (Array.isArray(list) ? list : []).map((item) => ({
    id: String(item?.name || item?.workload || ""),
    label: String(item?.name || item?.workload || ""),
    sub: String(item?.peer || item?.tool || ""),
    group: "peer",
    baseName: String(item?.peer || item?.tool || "Peer"),
    weftiMs: item?.weftiMs ?? item?.weftiMedianMs ?? null,
    baseMs: item?.peerMs ?? item?.peerMedianMs ?? null,
    speedup: item?.speedup ?? null,
    weftiRss: item?.weftiPeakRssMiB ?? null,
    baseRss: item?.peerPeakRssMiB ?? null
  })).filter((r) => r.label && isMeasured(r.weftiMs) && isMeasured(r.baseMs) && r.weftiMs > 0 && r.baseMs > 0);
}

/* Repeat configure rows: the warm rows of the configure lane, where nothing changed between two runs. */
export function noopChartRows(extra) {
  return (Array.isArray(extra?.benchEval) ? extra.benchEval : [])
    .filter((r) => /^configure \d+ targets \(warm\)$/.test(String(r?.name || "")))
    .map((r) => ({ id: r.name, label: String(r.name).replace(/^configure (\d+) targets.*$/, "$1 targets"), sub: "", group: "noop", scenario: "Repeat configure, nothing changed", weftiMs: r.weftiMedianMs, baseMs: r.cmakeMedianMs, speedup: r.speedup, weftiRss: r.weftiPeakRssMiB, baseRss: r.cmakePeakRssMiB }))
    .filter((r) => isMeasured(r.weftiMs) && isMeasured(r.baseMs) && r.weftiMs > 0 && r.baseMs > 0);
}

/* Peer scenarios in a stamped peerBenchmarks report. Memory appears when any run records peak RSS for both tools. */
const PEER_SCENARIOS = [
  { id: "cold configure", label: "Cold" },
  { id: "warm configure", label: "Warm" },
  { id: "incremental reconfigure", label: "Leaf edit" }
];

function peerRuns(peers) {
  return Array.isArray(peers?.runs) ? peers.runs : Array.isArray(peers) ? peers : [];
}

export function peerScenarios(peers) {
  const runs = peerRuns(peers);
  const list = PEER_SCENARIOS.filter((s) => peerScenarioRows(peers, s.id).length);
  if (runs.some((r) => isMeasured(r?.weftiPeakRssMiB) && isMeasured(r?.peerPeakRssMiB))) list.push({ id: "memory", label: "Memory" });
  return list;
}

/* One row per peer tool for a scenario, from its run with the most targets. Memory uses the cold runs. */
export function peerScenarioRows(peers, scenario) {
  const memory = scenario === "memory";
  const want = memory ? "cold configure" : scenario;
  const best = new Map();
  peerRuns(peers).forEach((r) => {
    if (String(r?.scenario || "cold configure") !== want) return;
    const key = String(r?.peerId || r?.peer || "");
    if (!key) return;
    const prev = best.get(key);
    if (!prev || (r?.targets || 0) > (prev?.targets || 0)) best.set(key, r);
  });
  return [...best.values()].flatMap((src) => peerChartRows([src]).map((row) => ({
    ...row,
    label: row.baseName,
    sub: isMeasured(src?.targets) ? `${formatNumber(src.targets)} targets` : "",
    scenario: memory ? "Peak memory, cold configure" : want
  }))).filter((row) => !memory || (isMeasured(row.weftiRss) && isMeasured(row.baseRss)));
}

export function geomean(values) {
  const v = (values || []).filter((x) => isMeasured(x) && x > 0);
  if (!v.length) return null;
  return Math.exp(v.reduce((a, x) => a + Math.log(x), 0) / v.length);
}

function tipAttrs(row, baseName) {
  const sp = rowSpeedup(row);
  const pairs = {
    "data-tip-title": row.sub && row.group !== "peer" ? `${row.label} ${row.sub}` : row.label,
    "data-tip-sub": row.scenario || (row.group === "peer" ? `against ${baseName}` : ""),
    "data-tip-base": baseName,
    "data-tip-w-ms": formatMsExact(row.weftiMs) || "",
    "data-tip-b-ms": formatMsExact(row.baseMs) || "",
    "data-tip-w-rss": isMeasured(row.weftiRss) ? `${row.weftiRss.toFixed(2)} MiB` : "",
    "data-tip-b-rss": isMeasured(row.baseRss) ? `${row.baseRss.toFixed(2)} MiB` : "",
    "data-tip-speed": sp === null ? "" : sp >= 1 ? `${sp.toFixed(2)}x faster` : `${(1 / sp).toFixed(2)}x slower`
  };
  return Object.entries(pairs).map(([k, v]) => `${k}="${escapeHtml(v)}"`).join(" ");
}

function rowAria(row, baseName) {
  const sp = rowSpeedup(row);
  const parts = [`${row.label}${row.sub && row.group !== "peer" ? ` ${row.sub}` : ""}.`];
  if (formatMsExact(row.weftiMs)) parts.push(`Wefti ${formatMsExact(row.weftiMs)}.`);
  if (formatMsExact(row.baseMs)) parts.push(`${baseName} ${formatMsExact(row.baseMs)}.`);
  if (sp !== null) parts.push(sp >= 1 ? `${sp.toFixed(2)} times faster.` : `${(1 / sp).toFixed(2)} times slower.`);
  return parts.join(" ");
}

function clip(text, max) {
  const s = String(text || "");
  return s.length > max ? `${s.slice(0, Math.max(1, max - 1)).trimEnd()}…` : s;
}

export function chartLegendHtml(items) {
  return `<div class="ch-legend" aria-hidden="true">${(items || []).map((it) => `<span class="ch-key"><i class="ch-swatch is-${escapeHtml(it.kind)}"></i>${escapeHtml(it.label)}</span>`).join("")}</div>`;
}

/* Memory change of Wefti against the other tool, in whole percent. Under 1% reads as the same. */
function memoryDelta(w, b) {
  if (!isMeasured(w) || !isMeasured(b) || b <= 0) return null;
  const pct = Math.round(Math.abs(1 - w / b) * 100);
  if (pct < 1) return { text: "same", more: false };
  return w < b ? { text: `${pct}% less`, more: false } : { text: `${pct}% more`, more: true };
}

function memoryTipAttrs(row, baseName) {
  const d = memoryDelta(row.weftiRss, row.baseRss);
  const pairs = {
    "data-tip-title": row.sub ? `${row.label} ${row.sub}` : row.label,
    "data-tip-sub": "Highest peak memory across cold, warm, and leaf runs",
    "data-tip-base": baseName,
    "data-tip-w-ms": isMeasured(row.weftiRss) ? `${row.weftiRss.toFixed(2)} MiB` : "",
    "data-tip-b-ms": isMeasured(row.baseRss) ? `${row.baseRss.toFixed(2)} MiB` : "",
    "data-tip-w-rss": "",
    "data-tip-b-rss": "",
    "data-tip-speed": d ? (d.text === "same" ? "Same peak memory" : `${d.text} memory`) : "",
    "data-tip-tone": d?.more ? "slow" : ""
  };
  return Object.entries(pairs).map(([k, v]) => `${k}="${escapeHtml(v)}"`).join(" ");
}

/* Paired bars. Each row scales to its own larger value, so both bars read as time (or memory) and the gap reads as the saving. */
export function pairedBarsSvg({ rows, width = 720, baseName = "CMake 4.5.1", label = "Configure time", metric = "time" } = {}) {
  const memory = metric === "memory";
  const wv = (r) => (memory ? r?.weftiRss : r?.weftiMs);
  const bv = (r) => (memory ? r?.baseRss : r?.baseMs);
  const fmt = memory ? formatMiBShort : formatMsShort;
  const list = (rows || []).filter((r) => isMeasured(wv(r)) && isMeasured(bv(r)) && wv(r) > 0 && bv(r) > 0);
  if (!list.length) return "";
  const W = Math.max(280, Math.round(isMeasured(width) ? width : 720));
  const compact = W < 560;
  const labelW = compact ? 0 : Math.round(Math.min(176, Math.max(112, W * 0.19)));
  const speedW = compact ? 76 : 100;
  const x0 = compact ? 0 : labelW + 20;
  const x1 = W - speedW - 12;
  const timeRoom = 64;
  const barH = compact ? 9 : 10;
  const gap = 5;
  const head = compact ? 22 : 0;
  const rowH = head + barH * 2 + gap + (compact ? 22 : 30);
  const H = list.length * rowH + 4;
  const plotW = Math.max(40, x1 - x0 - timeRoom);
  const body = list.map((r, i) => {
    const y = i * rowH + 4;
    const w = wv(r);
    const b = bv(r);
    const scale = Math.max(w, b);
    const bw = Math.max(2, (b / scale) * plotW);
    const ww = Math.max(2, (w / scale) * plotW);
    const by = y + head;
    const wy = by + barH + gap;
    const name = r.baseName || baseName;
    const labelSvg = compact
      ? `<text class="ch-label" x="0" y="${y + 13}">${escapeHtml(r.label)}${r.sub ? `<tspan class="ch-sub" dx="6">${escapeHtml(r.sub)}</tspan>` : ""}</text>`
      : `<text class="ch-label" x="${labelW}" y="${by + barH - 1}" text-anchor="end">${escapeHtml(clip(r.label, 22))}</text>${r.sub ? `<text class="ch-sub" x="${labelW}" y="${wy + barH}" text-anchor="end">${escapeHtml(clip(r.sub, 24))}</text>` : ""}`;
    let slow;
    let rightText;
    let aria;
    let tips;
    if (memory) {
      const d = memoryDelta(w, b);
      slow = Boolean(d?.more);
      rightText = d?.text || "";
      aria = `${r.label}${r.sub ? ` ${r.sub}` : ""}. Peak memory Wefti ${w.toFixed(2)} MiB, ${name} ${b.toFixed(2)} MiB.${d ? ` ${d.text === "same" ? "About the same" : d.text}.` : ""}`;
      tips = memoryTipAttrs(r, name);
    } else {
      const sp = rowSpeedup(r);
      slow = sp !== null && sp < 1;
      rightText = sp === null ? "" : sp >= 1 ? `${sp.toFixed(2)}x` : `${(1 / sp).toFixed(2)}x slower`;
      aria = rowAria(r, name);
      tips = tipAttrs(r, name);
    }
    const spY = compact ? wy + barH - 1 : (by + wy + barH) / 2 + 6;
    const speedCls = `ch-speed${memory ? " is-mem" : ""}${slow ? " is-slow" : ""}`;
    return `<g class="ch-row" tabindex="0" role="listitem" style="--i:${i}" aria-label="${escapeHtml(aria)}" ${tips}>`
      + `<rect class="ch-hit" x="0" y="${y - 3}" width="${W}" height="${rowH - 2}" rx="8"/>`
      + labelSvg
      + `<rect class="ch-bar is-base" x="${x0}" y="${by}" width="${bw.toFixed(1)}" height="${barH}" rx="${barH / 2}"/>`
      + `<rect class="ch-bar ${slow ? "is-slow" : "is-wefti"}" x="${x0}" y="${wy}" width="${ww.toFixed(1)}" height="${barH}" rx="${barH / 2}"/>`
      + `<text class="ch-time" x="${(x0 + bw + 8).toFixed(1)}" y="${by + barH - 1}">${escapeHtml(fmt(b) || "")}</text>`
      + `<text class="ch-time is-wefti" x="${(x0 + ww + 8).toFixed(1)}" y="${wy + barH - 1}">${escapeHtml(fmt(w) || "")}</text>`
      + `<text class="${speedCls}" x="${W - 4}" y="${spY.toFixed(1)}" text-anchor="end">${escapeHtml(rightText)}</text>`
      + "</g>";
  }).join("");
  const baseline = `<line class="ch-axis" x1="${x0}" x2="${x0}" y1="0" y2="${H}"/>`;
  return `<svg class="ch-svg ch-paired" width="${W}" height="${H}" viewBox="0 0 ${W} ${H}" role="list" aria-label="${escapeHtml(`${label}. Wefti against ${baseName}.`)}">${baseline}${body}</svg>`;
}

function logTicks(min, max) {
  const steps = [0.1, 0.2, 0.5, 1, 2, 5, 10, 20, 50, 100, 200, 500];
  const lo = [...steps].reverse().find((t) => t <= min) ?? steps[0];
  const hi = steps.find((t) => t >= max) ?? steps[steps.length - 1];
  return steps.filter((t) => t >= lo && t <= hi);
}

/* Log-scale lollipop of speedup. The 1x line is the baseline, so every dot right of it is a faster workload. */
export function speedupLollipopSvg({ rows, width = 720, baseName = "CMake 4.5.1" } = {}) {
  const list = (rows || []).map((r) => ({ ...r, sp: rowSpeedup(r) })).filter((r) => r.sp !== null).sort((a, b) => b.sp - a.sp);
  if (!list.length) return "";
  const W = Math.max(280, Math.round(isMeasured(width) ? width : 720));
  const compact = W < 560;
  const labelW = Math.round(compact ? W * 0.44 : Math.min(300, Math.max(180, W * 0.3)));
  const maxChars = Math.max(12, Math.floor(labelW / (compact ? 6.6 : 7.1)));
  const x0 = labelW + 14;
  const x1 = W - 58;
  const rowH = compact ? 24 : 26;
  const top = 30;
  const H = top + list.length * rowH + 6;
  const ticks = logTicks(Math.min(1, ...list.map((r) => r.sp)), Math.max(2, ...list.map((r) => r.sp)) * 1.04);
  const lmin = Math.log(ticks[0]);
  const lmax = Math.log(ticks[ticks.length - 1]);
  const x = (v) => x0 + ((Math.log(v) - lmin) / Math.max(1e-9, lmax - lmin)) * (x1 - x0);
  const xb = x(1);
  const grid = ticks.map((t) => `<line class="ch-grid${t === 1 ? " is-base" : ""}" x1="${x(t).toFixed(1)}" x2="${x(t).toFixed(1)}" y1="${top - 8}" y2="${H}"/><text class="ch-tick${t === 1 ? " is-base" : ""}" x="${x(t).toFixed(1)}" y="${top - 14}" text-anchor="middle">${t}x</text>`).join("");
  const body = list.map((r, i) => {
    const cy = top + i * rowH + rowH / 2;
    const cx = x(r.sp);
    const slow = r.sp < 1;
    return `<g class="ch-row" tabindex="0" role="listitem" style="--i:${Math.min(i, 30)};--dx:${(cx - xb).toFixed(1)}px" aria-label="${escapeHtml(rowAria(r, baseName))}" ${tipAttrs(r, baseName)}>`
      + `<rect class="ch-hit" x="0" y="${(cy - rowH / 2 + 1).toFixed(1)}" width="${W}" height="${rowH - 2}" rx="6"/>`
      + `<text class="ch-label" x="${labelW}" y="${(cy + 4).toFixed(1)}" text-anchor="end">${escapeHtml(clip(r.label, maxChars))}</text>`
      + `<line class="ch-stem${slow ? " is-slow" : ""}" x1="${xb.toFixed(1)}" x2="${cx.toFixed(1)}" y1="${cy}" y2="${cy}" pathLength="1"/>`
      + `<circle class="ch-dot${slow ? " is-slow" : ""}" cx="${cx.toFixed(1)}" cy="${cy}" r="4.5"/>`
      + `<text class="ch-val" x="${(cx + 9).toFixed(1)}" y="${(cy + 4).toFixed(1)}">${r.sp.toFixed(2)}x</text>`
      + "</g>";
  }).join("");
  const faster = list.filter((r) => r.sp > 1).length;
  return `<svg class="ch-svg ch-lollipop" width="${W}" height="${H}" viewBox="0 0 ${W} ${H}" role="list" aria-label="${escapeHtml(`Speedup against ${baseName} on a log scale. Wefti is faster in ${faster} of ${list.length} workloads.`)}">${grid}${body}</svg>`;
}

export const WORKLOAD_GROUP_LABELS = Object.freeze({ tools: "Scripts and tools", configure: "Configure", giants: "Large projects" });

/* Every workload as one dot on a log speedup axis. Dots stack into lanes so none overlap, and each dot glides out from the 1x line. */
export function speedupStripSvg({ rows, width = 720, baseName = "CMake 4.5.1" } = {}) {
  const list = (rows || []).map((r) => ({ ...r, sp: rowSpeedup(r) })).filter((r) => r.sp !== null).sort((a, b) => a.sp - b.sp);
  if (!list.length) return "";
  const W = Math.max(280, Math.round(isMeasured(width) ? width : 720));
  const compact = W < 560;
  const padL = compact ? 14 : 24;
  const padR = compact ? 22 : 34;
  const r = compact ? 5 : 6;
  const lane = r * 2 + 3;
  const ticks = logTicks(Math.min(1, list[0].sp), Math.max(2, list[list.length - 1].sp) * 1.06);
  const lmin = Math.log(ticks[0]);
  const lmax = Math.log(ticks[ticks.length - 1]);
  const x = (v) => padL + ((Math.log(v) - lmin) / Math.max(1e-9, lmax - lmin)) * (W - padL - padR);
  const placed = [];
  const order = [0, -1, 1, -2, 2, -3, 3, -4, 4, -5, 5];
  list.forEach((row) => {
    const cx = x(row.sp);
    const k = order.find((l) => !placed.some((p) => p.lane === l && Math.abs(p.cx - cx) < r * 2 + 1.5)) ?? 0;
    placed.push({ row, cx, lane: k });
  });
  const lanes = placed.map((p) => p.lane);
  const up = Math.max(0, ...lanes.map((l) => -l));
  const down = Math.max(0, ...lanes);
  const top = 30;
  const mid = top + up * lane + r;
  const axisY = mid + down * lane + r + 14;
  const H = axisY + 28;
  const xb = x(1);
  const grid = ticks.map((t) => `<line class="ch-grid${t === 1 ? " is-base" : ""}" x1="${x(t).toFixed(1)}" x2="${x(t).toFixed(1)}" y1="${top - 6}" y2="${axisY}"/><text class="ch-tick${t === 1 ? " is-base" : ""}" x="${x(t).toFixed(1)}" y="${axisY + 20}" text-anchor="middle">${t}x</text>`).join("");
  const lo = placed[0];
  const hi = placed[placed.length - 1];
  const body = placed.map((p, i) => {
    const cy = mid + p.lane * lane;
    const g = p.row.group in WORKLOAD_GROUP_LABELS ? p.row.group : "configure";
    return `<g class="ch-row ch-strip-dot is-${g}" role="listitem" style="--i:${Math.min(i, 40)};--dx:${(p.cx - xb).toFixed(1)}px" aria-label="${escapeHtml(rowAria(p.row, baseName))}" ${tipAttrs(p.row, baseName)}>`
      + `<circle class="ch-hit" cx="${p.cx.toFixed(1)}" cy="${cy}" r="${r + 5}"/>`
      + `<circle class="ch-dot is-${g}" cx="${p.cx.toFixed(1)}" cy="${cy}" r="${r}"/>`
      + "</g>";
  }).join("");
  const callout = (p, anchor) => `<text class="ch-val ch-callout" x="${p.cx.toFixed(1)}" y="${top - 12}" text-anchor="${anchor}">${p.row.sp.toFixed(2)}x</text>`;
  const faster = list.filter((row) => row.sp > 1).length;
  return `<svg class="ch-svg ch-strip" width="${W}" height="${H}" viewBox="0 0 ${W} ${H}" role="list" aria-label="${escapeHtml(`Speedup of every workload against ${baseName} on a log scale. Wefti is faster in ${faster} of ${list.length}, from ${lo.row.sp.toFixed(2)} to ${hi.row.sp.toFixed(2)} times.`)}">`
    + `<line class="ch-axis" x1="${padL}" x2="${W - padR}" y1="${axisY}" y2="${axisY}"/>${grid}`
    + `<rect class="ch-strip-win" x="${xb.toFixed(1)}" y="${top - 6}" width="${(W - padR - xb).toFixed(1)}" height="${(axisY - top + 6).toFixed(1)}" rx="10"/>`
    + `${body}${callout(lo, "start")}${list.length > 1 ? callout(hi, "end") : ""}</svg>`;
}

/* Footprint rows from an optional peerBenchmarks.footprint list: [{ name, binaryMiB, installMiB }]. */
export function footprintRows(peers) {
  const list = Array.isArray(peers?.footprint) ? peers.footprint : [];
  return list.map((item) => ({
    label: String(item?.name || item?.tool || ""),
    binary: item?.binaryMiB ?? item?.binary_mib ?? null,
    install: item?.installMiB ?? item?.total_install_mib ?? null
  })).filter((r) => r.label && isMeasured(r.install) && r.install > 0).sort((a, b) => a.install - b.install);
}

/* Install size on one shared scale, smallest first. The solid part of each bar is the main binary. */
export function footprintSvg({ rows, width = 720 } = {}) {
  const list = rows || [];
  if (!list.length) return "";
  const W = Math.max(280, Math.round(isMeasured(width) ? width : 720));
  const compact = W < 560;
  const labelW = compact ? 92 : 132;
  const x0 = labelW + 14;
  const x1 = W - (compact ? 74 : 92);
  const rowH = compact ? 34 : 38;
  const barH = 12;
  const max = Math.max(...list.map((r) => r.install));
  const H = list.length * rowH + 4;
  const body = list.map((r, i) => {
    const y = i * rowH + 4;
    const iw = Math.max(3, (r.install / max) * (x1 - x0));
    const bw = isMeasured(r.binary) ? Math.min(iw, Math.max(2, (r.binary / max) * (x1 - x0))) : 0;
    const me = /wefti/i.test(r.label);
    const by = y + (rowH - barH) / 2 - 2;
    return `<g class="ch-row${me ? " is-me" : ""}" role="listitem" style="--i:${i}" aria-label="${escapeHtml(`${r.label}. Install ${formatMiBShort(r.install)}${isMeasured(r.binary) ? `, binary ${formatMiBShort(r.binary)}` : ""}.`)}">`
      + `<text class="ch-label" x="${labelW}" y="${by + barH - 1}" text-anchor="end">${escapeHtml(clip(r.label, 16))}</text>`
      + `<rect class="ch-bar ch-fp-install${me ? " is-wefti" : " is-base"}" x="${x0}" y="${by}" width="${iw.toFixed(1)}" height="${barH}" rx="${barH / 2}"/>`
      + (bw ? `<rect class="ch-bar ch-fp-binary${me ? " is-wefti" : " is-base"}" x="${x0}" y="${by}" width="${bw.toFixed(1)}" height="${barH}" rx="${barH / 2}"/>` : "")
      + `<text class="ch-time${me ? " is-wefti" : ""}" x="${(x0 + iw + 8).toFixed(1)}" y="${by + barH - 1}">${escapeHtml(formatMiBShort(r.install) || "")}</text>`
      + "</g>";
  }).join("");
  return `<svg class="ch-svg ch-footprint" width="${W}" height="${H}" viewBox="0 0 ${W} ${H}" role="list" aria-label="Install size of each build tool, smallest first.">${body}</svg>`;
}

/* Browser controller for one chart. It re-renders on resize, plays the entrance once in view, and shows a tooltip for the hovered or focused row. */
export function mountChart(root, build, { reduced = false } = {}) {
  if (!root || typeof root.querySelector !== "function" || typeof root.addEventListener !== "function") return null;
  const canvas = root.querySelector("[data-chart-canvas]");
  const tip = root.querySelector("[data-chart-tip]");
  if (!canvas) return null;
  let width = 0;
  const draw = () => {
    width = Math.round(canvas.clientWidth || 720);
    canvas.innerHTML = build(width);
  };
  const replay = () => {
    draw();
    if (reduced || !root.classList.contains("is-in")) return;
    root.classList.remove("is-in");
    void root.offsetWidth;
    root.classList.add("is-in");
  };
  draw();
  if (reduced || typeof IntersectionObserver === "undefined") root.classList.add("is-in");
  else {
    const io = new IntersectionObserver((entries) => {
      if (entries.some((e) => e.isIntersecting)) { root.classList.add("is-in"); io.disconnect(); }
    }, { threshold: 0.2 });
    io.observe(root);
  }
  if (typeof ResizeObserver !== "undefined") {
    let queued = false;
    new ResizeObserver(() => {
      if (queued) return;
      queued = true;
      requestAnimationFrame(() => { queued = false; if (Math.abs(Math.round(canvas.clientWidth) - width) > 2) draw(); });
    }).observe(canvas);
  }
  const hide = () => { if (tip) tip.hidden = true; root.querySelectorAll(".ch-row.is-hot").forEach((g) => g.classList.remove("is-hot")); };
  const show = (row, clientX) => {
    if (!tip || !row) return;
    root.querySelectorAll(".ch-row.is-hot").forEach((g) => { if (g !== row) g.classList.remove("is-hot"); });
    row.classList.add("is-hot");
    const d = row.dataset;
    const line = (name, ms, rss, cls) => (ms ? `<span class="ch-tip-row ${cls}"><i></i><span>${escapeHtml(name)}</span><b>${escapeHtml(ms)}</b><span>${escapeHtml(rss || "")}</span></span>` : "");
    tip.innerHTML = `<strong>${escapeHtml(d.tipTitle || "")}</strong>${d.tipSub ? `<span class="ch-tip-sub">${escapeHtml(d.tipSub)}</span>` : ""}${line("Wefti", d.tipWMs, d.tipWRss, "is-wefti")}${line(d.tipBase || "CMake 4.5.1", d.tipBMs, d.tipBRss, "is-base")}${d.tipSpeed ? `<span class="ch-tip-speed${d.tipTone === "slow" ? " is-slow" : ""}">${escapeHtml(d.tipSpeed)}</span>` : ""}`;
    tip.hidden = false;
    const box = root.getBoundingClientRect();
    const r = row.getBoundingClientRect();
    const tw = tip.offsetWidth;
    const th = tip.offsetHeight;
    const px = isMeasured(clientX) ? clientX - box.left : r.left - box.left + r.width / 2;
    const left = Math.max(4, Math.min(box.width - tw - 4, px - tw / 2));
    const above = r.top - box.top - th - 8;
    tip.style.transform = `translate(${Math.round(left)}px, ${Math.round(above < 0 ? r.bottom - box.top + 8 : above)}px)`;
  };
  canvas.addEventListener("pointermove", (e) => { const row = e.target.closest?.(".ch-row"); if (row) show(row, e.clientX); else hide(); });
  canvas.addEventListener("pointerleave", hide);
  canvas.addEventListener("focusin", (e) => { const row = e.target.closest?.(".ch-row"); if (row) show(row); });
  canvas.addEventListener("focusout", hide);
  root.addEventListener("keydown", (e) => { if (e.key === "Escape") hide(); });
  return { redraw: draw, replay };
}
