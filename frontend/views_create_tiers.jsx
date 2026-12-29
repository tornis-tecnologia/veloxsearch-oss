// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
/* ============================================================
   The wizard's size step as tier cards (ADR-077 amendment 1, #291).

   One card per data tier, the way the managed offerings lay it out: hot is
   always there (it is the `nodes` pool every deployment has); warm and cold
   start collapsed behind "+ Add capacity" and each can be added or removed on
   its own. A deployment with hot alone is untiered — today's create, flat
   retention, no tier attribute — so the default path sends exactly what it
   always sent. With warm or cold added, each present tier gets its days and
   the index is deleted at the end of the last one.

   Every number and rule comes from GET /api/tier_defaults, the same values
   `api::parse_tiers` checks, so the form refuses exactly what the server
   would. Until that answers, the fallback below (a copy of
   `tiers::defaults()`) keeps the form usable.

   Sizes: hot picks one of the server's presets or "Custom" (memory, disk and
   the extra settings). Warm and cold pick a rung of a memory ladder whose disk
   is memory × the tier's default ratio, or "Custom" (memory, disk up to the
   maximum ratio).

   CPU (ADR-077 amendment 3): every pool — hot, warm, cold, the dedicated
   masters, Dashboards — has an always-open CPU field: the request, the limit
   twice it. Blank is the suggestion, shown as the placeholder (a hot preset's
   own CPU untiered, else derived from memory; Dashboards 250m); only typed
   values travel, in `ClusterReq.cpu`, checked against the floors and the
   largest server like `tiers::cpu_override`.

   Availability zones (ADR-077 amendment 2): on a cluster with 2 or more
   servers the admin picks how many servers the deployment spreads over (1 …
   min(3, servers); 3 by default from 3 servers). A card's node count is then
   PER ZONE and its total is that times the zones — the tier minimums hold on
   the total. A count nobody typed is `null` here and follows the zones
   (`ceil(min_nodes / zones)`), so switching zones keeps the default valid;
   a count the person typed stays as typed.
   ============================================================ */
import React from "react";
import { STR } from "./i18n.jsx";
import { Field, Btn, Icon, Banner, fmtQty } from "./ui.jsx";

const COLD_TIERS = ["warm", "cold"];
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
  dashboards: { cpu: "250m", min_cpu_millis: 100 },
};

/** The warm/cold size ladder: memory per node, GiB. */
export const LADDER_GIB = [2, 4, 8, 16, 32];
export const CUSTOM = "custom";

/** CPU limit of each hot preset — keep in sync with `k8s::sizing`'s
 *  `cpu_lim` (the presets endpoint does not carry it). */
export const PRESET_CPU = { small: "1", medium: "2", large: "2" };

// The same parser the wizard uses for capacity: "2Gi" → bytes; 0 = invalid.
export function qtyBytes(q) {
  const m = String(q || "").trim().match(/^([\d.]+)\s*(Gi|Mi|Ki|Ti|G|M|K|T|g|m|k)?$/);
  if (!m) return 0;
  const mult = { Gi: GiB, g: GiB, G: GiB, Mi: MiB, m: MiB, M: MiB, Ki: 1024, k: 1024, K: 1024, Ti: 1024 ** 4, T: 1024 ** 4, "": 1 }[m[2] || ""];
  return parseFloat(m[1]) * mult;
}

const rule = (defaults, tier) => defaults.tiers.find(r => r.tier === tier);
const fill = (s, ...a) => a.reduce((acc, v, i) => acc.replaceAll(`{${i}}`, String(v)), s);
const int = v => (/^\d+$/.test(String(v ?? "").trim()) ? parseInt(v, 10) : NaN);

function cpuQty(millis) {
  return millis % 1000 === 0 ? String(millis / 1000) : `${millis}m`;
}

/** A CPU as typed, ready for the server: trimmed, and a decimal comma (pt,
 *  es: "1,5") read as the dot a quantity needs ("1.5"). */
export function normCpu(q) {
  return String(q ?? "").trim().replace(",", ".");
}

export function cpuMillis(q) {
  const s = normCpu(q);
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

/** The CPU limit a request implies (the server doubles the request). */
export function cpuLimit(request) {
  const m = cpuMillis(request);
  return m && !Number.isNaN(m) ? cpuQty(m * 2) : "";
}

/** The request of a hot size preset (`k8s::sizing`'s `cpu_req`): half the
 *  limit `PRESET_CPU` holds. */
export function presetRequest(size) {
  const m = cpuMillis(PRESET_CPU[size]);
  return m ? cpuQty(m / 2) : "";
}

/** Why a typed CPU is refused, "" when it is blank (the suggestion) or valid:
 *  below the pool's floor, or above the largest server (`maxMillis`, 0 =
 *  unknown) — the same rules as `tiers::cpu_override`. `kind` is "floor" or
 *  "ceiling" so the view can tell them apart. */
export function cpuError(value, minMillis, maxMillis, label, t) {
  const m = cpuMillis(value);
  if (m === null) return null;
  if (Number.isNaN(m) || m < minMillis) return { kind: "floor", text: fill(t.tier_err_cpu, label, cpuQty(minMillis)) };
  if (maxMillis > 0 && m > maxMillis) return { kind: "ceiling", text: fill(t.cpu_err_ceiling, label, cpuQty(maxMillis)) };
  return null;
}

/** The `ClusterReq.cpu` map: only the CPUs typed (normalized), the masters'
 *  only while the deployment gets them; `null` when none — an untouched
 *  create sends today's body. `hot` is hot's CPU in effect when the server
 *  would not derive it (see `CreateView`). */
export function cpuPayload({ hot, tiers, masters, dashboards, showMasters }) {
  const out = {};
  const put = (k, v) => { const c = normCpu(v); if (c) out[k] = c; };
  put("nodes", hot);
  COLD_TIERS.forEach(t => tiers[t] && put(t, tiers[t].cpu));
  if (showMasters) put("masters", masters);
  put("dashboards", dashboards);
  return Object.keys(out).length ? out : null;
}

function diskFor(memory, ratio) {
  const gib = qtyBytes(memory) / GiB;
  return gib ? `${Math.round(gib * ratio)}Gi` : "";
}

/** Zones the wizard offers: 0 = no choice (fewer than 2 servers, or the
 *  capacity — admin-only — is unknown), else min(3, servers). */
export function zonesOffered(capacity) {
  const n = capacity && Number.isInteger(capacity.servers) ? capacity.servers : 0;
  return n < 2 ? 0 : Math.min(3, n);
}

/** The zone count a wizard starts from: 3 when 3 can be offered, else 1. */
export function defaultZones(offered) {
  return offered >= 3 ? 3 : 1;
}

/** A per-zone count nobody typed: the tier minimum spread over the zones. */
export function perZoneDefault(minNodes, zones) {
  return String(Math.ceil(minNodes / Math.max(1, zones)));
}

/** The tiers with every untyped (`null`) node count filled for `zones`. */
export function resolveTiers(tiers, zones, defaults) {
  const out = { ...tiers };
  COLD_TIERS.forEach(t => {
    const row = tiers[t];
    if (row && row.nodes == null) out[t] = { ...row, nodes: perZoneDefault(rule(defaults, t).min_nodes, zones) };
  });
  return out;
}

/** The size step's starting state: hot alone (warm and cold not added) and
 *  hot's days for when one is. */
export function initialTiers(defaults) {
  return { warm: null, cold: null, days: { hot: String(defaults.lifecycle.hot ?? 3) } };
}

/** Add warm or cold at its minimum nodes (`null`: the per-zone count follows
 *  the zones until typed), the ladder's first rung, and its default days. */
export function addTier(tiers, t, defaults) {
  const r = rule(defaults, t);
  const memory = `${LADDER_GIB[0]}Gi`;
  const days = defaults.lifecycle[t] ?? (t === "warm" ? 7 : 14);
  return {
    ...tiers,
    [t]: { nodes: null, size: memory, memory, disk: diskFor(memory, r.default_ratio), cpu: "" },
    days: { ...tiers.days, [t]: String(days) },
  };
}

/** Remove a tier and its days: a removed tier sends neither. */
export function removeTier(tiers, t) {
  const days = { ...tiers.days };
  delete days[t];
  return { ...tiers, [t]: null, days };
}

export function isTiered(tiers) {
  return !!(tiers && (tiers.warm || tiers.cold));
}

/** Every OpenSearch node the cards add up to (the masters rule counts these):
 *  the per-zone counts times the zones. */
export function tierNodes(tiers, hot, zones = 1) {
  return zones * COLD_TIERS.reduce((n, t) => n + (tiers[t] ? int(tiers[t].nodes) || 0 : 0), int(hot.nodes) || 0);
}

export function hasMasters(tiers, hot, defaults, zones = 1) {
  return tierNodes(tiers, hot, zones) > defaults.masters.above;
}

export function tierDaysTotal(tiers) {
  return ["hot", ...COLD_TIERS].reduce((n, t) => n + (tiers.days[t] != null ? int(tiers.days[t]) || 0 : 0), 0);
}

/** `hot 3d → cold 14d` — the present tiers, in order. `days` is either the
 *  form's (strings) or a `tiers::Lifecycle` from the server (numbers, absent
 *  tiers absent). */
export function lifecycleWalk(days) {
  return ["hot", ...COLD_TIERS].filter(t => days[t] != null && days[t] !== "").map(t => `${t} ${days[t]}d`).join(" → ");
}

/** What the cards reserve, for the capacity preview: every pool, every zone
 *  (the dedicated masters are 3 in all, whatever the zones). */
export function tierTotals(tiers, hot, defaults, zones = 1) {
  let mem = 0, disk = 0;
  const add = (row) => {
    const n = (int(row.nodes) || 0) * zones;
    mem += qtyBytes(row.memory) * n;
    disk += qtyBytes(row.disk) * n;
  };
  add(hot);
  COLD_TIERS.forEach(t => tiers[t] && add(tiers[t]));
  if (hasMasters(tiers, hot, defaults, zones)) {
    mem += qtyBytes(defaults.masters.memory) * defaults.masters.count;
    disk += qtyBytes(defaults.masters.disk) * defaults.masters.count;
  }
  return { mem, disk };
}

/** Per-field errors, keyed `<tier>.<field>` and `days`; empty = valid. Hot's
 *  node floor always holds (ADR-016); its memory, RAM:disk and CPU rules only
 *  when a tier is added — an untiered create is sized as it always was. The
 *  floors are on the total (per zone × zones), as `api::parse_tiers` checks. */
export function tierErrors(tiers, hot, defaults, t, zones = 1, maxCpu = 0) {
  const err = {};
  const tiered = isTiered(tiers);
  const check = (tier, row, sizeRules) => {
    const r = rule(defaults, tier);
    const label = t[`tier_${tier}`];
    const nodes = int(row.nodes);
    if (Number.isNaN(nodes) || nodes < 1 || nodes * zones < r.min_nodes) {
      // Next to a "nodes per zone" field the minimum must say per zone too:
      // "at least 3" there reads as 3 per zone.
      err[`${tier}.nodes`] = zones > 1
        ? fill(t.tier_err_nodes_zone, label, r.min_nodes, perZoneDefault(r.min_nodes, zones), zones)
        : fill(t.tier_err_nodes, label, r.min_nodes);
    }
    // The CPU field is always open (ADR-077 amendment 3): checked whenever
    // something is typed, tiered or not. Blank, the suggestion is what the
    // pool gets, so the ceiling holds for it too (its floor always does).
    const cpu = normCpu(row.cpu)
      ? cpuError(row.cpu, defaults.min_cpu_millis, maxCpu, label, t)
      : cpuError(tier === "hot" ? hotCpuSuggestion(row, tiered, defaults)
        : derivedCpu(row.memory, r.gb_per_vcpu, defaults.min_cpu_millis), 0, maxCpu, label, t);
    if (cpu) err[`${tier}.${cpu.kind === "ceiling" ? "cpu_max" : "cpu"}`] = cpu.text;
    if (!sizeRules) return;
    const mem = qtyBytes(row.memory);
    if (!mem || mem < GiB || mem > 62 * GiB) err[`${tier}.memory`] = fill(t.tier_err_mem, label);
    const disk = qtyBytes(row.disk);
    if (!disk) err[`${tier}.disk`] = fill(t.tier_err_disk_bad, label);
    else if (mem && Math.floor(disk / MiB) > Math.floor(mem / MiB) * r.max_ratio) {
      err[`${tier}.disk`] = fill(t.tier_err_disk, label, r.max_ratio, `${Math.floor((mem / GiB) * r.max_ratio)}Gi`);
    }
  };
  check("hot", hot, tiered);
  COLD_TIERS.forEach(tier => tiers[tier] && check(tier, tiers[tier], true));
  if (tiered) {
    const present = ["hot", ...COLD_TIERS].filter(x => x === "hot" || tiers[x]);
    if (present.some(x => !(int(tiers.days[x]) >= 1)) || tierDaysTotal(tiers) > defaults.max_days) {
      err.days = fill(t.tier_err_days, defaults.max_days);
    }
  }
  return err;
}

/** The `ClusterReq.tiers` wire shape: hot, and only the tiers added — their
 *  sizes and their days. */
export function tiersPayload(tiers, hot) {
  const row = r => ({
    nodes: int(r.nodes), memory: String(r.memory).trim(), disk: String(r.disk).trim(),
  });
  const out = { hot: row(hot), days: { hot: int(tiers.days.hot) } };
  COLD_TIERS.forEach(t => {
    if (tiers[t]) {
      out[t] = row(tiers[t]);
      out.days[t] = int(tiers.days[t]);
    }
  });
  return out;
}

/** One line per pool, for the summary and the review: total nodes. */
export function tierLines(tiers, hot, defaults, lang, zones = 1) {
  const line = (key, r, z = zones) => ({ key, nodes: String((int(r.nodes) || 0) * z), memory: fmtQty(r.memory, lang), disk: fmtQty(r.disk, lang) });
  const lines = [line("hot", hot)];
  COLD_TIERS.forEach(t => tiers[t] && lines.push(line(t, tiers[t])));
  if (hasMasters(tiers, hot, defaults, zones)) {
    lines.push(line("masters", { nodes: defaults.masters.count, memory: defaults.masters.memory, disk: defaults.masters.disk }, 1));
  }
  return lines;
}

function Err({ errors, keys }) {
  return keys.filter(k => errors[k]).map(k => (
    <div key={k} className="hint" style={{ color: "var(--danger-text)", marginTop: 4 }}
      data-testid={k.endsWith(".cpu_max") ? "cpu-err-ceiling" : undefined}>{errors[k]}</div>
  ));
}

/** The CPU input every pool card carries (ADR-077 amendment 3): blank = the
 *  suggestion, shown as the placeholder; the limit in effect beside it. */
function CpuField({ id, testid, value, suggestion, onChange, invalid, t }) {
  const limit = cpuLimit(normCpu(value) || suggestion);
  return (
    <Field label={t.cpu_label} hint={limit ? fill(t.cpu_limit_fact, limit) : undefined} htmlFor={id}>
      <input id={id} className={`input mono${invalid ? " invalid" : ""}`} data-testid={testid} inputMode="decimal"
        placeholder={suggestion} value={value} onChange={e => onChange(e.target.value)} />
    </Field>
  );
}

/** "Total: 15 GB disk · 6 GB RAM · up to 3 vCPU · 3 nodes". `cpu` is one
 *  node's CPU limit, "" when unknown; `row.nodes` is per zone. */
function TotalLine({ tier, row, cpu, zones, lang, t }) {
  const n = (int(row.nodes) || 0) * zones;
  const gib = q => fmtQty(`${(qtyBytes(q) * n) / GiB}Gi`, lang);
  const millis = cpuMillis(cpu);
  // vCPU as a number in the person's language ("4,5"), not a quantity ("4500m").
  const cpuTotal = millis && !Number.isNaN(millis)
    ? new Intl.NumberFormat(lang, { maximumFractionDigits: 2 }).format((millis * n) / 1000) : "—";
  return (
    <p className="hint mono tier-total" data-testid={`tier-${tier}-total`}>
      {fill(t.tier_total, gib(row.disk), gib(row.memory), cpuTotal, n)}
    </p>
  );
}

function DaysField({ tier, tiers, onChange, errors, t }) {
  return (
    <Field label={fill(t.tier_days_in, t[`tier_${tier}`])} htmlFor={`tier-days-${tier}`}>
      <input id={`tier-days-${tier}`} className={`input${errors.days ? " invalid" : ""}`} inputMode="numeric"
        data-testid={`tier-days-${tier}`} value={tiers.days[tier] ?? ""}
        onChange={e => onChange({ ...tiers, days: { ...tiers.days, [tier]: e.target.value } })} />
    </Field>
  );
}

/** The hot card: always on. `hot` is the form's own state — `size` (a preset
 *  key or "custom"), `nodes`, and the custom `memory`/`disk`/`cpu`/`extra`
 *  with the resolved `heap` — owned by `CreateView` so an untiered create
 *  keeps sending today's fields. */
export function HotCard({ hot, onHot, presets, fit, tiers, onTiers, tiered, zones = 1, defaults, errors, lang }) {
  const t = STR[lang];
  const custom = hot.size === CUSTOM;
  const r = rule(defaults, "hot");
  const preset = k => presets[k] || {};
  const option = k => fill(t.tier_option, fmtQty(preset(k).disk, lang), fmtQty(preset(k).mem, lang), PRESET_CPU[k] || "—");
  // The suggestion: tiered, the server derives hot's CPU from memory
  // (`api::parse_tiers`); untiered, a preset keeps its own (`k8s::sizing`) and
  // Custom follows the memory — `CreateView` sends that one, as the server
  // would otherwise keep the preset's.
  const suggestion = hotCpuSuggestion(hot, tiered, defaults);
  const cpuShown = cpuLimit(normCpu(hot.cpu) || suggestion);
  return (
    <div className="tier-card" data-testid="tier-card-hot">
      <div className="tier-card-head">
        <b>{t.tier_hot_title}</b>
        <span className="hint">{t.tier_hot_desc}</span>
      </div>
      <div className="tier-card-grid">
        <Field label={t.tier_size} htmlFor="tier-hot-size">
          <select id="tier-hot-size" className="select" data-testid="tier-hot-size" value={hot.size}
            onChange={e => onHot({ size: e.target.value })}>
            {Object.keys(presets).map(k => (
              <option key={k} value={k}>{(t[`size_${k}`] || preset(k).label)} · {option(k)}</option>
            ))}
            <option value={CUSTOM} data-testid="size-advanced">{t.tier_custom}</option>
          </select>
        </Field>
        <Field label={zones > 1 ? t.tier_nodes_zone : t.tier_nodes} htmlFor="tier-hot-per-zone">
          <input id="tier-hot-per-zone" className={`input mono${errors["hot.nodes"] ? " invalid" : ""}`} inputMode="numeric"
            data-testid="tier-hot-per-zone" value={hot.nodes} onChange={e => onHot({ nodes: e.target.value })} />
        </Field>
        <CpuField id="tier-hot-cpu" testid="tier-hot-cpu" value={hot.cpu} suggestion={suggestion}
          onChange={cpu => onHot({ cpu })} invalid={errors["hot.cpu"] || errors["hot.cpu_max"]} t={t} />
        {tiered && <DaysField tier="hot" tiers={tiers} onChange={onTiers} errors={errors} t={t} />}
      </div>
      {!custom && fit && int(hot.nodes) * zones === 3 && (
        <p className="hint" style={{ margin: "4px 0 0" }}>
          {fit.count <= 0 ? t.wiz_fit_none : fit.count === 1 ? t.wiz_fit_one : fill(t.wiz_fit, fit.count)}
        </p>
      )}
      {custom && (
        <div className="tier-card-grid view-enter">
          <Field label={t.node_mem} tip={t.node_mem_hint} htmlFor="create-mem">
            <input id="create-mem" className={`input mono${errors["hot.memory"] ? " invalid" : ""}`} value={hot.memory}
              onChange={e => onHot({ memory: e.target.value })} />
          </Field>
          <Field label={t.disk} htmlFor="create-disk">
            <input id="create-disk" className={`input mono${errors["hot.disk"] ? " invalid" : ""}`} value={hot.disk}
              title={tiered ? fill(t.tier_disk_tip, r.max_ratio) : undefined} onChange={e => onHot({ disk: e.target.value })} />
          </Field>
          <div className="fact">{t.jvm}: <b>{fmtQty(hot.heap, lang)}</b></div>
          <div style={{ gridColumn: "1 / -1" }}>
            <Field label={t.extra} hint={t.extra_hint} htmlFor="create-extra">
              <textarea id="create-extra" className="textarea mono" value={hot.extra} onChange={e => onHot({ extra: e.target.value })}
                placeholder={"indices.query.bool.max_clause_count: 2048"} />
            </Field>
          </div>
        </div>
      )}
      <TotalLine tier="hot" row={hot} cpu={cpuShown} zones={zones} lang={lang} t={t} />
      <Err errors={errors} keys={["hot.nodes", "hot.memory", "hot.disk", "hot.cpu", "hot.cpu_max"]} />
    </div>
  );
}

/** A warm or cold card: collapsed behind "+ Add capacity", or the tier's
 *  size, nodes, total and days with "Remove". */
export function TierCard({ tier, tiers, onChange, zones = 1, defaults, errors, lang }) {
  const t = STR[lang];
  const r = rule(defaults, tier);
  // `tiers` is the form's own state (an untyped count is null); edits write
  // back to it, so a size change never pins the count the zones chose.
  const row = tiers[tier];
  const head = (
    <div className="tier-card-head">
      <b>{t[`tier_${tier}`]}</b>
      <span className="hint">{t[`tier_${tier}_desc`]}</span>
      {row && (
        <Btn variant="ghost" size="sm" data-testid={`tier-remove-${tier}`} style={{ marginLeft: "auto" }}
          onClick={() => onChange(removeTier(tiers, tier))}>{t.tier_remove}</Btn>
      )}
    </div>
  );
  if (!row) {
    return (
      <div className="tier-card collapsed" data-testid={`tier-card-${tier}`}>
        {head}
        <button type="button" className="btn-link" data-testid={`tier-add-${tier}`}
          onClick={() => onChange(addTier(tiers, tier, defaults))}>
          <Icon name="plus" size={13} /> {t.tier_add}
        </button>
      </div>
    );
  }
  const set = patch => onChange({ ...tiers, [tier]: { ...row, ...patch } });
  const pick = size => size === CUSTOM
    ? set({ size })
    : set({ size, memory: size, disk: diskFor(size, r.default_ratio) });
  const derived = derivedCpu(row.memory, r.gb_per_vcpu, defaults.min_cpu_millis);
  const nodes = row.nodes ?? perZoneDefault(r.min_nodes, zones);
  const rung = gib => {
    const mem = `${gib}Gi`;
    return fill(t.tier_option, fmtQty(diskFor(mem, r.default_ratio), lang), fmtQty(mem, lang),
      cpuLimit(derivedCpu(mem, r.gb_per_vcpu, defaults.min_cpu_millis)));
  };
  return (
    <div className="tier-card" data-testid={`tier-card-${tier}`}>
      {head}
      <div className="tier-card-grid">
        <Field label={t.tier_size} htmlFor={`tier-${tier}-size`}>
          <select id={`tier-${tier}-size`} className="select" data-testid={`tier-${tier}-size`} value={row.size}
            onChange={e => pick(e.target.value)}>
            {LADDER_GIB.map(g => <option key={g} value={`${g}Gi`}>{rung(g)}</option>)}
            <option value={CUSTOM}>{t.tier_custom}</option>
          </select>
        </Field>
        <Field label={zones > 1 ? t.tier_nodes_zone : t.tier_nodes} htmlFor={`tier-${tier}-per-zone`}>
          <input id={`tier-${tier}-per-zone`} className={`input mono${errors[`${tier}.nodes`] ? " invalid" : ""}`}
            inputMode="numeric" data-testid={`tier-${tier}-per-zone`} value={nodes} onChange={e => set({ nodes: e.target.value })} />
        </Field>
        <CpuField id={`tier-${tier}-cpu`} testid={`tier-${tier}-cpu`} value={row.cpu} suggestion={derived}
          onChange={cpu => set({ cpu })} invalid={errors[`${tier}.cpu`] || errors[`${tier}.cpu_max`]} t={t} />
        <DaysField tier={tier} tiers={tiers} onChange={onChange} errors={errors} t={t} />
      </div>
      {row.size === CUSTOM && (
        <div className="tier-card-grid view-enter">
          <Field label={t.node_mem} htmlFor={`tier-${tier}-memory`}>
            <input id={`tier-${tier}-memory`} className={`input mono${errors[`${tier}.memory`] ? " invalid" : ""}`}
              data-testid={`tier-${tier}-memory`} value={row.memory} onChange={e => set({ memory: e.target.value })} />
          </Field>
          <Field label={t.disk} htmlFor={`tier-${tier}-disk`}>
            <input id={`tier-${tier}-disk`} className={`input mono${errors[`${tier}.disk`] ? " invalid" : ""}`}
              data-testid={`tier-${tier}-disk`} title={fill(t.tier_disk_tip, r.max_ratio)} value={row.disk}
              onChange={e => set({ disk: e.target.value })} />
          </Field>
        </div>
      )}
      <TotalLine tier={tier} row={{ ...row, nodes }} cpu={cpuLimit(normCpu(row.cpu) || derived)} zones={zones} lang={lang} t={t} />
      <Err errors={errors} keys={[`${tier}.nodes`, `${tier}.memory`, `${tier}.disk`, `${tier}.cpu`, `${tier}.cpu_max`]} />
    </div>
  );
}

/** How many servers the deployment spreads over: one radio per zone count
 *  offered, the hint for the one chosen, and — on exactly 2 servers — the
 *  quorum warning (a warning, never a block). */
export function ZoneChoice({ offered, servers, zones, onZones, lang }) {
  const t = STR[lang];
  return (
    <div className="zone-choice" role="radiogroup" aria-label={t.zones_label}>
      <span className="zone-choice-label">{t.zones_label}</span>
      {Array.from({ length: offered }, (_, i) => i + 1).map(n => (
        <label key={n} className="check-row">
          <input type="radio" name="zones" data-testid={`zones-${n}`} checked={zones === n} onChange={() => onZones(n)} />
          {n === 1 ? t.zones_one : fill(t.zones_many, n)}
        </label>
      ))}
      <p className="hint zone-choice-hint" data-testid="zones-hint">{zones > 1 ? fill(t.zones_hint, zones) : t.zones_hint_one}</p>
      {servers === 2 && zones > 1 && (
        <Banner tone="warn" testid="zones-quorum" title={t.zones_quorum_h} className="zone-choice-hint">{t.zones_quorum_p}</Banner>
      )}
    </div>
  );
}

/** The CPU of the dedicated masters, as `topology::masters_pool` derives it. */
export function mastersCpuSuggestion(defaults) {
  return derivedCpu(defaults.masters.memory, defaults.masters.gb_per_vcpu, defaults.min_cpu_millis);
}

/** Hot's suggested CPU request: tiered, or Custom, from its memory; a preset
 *  untiered keeps the preset's own. */
export function hotCpuSuggestion(hot, tiered, defaults) {
  const r = rule(defaults, "hot");
  return tiered || hot.size === CUSTOM
    ? derivedCpu(hot.memory, r.gb_per_vcpu, defaults.min_cpu_millis)
    : presetRequest(hot.size);
}

/** The dedicated masters, shown by themselves when the rule applies, with
 *  their CPU (ADR-077 amendment 3). */
export function MastersLine({ defaults, cpu = "", onCpu = () => {}, errors = {}, lang }) {
  const t = STR[lang];
  const m = defaults.masters;
  return (
    <div className="tier-line" data-testid="tier-masters">
      <p className="hint" title={fill(t.tier_masters, m.count, fmtQty(m.memory, lang), m.above)}>
        {fill(t.tier_masters_line, m.count, fmtQty(m.memory, lang), fmtQty(m.disk, lang))}
      </p>
      <div className="tier-card-grid">
        <CpuField id="cpu-masters" testid="cpu-masters" value={cpu} suggestion={mastersCpuSuggestion(defaults)}
          onChange={onCpu} invalid={errors["masters.cpu"] || errors["masters.cpu_max"]} t={t} />
      </div>
      <Err errors={errors} keys={["masters.cpu", "masters.cpu_max"]} />
    </div>
  );
}

/** Dashboards, which every deployment gets, with its CPU (amendment 3). */
export function DashboardsLine({ defaults, cpu = "", onCpu = () => {}, errors = {}, lang }) {
  const t = STR[lang];
  return (
    <div className="tier-line" data-testid="tier-dashboards">
      <p className="hint">{t.dashboards_line}</p>
      <div className="tier-card-grid">
        <CpuField id="cpu-dashboards" testid="cpu-dashboards" value={cpu} suggestion={defaults.dashboards.cpu}
          onChange={onCpu} invalid={errors["dashboards.cpu"] || errors["dashboards.cpu_max"]} t={t} />
      </div>
      <Err errors={errors} keys={["dashboards.cpu", "dashboards.cpu_max"]} />
    </div>
  );
}

/** The masters' and Dashboards' CPU errors, keyed like `tierErrors`. */
export function lineCpuErrors({ masters, dashboards, showMasters, defaults, maxCpu, t }) {
  const err = {};
  // Blank = the suggestion, which the ceiling holds for too (as `tierErrors`).
  const put = (key, value, suggestion, min, label) => {
    const e = normCpu(value) ? cpuError(value, min, maxCpu, label, t) : cpuError(suggestion, 0, maxCpu, label, t);
    if (e) err[`${key}.${e.kind === "ceiling" ? "cpu_max" : "cpu"}`] = e.text;
  };
  if (showMasters) put("masters", masters, mastersCpuSuggestion(defaults), defaults.min_cpu_millis, t.tier_masters_label);
  put("dashboards", dashboards, defaults.dashboards.cpu, defaults.dashboards.min_cpu_millis, "Dashboards");
  return err;
}

/** "Lifecycle: hot 3d → warm 7d → deleted (10 days)", or the days error. */
export function LifecycleLine({ tiers, errors, lang }) {
  const t = STR[lang];
  return errors.days
    ? <div className="hint tier-line" style={{ color: "var(--danger-text)" }}>{errors.days}</div>
    : <p className="hint mono tier-line" data-testid="tier-days-total">{fill(t.tier_lifecycle, lifecycleWalk(tiers.days), tierDaysTotal(tiers))}</p>;
}
