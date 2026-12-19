// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
/* ============================================================
   Data tiers on the wizard's size step (ADR-077 amendment 1, #291).

   A toggle turns the size cards into three rows — hot, warm, cold — each
   with nodes, memory, disk and CPU, plus the lifecycle (days per tier; the
   index is deleted at the end of cold). Every number and rule comes from
   GET /api/tier_defaults, the same values `api::parse_tiers` checks, so the
   form refuses exactly what the server would. Until that answers, the
   fallback below (a copy of `tiers::defaults()`) keeps the form usable.

   Disk follows memory × the tier's default ratio until the person edits it;
   CPU, left empty, is derived on the server from memory (the placeholder
   shows what it will be).
   ============================================================ */
import React from "react";
import { STR } from "./i18n.jsx";
import { Field, fmtQty } from "./ui.jsx";

const TIERS = ["hot", "warm", "cold"];
const GiB = 1024 ** 3;
const MiB = 1024 ** 2;

export const TIER_DEFAULTS_FALLBACK = {
  lifecycle: { hot: 3, warm: 7, cold: 14 },
  max_days: 3650,
  min_cpu_millis: 500,
  tiers: [
    { tier: "hot", default_ratio: 16, max_ratio: 32, min_nodes: 3, gb_per_vcpu: 4 },
    { tier: "warm", default_ratio: 128, max_ratio: 256, min_nodes: 2, gb_per_vcpu: 8 },
    { tier: "cold", default_ratio: 512, max_ratio: 1500, min_nodes: 2, gb_per_vcpu: 16 },
  ],
  masters: { above: 5, count: 3, memory: "2Gi", disk: "5Gi", gb_per_vcpu: 4 },
};

// The same parser the wizard uses for capacity: "2Gi" → bytes; 0 = invalid.
export function qtyBytes(q) {
  const m = String(q || "").trim().match(/^([\d.]+)\s*(Gi|Mi|Ki|Ti|G|M|K|T|g|m|k)?$/);
  if (!m) return 0;
  const mult = { Gi: GiB, g: GiB, G: GiB, Mi: MiB, m: MiB, M: MiB, Ki: 1024, k: 1024, K: 1024, Ti: 1024 ** 4, T: 1024 ** 4, "": 1 }[m[2] || ""];
  return parseFloat(m[1]) * mult;
}

const rule = (defaults, tier) => defaults.tiers.find(r => r.tier === tier);

function cpuQty(millis) {
  return millis % 1000 === 0 ? String(millis / 1000) : `${millis}m`;
}

function cpuMillis(q) {
  const s = String(q || "").trim();
  if (!s) return null;
  if (/^\d+m$/.test(s)) return parseInt(s, 10);
  if (/^\d+(\.\d+)?$/.test(s)) return Math.round(parseFloat(s) * 1000);
  return NaN;
}

// `tiers::cpu_for`: memory GB ÷ divisor, floor, as whole MiB like the server.
export function derivedCpu(memory, gbPerVcpu, minMillis) {
  const mib = Math.floor(qtyBytes(memory) / MiB);
  if (!mib) return "";
  return cpuQty(Math.max(minMillis, Math.floor((mib * 1000) / (1024 * gbPerVcpu))));
}

function diskFor(memory, ratio) {
  const gib = qtyBytes(memory) / GiB;
  return gib ? `${Math.round(gib * ratio)}Gi` : "";
}

/** The editor's starting state: each tier at its minimum nodes, the size
 *  preset's memory, disk from the default ratio. */
export function initialTiers(defaults, memory) {
  const rows = {};
  TIERS.forEach(t => {
    const r = rule(defaults, t);
    rows[t] = { nodes: String(r.min_nodes), memory, disk: diskFor(memory, r.default_ratio), cpu: "", diskEdited: false };
  });
  const d = defaults.lifecycle;
  return { ...rows, days: { hot: String(d.hot), warm: String(d.warm), cold: String(d.cold) } };
}

export function tierNodes(tiers) {
  return TIERS.reduce((n, t) => n + (parseInt(tiers[t].nodes, 10) || 0), 0);
}

export function tierDaysTotal(tiers) {
  return TIERS.reduce((n, t) => n + (parseInt(tiers.days[t], 10) || 0), 0);
}

export function hasMasters(tiers, defaults) {
  return tierNodes(tiers) > defaults.masters.above;
}

/** What the tiers reserve, for the capacity preview: every pool. */
export function tierTotals(tiers, defaults) {
  let mem = 0, disk = 0;
  TIERS.forEach(t => {
    const n = parseInt(tiers[t].nodes, 10) || 0;
    mem += qtyBytes(tiers[t].memory) * n;
    disk += qtyBytes(tiers[t].disk) * n;
  });
  if (hasMasters(tiers, defaults)) {
    mem += qtyBytes(defaults.masters.memory) * defaults.masters.count;
    disk += qtyBytes(defaults.masters.disk) * defaults.masters.count;
  }
  return { mem, disk };
}

/** Per-field errors, keyed `<tier>.<field>` and `days`; empty = valid. */
export function tierErrors(tiers, defaults, t) {
  const f = (s, ...a) => a.reduce((acc, v, i) => acc.replaceAll(`{${i}}`, String(v)), s);
  const err = {};
  TIERS.forEach(tier => {
    const r = rule(defaults, tier);
    const row = tiers[tier];
    const label = t[`tier_${tier}`];
    const nodes = parseInt(row.nodes, 10);
    if (!/^\d+$/.test(String(row.nodes).trim()) || nodes < r.min_nodes) {
      err[`${tier}.nodes`] = f(t.tier_err_nodes, label, r.min_nodes);
    }
    const mem = qtyBytes(row.memory);
    if (!mem || mem < GiB || mem > 62 * GiB) err[`${tier}.memory`] = f(t.tier_err_mem, label);
    const disk = qtyBytes(row.disk);
    if (!disk) err[`${tier}.disk`] = f(t.tier_err_disk_bad, label);
    else if (mem && Math.floor(disk / MiB) > Math.floor(mem / MiB) * r.max_ratio) {
      err[`${tier}.disk`] = f(t.tier_err_disk, label, r.max_ratio, `${Math.floor((mem / GiB) * r.max_ratio)}Gi`);
    }
    const cpu = cpuMillis(row.cpu);
    if (cpu !== null && (Number.isNaN(cpu) || cpu < defaults.min_cpu_millis)) {
      err[`${tier}.cpu`] = f(t.tier_err_cpu, label, cpuQty(defaults.min_cpu_millis));
    }
  });
  const days = TIERS.map(x => tiers.days[x]);
  if (days.some(d => !/^\d+$/.test(String(d).trim()) || +d < 1) || tierDaysTotal(tiers) > defaults.max_days) {
    err.days = f(t.tier_err_days, defaults.max_days);
  }
  return err;
}

/** The `ClusterReq.tiers` wire shape. */
export function tiersPayload(tiers) {
  const row = r => ({
    nodes: parseInt(r.nodes, 10), memory: r.memory.trim(), disk: r.disk.trim(),
    cpu: r.cpu.trim() || null,
  });
  return {
    hot: row(tiers.hot), warm: row(tiers.warm), cold: row(tiers.cold),
    days: { hot: +tiers.days.hot, warm: +tiers.days.warm, cold: +tiers.days.cold },
  };
}

/** One line per pool, for the summary and the review. */
export function tierLines(tiers, defaults, lang) {
  const lines = TIERS.map(x => ({
    key: x, nodes: tiers[x].nodes, memory: fmtQty(tiers[x].memory, lang), disk: fmtQty(tiers[x].disk, lang),
  }));
  if (hasMasters(tiers, defaults)) {
    lines.push({
      key: "masters", nodes: String(defaults.masters.count),
      memory: fmtQty(defaults.masters.memory, lang), disk: fmtQty(defaults.masters.disk, lang),
    });
  }
  return lines;
}

export function TiersEditor({ tiers, onChange, defaults, errors, lang }) {
  const t = STR[lang];
  const f = (s, ...a) => a.reduce((acc, v, i) => acc.replaceAll(`{${i}}`, String(v)), s);
  const setRow = (tier, patch) => {
    const row = { ...tiers[tier], ...patch };
    // Disk follows memory until the person sets it.
    if ("memory" in patch && !row.diskEdited) row.disk = diskFor(row.memory, rule(defaults, tier).default_ratio) || row.disk;
    onChange({ ...tiers, [tier]: row });
  };
  const setDay = (tier, v) => onChange({ ...tiers, days: { ...tiers.days, [tier]: v } });
  const masters = hasMasters(tiers, defaults);
  const rowErrors = TIERS.flatMap(x => ["nodes", "memory", "disk", "cpu"].map(k => errors[`${x}.${k}`]).filter(Boolean));
  const cell = (tier, field, extra = {}) => (
    <input className={`input mono${errors[`${tier}.${field}`] ? " invalid" : ""}`} data-testid={`tier-${tier}-${field}`}
      aria-label={`${t[`tier_${tier}`]} · ${t[`tier_col_${field}`]}`} value={tiers[tier][field]} {...extra} />
  );
  return (
    <div className="view-enter" data-testid="tiers-editor" style={{ marginTop: 14 }}>
      <table className="dtable tier-table" style={{ width: "100%" }}>
        <thead>
          <tr>
            <th>{t.tier_col_tier}</th><th>{t.tier_col_nodes}</th><th>{t.tier_col_memory}</th>
            <th>{t.tier_col_disk}</th><th>{t.tier_col_cpu}</th>
          </tr>
        </thead>
        <tbody>
          {TIERS.map(tier => {
            const r = rule(defaults, tier);
            return (
              <tr key={tier}>
                <td className="sans"><b>{t[`tier_${tier}`]}</b></td>
                <td>{cell(tier, "nodes", { inputMode: "numeric", onChange: e => setRow(tier, { nodes: e.target.value }) })}</td>
                <td>{cell(tier, "memory", { onChange: e => setRow(tier, { memory: e.target.value }) })}</td>
                <td>{cell(tier, "disk", { title: f(t.tier_disk_tip, r.max_ratio), onChange: e => setRow(tier, { disk: e.target.value, diskEdited: true }) })}</td>
                <td>{cell(tier, "cpu", { placeholder: derivedCpu(tiers[tier].memory, r.gb_per_vcpu, defaults.min_cpu_millis), onChange: e => setRow(tier, { cpu: e.target.value }) })}</td>
              </tr>
            );
          })}
          {masters && (
            <tr data-testid="tier-masters">
              <td className="sans"><b>{t.tier_masters_short}</b></td>
              <td className="mono">{defaults.masters.count}</td>
              <td className="mono">{fmtQty(defaults.masters.memory, lang)}</td>
              <td className="mono">{fmtQty(defaults.masters.disk, lang)}</td>
              <td className="mono">{derivedCpu(defaults.masters.memory, defaults.masters.gb_per_vcpu, defaults.min_cpu_millis)}</td>
            </tr>
          )}
        </tbody>
      </table>
      {rowErrors.map(e => <div key={e} className="hint" style={{ color: "var(--danger-text)", marginTop: 4 }}>{e}</div>)}
      {masters && (
        <p className="hint" style={{ marginTop: 8 }}>
          {f(t.tier_masters, defaults.masters.count, fmtQty(defaults.masters.memory, lang), defaults.masters.above)}
        </p>
      )}

      <div className="section-title" style={{ marginTop: 16 }}>{t.tier_days_h}</div>
      <div style={{ display: "grid", gap: 14, gridTemplateColumns: "repeat(auto-fit, minmax(140px, 1fr))" }}>
        {TIERS.map(tier => (
          <Field key={tier} label={f(t.tier_days_label, t[`tier_${tier}`])} htmlFor={`tier-days-${tier}`}>
            <input id={`tier-days-${tier}`} className={`input${errors.days ? " invalid" : ""}`} inputMode="numeric"
              data-testid={`tier-days-${tier}`} value={tiers.days[tier]} onChange={e => setDay(tier, e.target.value)} />
          </Field>
        ))}
      </div>
      {errors.days
        ? <div className="hint" style={{ color: "var(--danger-text)" }}>{errors.days}</div>
        : <p className="hint" data-testid="tier-days-total">{f(t.tier_days_total, tierDaysTotal(tiers))}</p>}
    </div>
  );
}
