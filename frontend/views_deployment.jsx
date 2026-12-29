// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
/* ============================================================
   Deployment detail — one header, six tabs grouped by TASK:

     overview   is it alive and taking data?      node_stats + metrics_series
     data       how does data get in?             catalog + OTel stack
     backup     can I get it back?                snapshot_config
     access     who gets in, from where?          credentials + auth provider + IP list
     config     size, retention, UI, delete       save_cluster + retention + next_ui
     activity   what is it doing right now?       activity + deployment_activity_log

   The old tabs were grouped by implementation (Edit / Security / Auth), so
   "give my team access" meant opening three of them. Delete lives at the
   bottom of Configuration and in the header's ⋯ menu — not under every tab.

   Numbers: one source per fact. The storage tile, the node rows and the
   trend chart all read `capacity_enforced` the same way (#95), so a
   local-path volume can no longer show 2930% on one line and 2 GB on the
   next. Health is a word through <StatusPill>; "green" never reaches the
   screen.
   ============================================================ */
import { useState, useEffect, useRef, useCallback, useMemo } from "react";
import { STR, sizeMeta } from "./i18n.jsx";
import { API, adaptMetrics, adaptSeries } from "./api.jsx";
import {
  Icon, copyText, Copyable, Btn, Confirm, Dialog, Field, FactField, FormSection, MiniMeter, StatTile,
  Banner, Tabs, Menu, PageHeader, StatusPill, healthTone,
  fmtInt, fmtDec, fmtShort, fmtBytes, fmtQty, fmtGib,
} from "./ui.jsx";
import { AuthProviderTab } from "./views_auth_provider.jsx";
import { SnapshotTab } from "./views_snapshot.jsx";
import { MeshTab } from "./views_mesh.jsx";
import { AddIntegrationDialog, CLUSTER_TARGET } from "./views_integration_add.jsx";
import { AgentCatalogue } from "./views_integration_v2.jsx";
import { ActivityPanel, ActivityDetails, lockReason, LockNotice } from "./views_activity.jsx";
import { relAge } from "./views_status.jsx";
import { Popup } from "./alerts.jsx";
import {
  lifecycleWalk, normCpu, cpuError, cpuLimit, cpuMillis, presetRequest, derivedCpu, TIER_DEFAULTS_FALLBACK,
  qtyBytes, fitPods, fitErrors, RoomLine, DEDICATED, openDedicated, dedicatedCpuSuggestion, dedicatedErrors,
  dashboardsErrors, dashboardsPayload,
} from "./views_create_tiers.jsx";

function fmt(s, ...args) {
  return args.reduce((acc, v, i) => acc.replaceAll(`{${i}}`, v), s || "");
}

// Per-node percentages, derived in one place so the row meters and the
// emphasis threshold can never disagree.
function heapPct(n) { return n.heapTotal ? (n.heapUsed / n.heapTotal) * 100 : 0; }
// A pool's name in the UI (ADR-077): the tiers, the dedicated pools, Dashboards.
function poolLabelOf(t, n) {
  return n === "nodes" ? t.tier_hot : n === "dashboards" ? "Dashboards"
    : n === "masters" ? t.tier_masters_short : n === "ml" ? t.dedicated_ml : n === "coord" ? t.dedicated_coord
    : (t[`tier_${n}`] || n);
}
function nodeDiskPct(n) { return n.diskTotal ? (n.diskUsed / n.diskTotal) * 100 : 0; }

// The size name in the user's language; a custom size keeps what the CR says.
function sizeLabel(size, t) { return t[`size_${size}`] || sizeMeta(size).label; }

// Parse a K8s storage quantity to bytes for the resize guard's shrink check.
function parseDisk(s) {
  if (!s) return null;
  const m = String(s).trim().match(/^([\d.]+)\s*(Gi|Mi|Ki|Ti|G|M|K|T)?$/);
  if (!m) return null;
  const mult = {
    Ki: 1024, Mi: 1024 ** 2, Gi: 1024 ** 3, Ti: 1024 ** 4,
    K: 1e3, M: 1e6, G: 1e9, T: 1e12, "": 1,
  }[m[2] || ""];
  return parseFloat(m[1]) * mult;
}

// A "nice" axis ceiling: 1 / 2 / 5 × 10^k just above the peak.
function niceMax(v) {
  if (!(v > 0)) return 1;
  const p = Math.pow(10, Math.floor(Math.log10(v)));
  for (const m of [1, 2, 5, 10]) if (m * p >= v) return m * p;
  return 10 * p;
}
function hhmm(ts) {
  const d = new Date(ts);
  return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
}

/* --- LineChart: axis, grid, area, time labels. Dependency-free SVG; the
   viewBox leaves room for the outermost labels. --- */
function LineChart({ points, lang, fmtY, height = 170 }) {
  const t = STR[lang];
  if (!points || points.length < 2) return <div className="chart-empty">{t.chart_no_data}</div>;
  const W = 640, H = height, L = 44, R = 12, T = 12, B = 24;
  const maxV = niceMax(Math.max(...points.map(p => p.v)));
  const t0 = points[0].ts, t1 = points[points.length - 1].ts;
  const x = (ts) => L + ((ts - t0) / Math.max(1, t1 - t0)) * (W - L - R);
  const y = (v) => T + (1 - Math.max(0, Math.min(1, v / maxV))) * (H - T - B);
  const path = points.map((p, i) => `${i ? "L" : "M"}${x(p.ts).toFixed(1)} ${y(p.v).toFixed(1)}`).join(" ");
  const last = points[points.length - 1];
  const ticks = [0, 0.5, 1];
  const xt = [0, 1 / 3, 2 / 3, 1].map(f => t0 + f * (t1 - t0));
  return (
    <svg viewBox={`0 0 ${W} ${H}`} role="img" aria-label={`${fmtY(last.v)} · ${hhmm(t0)}–${hhmm(t1)}`}>
      {ticks.map(f => (
        <g key={f}>
          <line className={f === 0 ? "axis" : "grid"} x1={L} x2={W - R} y1={y(f * maxV)} y2={y(f * maxV)} />
          <text x={L - 6} y={y(f * maxV) + 3} textAnchor="end">{fmtY(f * maxV)}</text>
        </g>
      ))}
      <path className="area" d={`${path} L${x(t1).toFixed(1)} ${y(0)} L${x(t0).toFixed(1)} ${y(0)} Z`} />
      <path className="line" d={path} />
      <circle className="end" cx={x(last.ts)} cy={y(last.v)} r="4" />
      {xt.map((ts, i) => (
        <text key={i} x={x(ts)} y={H - 6} textAnchor={i === 0 ? "start" : i === 3 ? "end" : "middle"}>{hhmm(ts)}</text>
      ))}
    </svg>
  );
}

/* --- Sparkline: a trend with no axis, for the secondary cards. --- */
function Spark({ values, max, color }) {
  const n = values.length;
  if (n === 0) return null;
  const hi = max || Math.max(1, ...values);
  const pts = values
    .map((v, i) => {
      const x = n === 1 ? 100 : (i / (n - 1)) * 100;
      const y = 28 - Math.max(0, Math.min(1, v / hi)) * 26 - 1;
      return `${x.toFixed(1)},${y.toFixed(1)}`;
    })
    .join(" ");
  return (
    <svg className="spark" viewBox="0 0 100 28" preserveAspectRatio="none"
      style={{ width: "100%", height: 28, display: "block", marginTop: 6 }} aria-hidden="true">
      <polyline points={pts} fill="none" stroke={color || "var(--accent)"}
        strokeWidth="1.5" strokeLinejoin="round" strokeLinecap="round"
        vectorEffect="non-scaling-stroke" />
    </svg>
  );
}

// The windows the trend chart offers → (minutes, buckets) for metrics_series.
const WINDOWS = [["1h", 60, 60], ["6h", 360, 72], ["24h", 1440, 96]];

/* --- A REFUSED upgrade only (ADR-048 invariant 4). --- */
function UpgradeFailure({ u, lang }) {
  const t = STR[lang];
  if (!u || u.state !== "failed") return null;
  return (
    <Banner tone="danger" icon="shield" title={t.upg_state_failed} testid="upgrade-failed">
      {u.reason && <pre>{u.reason}</pre>}
    </Banner>
  );
}

/* --- Version upgrade (ADR-048): the header button and its dialog. --- */
function UpgradeControl({ d, lang, onToast, openUpgrade }) {
  const t = STR[lang];
  const [opts, setOpts] = useState(null);
  const [open, setOpen] = useState(!!openUpgrade);
  const [target, setTarget] = useState("");
  const [advanced, setAdvanced] = useState(false);
  const [custom, setCustom] = useState("");
  const [ack, setAck] = useState(false);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const state = (d.upgrade && d.upgrade.state) || "idle";

  useEffect(() => { if (openUpgrade) setOpen(true); }, [openUpgrade]);

  useEffect(() => {
    let alive = true;
    API.upgradeOptions(d.id)
      .then(o => {
        if (!alive) return;
        setOpts(o);
        setTarget(prev => prev || o.suggested_version || (o.targets && o.targets[0] ? o.targets[0].version : ""));
      })
      .catch(() => { if (alive) setOpts(null); });
    return () => { alive = false; };
  }, [d.id, d.version, state, d.dashboards_version, d.suggested_version]);

  const version = d.version || (opts && opts.version) || "";
  const targets = (opts && opts.targets) || [];
  const dashBehind = !!(opts && opts.dashboards_behind);
  const suggested = d.suggested_version || (opts && opts.suggested_version) || "";
  const blocked = (opts && opts.blocked_reason) || "";
  const canOffer = targets.length > 0 || dashBehind;
  const chosen = advanced && custom.trim() ? custom.trim() : (dashBehind && !targets.length ? version : target);

  async function submit() {
    setBusy(true);
    setErr("");
    try {
      await API.upgradeCluster(d.id, chosen, { allowUntested: advanced, confirmUnverified: ack });
      setOpen(false);
      setAck(false);
      onToast(t.upg_started);
    } catch (e) {
      setErr(e.message || String(e));
    } finally {
      setBusy(false);
    }
  }

  if (!version) return null;
  return (
    <>
      {canOffer && state === "idle" && (
        <Btn variant="ghost" icon="arrowUp" data-testid="upgrade-open"
          onClick={() => { setErr(""); if (suggested) setTarget(suggested); setOpen(true); }}>
          {dashBehind && !targets.length
            ? t.upg_dash_retry
            : suggested ? `${t.upg_btn} ${suggested}` : t.upg_btn}
        </Btn>
      )}

      <Dialog open={open} onClose={() => !busy && setOpen(false)} title={t.upg_h} width={520} busy={busy} testid="upgrade-dialog">
        {blocked ? (
          <>
            <p className="lead" style={{ marginTop: 0 }}><b>{t.upg_blocked_h}</b></p>
            <p className="hint">{blocked}</p>
          </>
        ) : (
          <>
            {dashBehind && (
              <p className="hint">{fmt(t.upg_dash_behind, version, d.dashboards_version || "?")}</p>
            )}
            {targets.length > 0 && (
              <Field label={t.upg_target} htmlFor="upg-target">
                <select id="upg-target" className="select mono" value={target} disabled={advanced}
                  onChange={e => setTarget(e.target.value)}>
                  {targets.map(o => (
                    <option key={o.version} value={o.version}>
                      {o.version} · {t[`upg_note_${o.note}`] || o.note}
                    </option>
                  ))}
                </select>
              </Field>
            )}

            <h4 className="section-title" style={{ marginTop: 18 }}>{t.upg_blast_h}</h4>
            <p className="hint">{t.upg_blast_p}</p>
            <h4 className="section-title" style={{ marginTop: 14, color: "var(--danger-text)" }}>{t.upg_noback_h}</h4>
            <p className="hint">{t.upg_noback_p}</p>
            <p className="hint" style={{ marginTop: 8 }}>
              {d.snapshot && d.snapshot.configured
                ? fmt(t.upg_snapshot_ok, d.snapshot.schedule || "")
                : t.upg_snapshot_p}
            </p>

            <details style={{ marginTop: 12 }} open={advanced}>
              <summary style={{ cursor: "pointer", fontSize: 13 }}
                onClick={e => { e.preventDefault(); setAdvanced(a => !a); }}>{t.upg_advanced}</summary>
              <div style={{ marginTop: 10 }}>
                <Field label={t.upg_custom} hint={t.upg_custom_hint} htmlFor="upg-custom">
                  <input id="upg-custom" className="input mono" value={custom} placeholder="3.8.0"
                    onChange={e => setCustom(e.target.value)} />
                </Field>
                <label className="check-row" style={{ alignItems: "flex-start", fontSize: 12.5 }}>
                  <input type="checkbox" checked={ack} onChange={e => setAck(e.target.checked)} />
                  <span>{t.upg_unverified}</span>
                </label>
              </div>
            </details>
          </>
        )}

        {err && <p className="field-err" style={{ marginTop: 12 }}>{err}</p>}

        <div className="dialog-actions">
          <Btn variant="outline" onClick={() => setOpen(false)} disabled={busy}>{t.cancel}</Btn>
          <Btn variant="primary" icon="arrowUp" disabled={busy || !!blocked || !chosen} onClick={submit}>
            {t.upg_confirm}
          </Btn>
        </div>
      </Dialog>
    </>
  );
}

/* --- #47: a spent provisioning schedule says so — an alert in the tray, on
   every tab, with the way out. Muted per deployment; a later failure of the
   same schedule is the same fact, and the retry button is on the popup. --- */
function ProvisioningBanner({ d, lang, onToast }) {
  const t = STR[lang];
  const p = d.provisioning;
  const [busy, setBusy] = useState(false);
  if (!p || p.state !== "failed") return null;
  const retry = async () => {
    setBusy(true);
    try {
      await API.retryProvisioning(d.id);
      onToast(t.prov_retry_sent);
    } catch {
      onToast(t.prov_retry_fail, false);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Popup id={`provisioning-failed:${d.id}`} tone="warn" title={t.prov_failed_title} testid="prov-banner" t={t}
      action={<Btn size="sm" data-testid="prov-retry" onClick={retry} disabled={busy}>{busy ? t.prov_retrying : t.prov_retry}</Btn>}>
      {fmt(t.prov_failed_body, p.attempts)}
      {p.last_error ? <pre data-testid="prov-last-error">{p.last_error}</pre> : null}
    </Popup>
  );
}

/* --- #26: one copy per volume on a sub-3-node host cluster. An alert in the
   tray with the way to the thing that mitigates it (the backup); muted per
   deployment, because the operator who read it once has decided. --- */
function SingleCopyBanner({ d, lang, hostNodes, onTab }) {
  const t = STR[lang];
  if (!(hostNodes.length > 0 && hostNodes.length < 3)) return null;
  const snap = d.snapshot || {};
  const bak = snap.configured
    ? (snap.schedule ? fmt(t.single_copy_bak_sched, snap.schedule) : fmt(t.single_copy_bak, t.snap_chip_on))
    : t.single_copy_nobak;
  return (
    <Popup id={`single-copy:${d.id}`} tone="warn" title={t.single_copy_h} testid="single-copy" t={t}
      action={<Btn variant="outline" size="sm" onClick={() => onTab("backup")}>{t.single_copy_cta}</Btn>}>
      {fmt(t.single_copy_p, hostNodes.length)} {bak}
    </Popup>
  );
}

/* ============================================================
   Overview
   ============================================================ */
function OverviewTab({ d, lang, onToast, hostNodes, onTab }) {
  const t = STR[lang];
  const [nodes, setNodes] = useState([]);
  // Dashboards' pods: not OpenSearch nodes, listed beside them (ADR-077 am. 4).
  const [dash, setDash] = useState([]);
  const [totals, setTotals] = useState({ docs: 0, dataBytes: 0, enforced: true });
  const [win, setWin] = useState(0);
  const [points, setPoints] = useState([]);
  const [monitorDocs, setMonitorDocs] = useState(null);
  const [lastOk, setLastOk] = useState(0);
  const [, setTick] = useState(0);
  const url = d.dashboard_url;

  // Live per-node stats. While the deployment is still provisioning
  // OpenSearch isn't answering — stay quiet, but remember WHEN the last good
  // answer came in.
  useEffect(() => {
    let alive = true;
    const load = () => API.nodeStats(d.id)
      .then(m => {
        if (!alive) return;
        const a = adaptMetrics(m);
        setNodes(a.nodes);
        setDash(a.dashboards);
        setTotals({ docs: a.total_docs, dataBytes: a.data_used_bytes, enforced: a.capacity_enforced });
        setLastOk(Date.now());
      })
      .catch(() => {});
    load();
    const h = setInterval(load, 5000);
    return () => { alive = false; clearInterval(h); };
  }, [d.id]);

  // The series: feeds the chart, the doc delta and the "receiving" claim
  // (monitor docs, #47) — fetched once per window, never twice.
  useEffect(() => {
    let alive = true;
    const [, minutes, buckets] = WINDOWS[win];
    const load = () => API.metricsSeries(d.id, minutes, buckets)
      .then(s => { if (alive) { const a = adaptSeries(s); setPoints(a.points); setMonitorDocs(a.monitorDocs); } })
      .catch(() => {});
    load();
    const h = setInterval(load, 10000);
    return () => { alive = false; clearInterval(h); };
  }, [d.id, win]);

  useEffect(() => {
    const h = setInterval(() => setTick(x => x + 1), 1000);
    return () => clearInterval(h);
  }, []);

  const last = points.length ? points[points.length - 1] : null;
  const first = points.length ? points[0] : null;
  const rate = last ? last.rate : 0;
  const hasMonitors = monitorDocs !== null;
  const monitorReceiving = hasMonitors && monitorDocs > 0;
  const integCount = (d.monitors || []).length + (d.otel_stack ? 1 : 0);
  // One storage story for the whole tab (#95): under a node-local provisioner
  // the requested capacity is not enforced, so no percentage anywhere.
  const enforced = totals.enforced !== false;
  const reservedGib = nodes.reduce((s, n) => s + (n.pvcBound ? n.diskTotal : 0), 0);
  const usedGib = nodes.reduce((s, n) => s + (n.pvcBound ? n.diskUsed : 0), 0);
  const diskPct = enforced && reservedGib ? (usedGib / reservedGib) * 100 : 0;
  const act = d.activity || { kind: "idle" };
  const nodesOk = d.nodes_ready === d.node_count && d.node_count > 0;
  const nodesSub = !nodesOk
    ? (d.phase || t.ov_nodes_degraded)
    : act.kind === "idle"
      ? t.ov_nodes_ok
      : `${t.ov_nodes_ok} · ${t[`act_badge_${act.kind}`] || ""}`;
  const staleSecs = lastOk ? Math.floor((Date.now() - lastOk) / 1000) : null;
  const stale = staleSecs !== null && staleSecs > 30;
  const docsDelta = first && last ? last.docs - first.docs : 0;

  const chartPts = useMemo(() => points.map(p => ({ ts: p.ts, v: p.rate })), [points]);

  return (
    <div className="view-enter">
      <UpgradeFailure u={d.upgrade} lang={lang} />
      {/* Creation, upgrade and restart share one panel (ADR-050). */}
      <ActivityPanel d={d} lang={lang} />

      {/* The four questions an operator opens this screen to answer. */}
      <div className="stat-row">
        <StatTile label={t.documents} value={fmtInt(totals.docs, lang)} testid="tile-docs"
          sub={points.length > 1 ? fmt(t.ov_docs_delta_window, docsDelta > 0 ? `+${fmtShort(docsDelta, lang)}` : t.steady) : "—"} />
        <StatTile label={t.ov_ingestion} value={last ? fmtDec(rate, lang, 1) : "—"} unit={last ? t.ov_chart_unit : null} testid="tile-rate"
          sub={!hasMonitors ? t.ov_no_monitors
            : (monitorReceiving ? fmt(t.ov_receiving_from, integCount || 1) : t.ov_no_data)}
          tone={hasMonitors ? (monitorReceiving ? "ok" : "warn") : ""} />
        <StatTile label={t.ov_data_stored} value={nodes.length ? fmtBytes(totals.dataBytes, lang) : "—"} testid="tile-storage"
          sub={!nodes.length ? t.ov_awaiting
            : enforced && reservedGib ? `${fmtInt(diskPct, lang)}% ${fmt(t.ov_data_of, fmtGib(reservedGib, lang))}`
            : t.ov_storage_not_enforced}
          tone={enforced && diskPct >= 85 ? "warn" : ""} />
        <StatTile label={t.nodes_h} value={`${d.nodes_ready}/${d.node_count}`} testid="tile-nodes"
          sub={nodesSub}
          tone={nodesOk && act.kind === "idle" ? "ok" : "warn"} />
      </div>

      <div className="ov-grid">
        <div className="card">
          <div className="card-head">
            <h3>{t.ov_chart_h}</h3>
            <span className="sub">{t.ov_chart_unit}</span>
            <div className="right">
              <span className="hint" style={{ color: stale ? "var(--warn-text)" : undefined, fontSize: 12 }}>
                {staleSecs === null ? t.ov_connecting : fmt(t.ov_updated, `${staleSecs}s`)}
              </span>
              <div className="seg" role="group" aria-label={t.ov_window}>
                {WINDOWS.map(([label], i) => (
                  <button key={label} type="button" aria-pressed={win === i} onClick={() => setWin(i)}>{label}</button>
                ))}
              </div>
            </div>
          </div>
          <div className="chart" data-testid="ingestion-chart">
            <LineChart points={chartPts} lang={lang} fmtY={v => fmtDec(v, lang, v >= 10 ? 0 : 1)} />
          </div>
        </div>

        <div className="card">
          <div className="card-head"><h3><Icon name="plug" size={14} /> {t.ov_endpoints_h}</h3></div>
          <div className="ep-list">
            {url && (
              <div className="ep-row">
                <span className="lbl">{t.otel_ep_dashboards}</span>
                <span className="val">
                  <Copyable text={url} t={t} onCopy={onToast} />
                  <a href={url} target="_blank" rel="noreferrer" className="btn-link" style={{ fontSize: 12.5 }}>{t.open}<Icon name="ext" size={12} /></a>
                </span>
              </div>
            )}
            {d.opensearch_url && (
              <div className="ep-row">
                <span className="lbl">{t.otel_ep_opensearch}</span>
                <span className="val"><Copyable text={d.opensearch_url} t={t} onCopy={onToast} /></span>
              </div>
            )}
            {!url && d.dashboard_portforward && (
              <div className="ep-row">
                <span className="lbl">{t.portfwd_access}</span>
                <span className="val"><Copyable text={d.dashboard_portforward} t={t} onCopy={onToast} /></span>
              </div>
            )}
            <div className="ep-row">
              <span className="lbl">{t.ov_credentials}</span>
              <span className="val"><button type="button" className="btn-link" onClick={() => onTab("access")}>{t.ov_see_access} <Icon name="chevR" size={12} /></button></span>
            </div>
          </div>
        </div>
      </div>

      {/* One row per node: three meters side by side read as a comparison. A
          cell is emphasised only past the bar's own threshold — never the
          whole row, and never because of a number that means nothing here. */}
      <div className="card" style={{ marginBottom: 14 }}>
        <div className="card-head">
          <h3>{t.nodes_h}</h3>
          <span className="sub">{fmt(t.ov_nodes_ready_of, d.nodes_ready, d.node_count)}</span>
        </div>
        {nodes.length === 0 ? (
          <p className="hint" style={{ padding: "14px 16px" }}>{t.ov_gathering}</p>
        ) : (
          <table className="dtable node-table" data-testid="node-table">
            <thead>
              <tr><th>{t.cap_node}</th><th>{t.cfg_pool}</th><th>{t.cpu}</th><th>{t.heap}</th><th>{enforced ? t.ov_node_data : t.ov_node_docs}</th><th>{t.ov_node_status}</th></tr>
            </thead>
            <tbody>
              {nodes.map(n => {
                const hp = heapPct(n);
                const dp = nodeDiskPct(n);
                return (
                  <tr key={n.name} data-pool={n.pool} data-testid={`node-row-${n.name}`}>
                    <td className="nm" data-label={t.cap_node} title={n.name}>{n.name}</td>
                    <td data-label={t.cfg_pool}>{n.pool ? poolLabelOf(t, n.pool) : "—"}</td>
                    <td data-label={t.cpu}><MiniMeter label="" value={`${fmtInt(n.cpu, lang)}%`} pct={n.cpu} /></td>
                    <td data-label={t.heap}><MiniMeter label="" value={`${fmtInt(hp, lang)}%`} pct={hp} /></td>
                    <td data-label={enforced ? t.ov_node_data : t.ov_node_docs}>
                      {enforced
                        ? (n.pvcBound
                          ? <MiniMeter label="" value={`${fmtGib(n.diskUsed, lang)} / ${fmtGib(n.diskTotal, lang)}`} pct={dp} />
                          : <MiniMeter label="" value={n.pvcPhase || t.ov_node_pending} pct={null} />)
                        : <span className="num">{fmtInt(n.docs, lang)}</span>}
                    </td>
                    <td data-label={t.ov_node_status}>
                      <span className={`pill sm ${n.pvcBound && d.health !== "red" ? "green" : "yellow"}`}>
                        <span className="dot" />{n.pvcBound ? t.ov_node_ready : (n.pvcPhase || t.ov_node_pending)}
                      </span>
                    </td>
                  </tr>
                );
              })}
              {dash.map(p => (
                <tr key={p.name} data-pool="dashboards" data-testid={`node-row-${p.name}`}>
                  <td className="nm" data-label={t.cap_node} title={p.name}>{p.name}</td>
                  <td data-label={t.cfg_pool}>Dashboards</td>
                  <td data-label={t.cpu}>{p.cpuPct == null ? "—" : <MiniMeter label="" value={`${fmtInt(p.cpuPct, lang)}%`} pct={p.cpuPct} />}</td>
                  {/* No JVM heap: memory in use over its limit, said so. */}
                  <td data-label={t.heap} title={t.ov_dash_mem_hint}>
                    {p.memPct == null ? "—" : <MiniMeter label="" value={fmt(t.ov_dash_mem, fmtInt(p.memPct, lang))} pct={p.memPct} />}
                  </td>
                  <td data-label={enforced ? t.ov_node_data : t.ov_node_docs}>—</td>
                  <td data-label={t.ov_node_status}>
                    <span className={`pill sm ${p.ready ? "green" : "yellow"}`}>
                      <span className="dot" />{p.ready ? t.ov_node_ready : (p.phase || t.ov_node_pending)}
                    </span>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>

      {/* Trends: the follow-up question, never the first one. */}
      <h3 className="section-title" style={{ marginTop: 22 }}>{t.mt_h} <span style={{ textTransform: "none", letterSpacing: 0, fontWeight: 400 }}>· {WINDOWS[win][0]}</span></h3>
      {points.length < 2 ? (
        <p className="hint" data-testid="metrics-timeseries">{t.mt_empty}</p>
      ) : (
        <div className="spark-grid" data-testid="metrics-timeseries">
          {[
            { label: t.cpu, val: `${fmtInt(last.cpu, lang)}%`, values: points.map(p => p.cpu), max: 100 },
            { label: t.heap, val: `${fmtInt(last.heap, lang)}%`, values: points.map(p => p.heap), max: 100 },
            enforced
              ? { label: t.mt_disk, val: fmtGib(last.diskUsed, lang), values: points.map(p => p.diskUsed) }
              : { label: t.documents, val: fmtShort(last.docs, lang), values: points.map(p => p.docs) },
            { label: t.mt_indexing, val: `${fmtDec(last.rate, lang, 1)} ${t.ov_chart_unit}`, values: points.map(p => p.rate) },
          ].map(c => (
            <div className="card spark-card" key={c.label}>
              <div className="metric-head">
                <span className="lbl">{c.label}</span>
                <span className="val tnum">{c.val}</span>
              </div>
              <Spark values={c.values} max={c.max} />
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

/* ============================================================
   Configuration
   ============================================================ */
// Retention (ADR-062): what this deployment keeps, and whether its user has
// customized the policy inside OpenSearch.
function RetentionPanel({ d, lang, locked }) {
  const t = STR[lang];
  const [st, setSt] = useState(null);
  const [busy, setBusy] = useState(false);
  const [confirm, setConfirm] = useState(false);
  const [err, setErr] = useState("");

  useEffect(() => {
    let live = true;
    API.retentionStatus(d.id)
      .then(s => { if (live) setSt(s); })
      .catch(e => { if (live) setErr(e.message); });
    return () => { live = false; };
  }, [d.id]);

  async function reset() {
    setConfirm(false);
    setBusy(true);
    setErr("");
    try { setSt(await API.resetRetention(d.id)); }
    catch (e) { setErr(e.message); }
    finally { setBusy(false); }
  }

  const days = n => t.ret_days_value.replaceAll("{0}", String(n));
  return (
    <div data-testid="retention-panel">
      {!st && !err && <p className="hint">{t.ret_loading}</p>}
      {st && (
        <>
          <div className="kvrow"><span className="k">{t.ret_label}</span>
            <span className="v" data-testid="retention-days">{st.days ? days(st.days) : t.ret_forever}</span>
          </div>
          {st.state !== "none" && (
            <div className="kvrow"><span className="k">{t.ret_state}</span>
              <span className="v sans" data-testid="retention-state" title={st.detail || undefined}>
                {t["ret_state_" + st.state] || st.state}
              </span>
            </div>
          )}
          {st.source && (
            <div className="kvrow"><span className="k">{t.ret_source}</span>
              <span className="v sans" data-testid="retention-source">{t["ret_source_" + st.source] || st.source}</span>
            </div>
          )}
          {(st.otel || []).length > 0 && (
            <div data-testid="retention-otel">
              <div className="kvrow"><span className="k">{t.ret_otel_h}</span><span className="v" /></div>
              {st.otel.map(o => (
                <div className="kvrow" key={o.policy_id}>
                  <span className="k mono">{o.policy_id}</span>
                  <span className="v sans" title={o.detail || undefined}>
                    {t["ret_state_" + o.state] || o.state}{o.days ? ` · ${days(o.days)}` : ""}
                  </span>
                </div>
              ))}
            </div>
          )}
          {(st.state === "customized" || (st.otel || []).some(o => o.state === "customized")) &&
            <p className="hint" style={{ marginTop: 10 }}>{t.ret_customized_p}</p>}
          {st.tiers && (
            <p className="hint mono" style={{ marginTop: 8 }} data-testid="retention-tiers">
              {t.ret_tiers_walk.replace("{0}", lifecycleWalk(st.tiers))}
            </p>
          )}
          {st.days && <p className="hint" style={{ marginTop: 8 }} data-testid="retention-when">{t.ret_when_p}</p>}
          {st.default_days && (
            <Btn variant="outline" disabled={busy || !!locked} style={{ marginTop: 12 }}
              data-testid="retention-reset" onClick={() => setConfirm(true)}>
              {busy ? t.saving : `${t.ret_reset} · ${days(st.default_days)}`}
            </Btn>
          )}
        </>
      )}
      {err && <p className="field-err">{err}</p>}
      <Confirm open={confirm} title={t.ret_reset} body={t.ret_reset_confirm}
        confirmLabel={t.ret_reset} cancelLabel={t.cancel} icon="check" variant="primary"
        confirmTestid="retention-reset-confirm"
        onCancel={() => setConfirm(false)} onConfirm={reset} />
    </div>
  );
}

// The next-generation Dashboards UI: a deployment-level choice (ADR-053).
function NextUiPanel({ d, lang, onToast, locked }) {
  const t = STR[lang];
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const [confirm, setConfirm] = useState(false);
  const on = !!d.next_ui;
  const heldByStack = on && !!d.otel_stack;

  async function apply() {
    setConfirm(false);
    setBusy(true);
    setErr("");
    try {
      await API.setNextUi(d.id, !on);
      onToast(!on ? t.nextui_on_done : t.nextui_off_done);
    } catch (e) {
      setErr(e.message || String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div>
      <div style={{ display: "flex", alignItems: "center", gap: 10, flexWrap: "wrap", marginBottom: 8 }}>
        <span className={`badge ${on ? "green" : ""}`}>{on ? t.nextui_state_on : t.nextui_state_off}</span>
        <span className="hint">{on ? t.nextui_scope_ws : t.nextui_scope_tenant}</span>
      </div>
      {heldByStack && <p className="hint" style={{ marginBottom: 8 }}>{t.nextui_held}</p>}
      <Btn icon={on ? "chevL" : "check"} variant={on ? "outline" : "primary"}
        disabled={busy || !!locked || heldByStack}
        onClick={() => setConfirm(true)}>
        {busy ? t.saving : (on ? t.nextui_disable : t.nextui_enable)}
      </Btn>
      {err && <div className="field-err">{err}</div>}
      <Confirm open={confirm} title={on ? t.nextui_disable : t.nextui_enable}
        confirmLabel={on ? t.nextui_disable : t.nextui_enable}
        cancelLabel={t.cancel} icon="layers" variant={on ? "danger" : "primary"}
        onCancel={() => setConfirm(false)} onConfirm={apply}>
        <p className="hint">{on ? t.nextui_confirm_off : t.nextui_confirm_on}</p>
        <p className="hint">{t.nextui_confirm_roll}</p>
      </Confirm>
    </div>
  );
}

/** The fields of a dedicated pool's row the Config tab edits (amendment 4). */
const DED_FIELDS = ["nodes", "memory", "disk"];

function ConfigTab({ d, lang, onSave, onToast, locked, onDeleteRequest, onRestartRequest }) {
  const t = STR[lang];
  const preset = sizeMeta(d.size);
  const [size, setSize] = useState(["small", "medium", "large"].includes(d.size) ? d.size : "small");
  const [mem, setMem] = useState(d.mem || preset.mem);
  const [disk, setDisk] = useState(d.disk || preset.disk);
  const [extra, setExtra] = useState(d.extra_config || "");
  const [showAdv, setShowAdv] = useState(!!(d.extra_config || "").trim());
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  // The JVM heap is operator-managed (#55/ADR-035): resolved from the backend
  // so the UI never computes the rule.
  const [jvmHeap, setJvmHeap] = useState(d.heap || sizeMeta(size).heap);
  // CPU per pool (ADR-077 amendment 3): what the person typed, by pool name;
  // a pool not typed shows the CPU it runs with — hot's follows a size or
  // memory change, since the server no longer re-derives it.
  const [cpuTyped, setCpuTyped] = useState({});
  // What the servers have free (ADR-077 amendment 3, the fit). Admin only:
  // a tenant gets a 403 and no fit here (the server is its stop).
  const [rooms, setRooms] = useState(null);
  // Dedicated ML / coordinating pools (ADR-077 amendment 4), by kind:
  // undefined = untouched, null = removed, an object = the size as typed
  // ({nodes, memory, disk} strings). Dashboards' memory / replicas as typed.
  const [ded, setDed] = useState({});
  const [dashEdit, setDashEdit] = useState({});
  useEffect(() => {
    let live = true;
    API.clusterCapacity()
      .then((c) => { if (live && c && Array.isArray(c.rooms)) setRooms(c.rooms); })
      .catch(() => {});
    return () => { live = false; };
  }, []);
  useEffect(() => {
    let live = true;
    API.customSizing(mem, "")
      .then((p) => { if (live && p && p.heap) setJvmHeap(p.heap); })
      .catch(() => {});
    return () => { live = false; };
  }, [mem]);

  function pickSize(k) {
    setSize(k);
    const m = sizeMeta(k);
    setMem(m.mem);
    setDisk(m.disk);
  }

  // Resize guard (#16): disk can only grow — the backend enforces the same.
  const curBytes = parseDisk(d.disk);
  const newBytes = parseDisk(disk);
  const diskShrink = curBytes != null && newBytes != null && newBytes < curBytes;

  const base = ["small", "medium", "large"].includes(d.size) ? d.size : "small";

  // The resources table: every pool the CR has, then Dashboards. The
  // dedicated ML / coordinating rows (ADR-077 amendment 4) are edited in
  // place, an added one has no row in `d.pools`; `was` is what a row runs
  // with now (null for an added pool).
  const minCpu = TIER_DEFAULTS_FALLBACK.min_cpu_millis;
  const defaults = TIER_DEFAULTS_FALLBACK;
  const toInt = v => (/^\d+$/.test(String(v ?? "").trim()) ? parseInt(v, 10) : NaN);
  const read = d.pools || [];
  const readOf = kind => read.find(p => p.name === kind) || null;
  const dedRow = kind => {
    const cur = readOf(kind);
    const e = ded[kind];
    if (e === null || (!cur && !e)) return null;
    const size = e || { nodes: String(cur.replicas), memory: cur.memory, disk: cur.disk };
    // An added pool, or a memory edit, suggests the CPU its memory derives
    // (the server's rule); untouched, the row runs what it runs.
    const memMoved = !cur || qtyBytes(size.memory) !== qtyBytes(cur.memory);
    return {
      name: kind, replicas: toInt(size.nodes), memory: size.memory, disk: size.disk,
      cpu: cur ? cur.cpu : "", cpu_limit: cur ? cur.cpu_limit : "", min: minCpu,
      dedicated: true, edit: size, was: cur,
      follow: memMoved ? dedicatedCpuSuggestion(size, kind, defaults) : null,
    };
  };
  const pools = [
    ...read.filter(p => !DEDICATED.includes(p.name)).map(p => ({ ...p, min: minCpu, was: p })),
    ...DEDICATED.map(dedRow).filter(Boolean),
    ...(d.dashboards_cpu ? [{ name: "dashboards", replicas: null, memory: "", disk: "", cpu: d.dashboards_cpu, cpu_limit: d.dashboards_cpu_limit, min: TIER_DEFAULTS_FALLBACK.dashboards.min_cpu_millis, was: null }] : []),
  ];
  const tieredDep = pools.some(p => p.name === "warm" || p.name === "cold");
  const memRead = d.mem || preset.mem;
  // Hot untouched follows the suggestion: a preset picked (its memory with
  // it) suggests its own CPU — from memory on a tiered deployment, as at
  // create — and a memory typed suggests the CPU it derives.
  const hotFollow = (read) => {
    if (size !== base && mem === sizeMeta(size).mem) return tieredDep ? derivedCpu(mem, 4, minCpu) : presetRequest(size);
    if (mem !== memRead) return derivedCpu(mem, 4, minCpu) || read;
    return read;
  };
  const untyped = p => p.name === "nodes" ? hotFollow(p.cpu) : (p.follow || p.cpu);
  const cpuShown = p => cpuTyped[p.name] ?? untyped(p);
  const cpuInEffect = p => normCpu(cpuTyped[p.name]) || untyped(p);
  const sameCpu = (a, b) => { const x = cpuMillis(a); return x !== null && !Number.isNaN(x) && x === cpuMillis(b); };
  const poolLabel = n => poolLabelOf(t, n);
  // A typed CPU is checked against its floor; whether it fits the servers is
  // the fit's call below.
  const cpuErrOf = p => normCpu(cpuTyped[p.name])
    ? cpuError(cpuTyped[p.name], p.min, 0, poolLabel(p.name), { ...t, tier_err_cpu: t.cfg_err_cpu })
    : null;
  const cpuErrs = Object.fromEntries(pools.map(p => [p.name, cpuErrOf(p)]).filter(([, e]) => e));
  // The CPU changes the confirm names: pools that run now. An added pool
  // starts at its CPU; it is not "restarted".
  const cpuChanged = pools.filter(p => (p.was || !p.dedicated) && !sameCpu(cpuInEffect(p), p.cpu));
  // The dedicated rows' and Dashboards' own checks (the server's rules),
  // and the hot pool's resize guard on a dedicated disk: never smaller.
  const dedErrs = dedicatedErrors(
    Object.fromEntries(DEDICATED.filter(k => ded[k]).map(k => [k, { ...ded[k], cpu: "" }])), defaults, t);
  DEDICATED.forEach(k => {
    const cur = readOf(k);
    if (ded[k] && cur && qtyBytes(ded[k].disk) < qtyBytes(cur.disk)) {
      dedErrs[`${k}.disk`] = t.disk_shrink_err.replace(/\{cur\}/g, cur.disk);
    }
  });
  const dashErrs = dashboardsErrors(dashEdit, defaults, t);
  const dashReplicasRead = d.dashboards_replicas || 1;
  const dashReplicas = toInt(dashEdit.replicas) || dashReplicasRead;
  const dashMem = String(dashEdit.memory || "").trim() || d.dashboards_memory || TIER_DEFAULTS_FALLBACK.dashboards.memory;
  const dashChanged = (String(dashEdit.memory || "").trim() !== "" && qtyBytes(dashEdit.memory) !== qtyBytes(d.dashboards_memory))
    || (String(dashEdit.replicas || "").trim() !== "" && toInt(dashEdit.replicas) !== dashReplicasRead);
  const dedTouched = DEDICATED.some(k => ded[k] !== undefined);
  // A removed pool's nodes stop and their data goes (deployed models with
  // an ML pool): the confirm names it, like the pools a CPU change restarts.
  const removed = DEDICATED.filter(k => ded[k] === null && readOf(k));
  // The fit (ADR-077 amendments 3 and 4): the pods this save starts — the
  // pools whose CPU or (hot) memory changes, the dedicated pools added or
  // resized, every replica, and Dashboards when its CPU, memory or replicas
  // change — must fit what the servers have free. The page does not know
  // where a pool's pods run, so their current requests are given back to
  // the largest rooms: optimistic, and the server's exact check is the stop.
  const memOf = p => p.name === "nodes" ? mem : p.name === "dashboards" ? dashMem : p.memory;
  const dedMoved = p => p.dedicated && (!p.was || p.replicas !== p.was.replicas || qtyBytes(p.memory) !== qtyBytes(p.was.memory));
  const rolled = pools.filter(p => !sameCpu(cpuInEffect(p), p.cpu)
    || (p.name === "nodes" && qtyBytes(mem) !== qtyBytes(p.memory))
    || dedMoved(p)
    || (p.name === "dashboards" && dashChanged));
  const demand = rolled.flatMap(p => Array.from({ length: p.name === "dashboards" ? dashReplicas : (p.replicas || 0) }, () => ({
    pool: p.name, cpu: cpuMillis(cpuInEffect(p)) || 0, mem: qtyBytes(memOf(p)),
  })));
  const given = rooms && [...rooms].sort((a, b) => b.cpu_millis - a.cpu_millis).map(r => ({ ...r }));
  if (given && given.length) {
    let i = 0;
    rolled.filter(p => p.name !== "dashboards" && p.was).forEach(p => {
      for (let k = 0; k < (p.was.replicas || 0); k++, i++) {
        const r = given[i % given.length];
        r.cpu_millis += cpuMillis(p.was.cpu) || 0;
        r.mem_bytes += qtyBytes(p.was.memory);
      }
    });
  }
  const fit = given && demand.length ? fitPods(given, demand) : null;
  const fitErr = Object.values(fitErrors(fit, t, lang))[0] || null;
  // A save that takes the deployment above 5 OpenSearch nodes without
  // dedicated masters proceeds — moving the cluster manager is not a save's
  // (#294) — and says masters are recommended.
  const nodesAfter = pools.filter(p => p.name !== "masters" && p.name !== "dashboards")
    .reduce((n, p) => n + (p.name === "nodes" ? (d.hot_replicas || 0) : (p.replicas || 0)), 0);
  const mastersHint = dedTouched && !readOf("masters") && nodesAfter > TIER_DEFAULTS_FALLBACK.masters.above;
  const formErrs = [...Object.values(cpuErrs).map(e => e.text), ...Object.values(dedErrs), ...Object.values(dashErrs)];
  const cpuInvalid = formErrs.length > 0 || !!fitErr;

  const dirty = size !== base
    || mem !== (d.mem || preset.mem)
    || disk !== (d.disk || preset.disk)
    || extra !== (d.extra_config || "")
    || cpuChanged.length > 0
    || dedTouched
    || dashChanged;

  function reset() {
    setSize(base);
    setMem(d.mem || preset.mem);
    setDisk(d.disk || preset.disk);
    setExtra(d.extra_config || "");
    setCpuTyped({});
    setDed({});
    setDashEdit({});
  }

  async function save() {
    if (diskShrink) return;
    setBusy(true);
    try {
      await onSave({
        name: d.id, size, purpose: d.purpose,
        // The hot pool's own count (ADR-077): `node_count` sums every pool.
        nodes: String(d.hot_replicas || preset.nodes),
        memory: mem, disk, config: extra,
        monitors: (d.monitors || []).join(","),
        // Only the pools whose CPU changes (ADR-077 am. 3): the server keeps
        // every other pool's CPU as read, so nothing else restarts for it.
        // An added dedicated pool sends a CPU only when one was typed: the
        // server derives the rest from its memory.
        cpu: (() => {
          const named = [...cpuChanged, ...pools.filter(p => p.dedicated && !p.was && normCpu(cpuTyped[p.name]))];
          return named.length ? Object.fromEntries(named.map(p => [p.name, normCpu(cpuInEffect(p))])) : null;
        })(),
        // ADR-077 amendment 4: the dedicated pools added, resized (null =
        // removed), and only the Dashboards fields that change.
        dedicated: dedTouched ? Object.fromEntries(DEDICATED.filter(k => ded[k] !== undefined).map(k => [k,
          ded[k] === null ? null : { nodes: toInt(ded[k].nodes), memory: ded[k].memory.trim(), disk: ded[k].disk.trim() }])) : null,
        dashboards: dashChanged ? dashboardsPayload(dashEdit) : null,
      });
    } catch (e) { /* the shell toasted it */ }
    finally { setBusy(false); }
  }

  return (
    <div className="view-enter">
      <LockNotice reason={locked} />

      <FormSection title={t.cfg_h_size} desc={t.cfg_d_size} testid="cfg-size"
        actions={<>
          <Btn variant="primary" icon="check" disabled={busy || diskShrink || cpuInvalid || !dirty || !!locked}
            data-testid="edit-save" onClick={() => setConfirm(true)}>{busy ? t.saving : t.save}</Btn>
          {dirty && <Btn variant="outline" disabled={busy} data-testid="edit-discard" onClick={reset}>{t.discard}</Btn>}
          {dirty && <span className="hint">{t.cfg_unsaved}</span>}
        </>}>
        <Field label={t.size} htmlFor="cfg-size">
          <select id="cfg-size" className="select" value={size} onChange={e => pickSize(e.target.value)}>
            {["small", "medium", "large"].map(k => <option key={k} value={k}>{sizeLabel(k, t)} · {fmtQty(sizeMeta(k).mem, lang)} · {fmtQty(sizeMeta(k).disk, lang)}</option>)}
          </select>
        </Field>
        <div style={{ display: "grid", gridTemplateColumns: "repeat(auto-fit, minmax(180px, 1fr))", gap: 14 }}>
          <Field label={t.node_mem} tip={t.node_mem_hint} htmlFor="cfg-mem">
            <input id="cfg-mem" className="input mono" value={mem} onChange={e => setMem(e.target.value)} />
          </Field>
          <Field label={t.disk} hint={t.disk_hint} htmlFor="cfg-disk" error={diskShrink ? t.disk_shrink_err.replace(/\{cur\}/g, d.disk) : ""}>
            <input id="cfg-disk" className={`input mono${diskShrink ? " invalid" : ""}`} value={disk} onChange={e => setDisk(e.target.value)} />
          </Field>
        </div>
        {/* Facts, not disabled inputs: a disabled field says "you could change
            this"; a fact says you cannot, and why. */}
        <FactField label={t.node_count} value={<span data-testid="edit-nodes">{fmt(t.cfg_nodes_fact, d.node_count || preset.nodes)}</span>} />
        <FactField label={t.jvm} value={<span data-testid="edit-heap"><b>{fmtQty(jvmHeap, lang)}</b> <span className="hint" style={{ display: "inline" }}>{t.cfg_heap_fact.replace("{0}", "")}</span></span>} />
      </FormSection>

      <FormSection title={t.cfg_h_pools} desc={t.cfg_d_pools} testid="cfg-pools">
        {rooms && <RoomLine rooms={rooms} lang={lang} />}
        {pools.length === 0 ? <p className="hint">{t.ov_gathering}</p> : (
          <table className="dtable pool-table">
            <thead>
              <tr><th>{t.cfg_pool}</th><th>{t.node_count}</th><th>{t.node_mem}</th><th>{t.disk}</th><th>{t.cpu_label}</th><th>{t.cfg_cpu_limit}</th><th></th></tr>
            </thead>
            <tbody>
              {pools.map(p => (
                <tr key={p.name} data-testid={`pool-row-${p.name}`}>
                  <td>{poolLabel(p.name)}</td>
                  {p.dedicated ? DED_FIELDS.map(f => (
                    <td key={f}>
                      <input className={`input mono${dedErrs[`${p.name}.${f}`] ? " invalid" : ""}`}
                        inputMode={f === "nodes" ? "numeric" : undefined} aria-label={`${poolLabel(p.name)} ${f}`}
                        data-testid={`cfg-pool-${p.name}-${f}`} disabled={!!locked} value={p.edit[f]}
                        onChange={e => setDed({ ...ded, [p.name]: { ...p.edit, [f]: e.target.value } })} />
                    </td>
                  )) : p.name === "dashboards" ? (
                    <>
                      <td>
                        <input className={`input mono${dashErrs["dashboards.replicas"] ? " invalid" : ""}`} inputMode="numeric"
                          aria-label={`Dashboards ${t.dashboards_replicas}`} data-testid="cfg-dashboards-replicas" disabled={!!locked}
                          value={dashEdit.replicas ?? String(dashReplicasRead)}
                          onChange={e => setDashEdit({ ...dashEdit, replicas: e.target.value })} />
                      </td>
                      <td>
                        <input className={`input mono${dashErrs["dashboards.memory"] ? " invalid" : ""}`}
                          aria-label={`Dashboards ${t.node_mem}`} data-testid="cfg-dashboards-memory" disabled={!!locked}
                          value={dashEdit.memory ?? (d.dashboards_memory || "")}
                          onChange={e => setDashEdit({ ...dashEdit, memory: e.target.value })} />
                      </td>
                      <td className="mono">—</td>
                    </>
                  ) : (
                    <>
                      <td className="mono">{p.replicas ?? "—"}</td>
                      <td className="mono">{p.memory ? fmtQty(p.memory, lang) : "—"}</td>
                      <td className="mono">{p.disk ? fmtQty(p.disk, lang) : "—"}</td>
                    </>
                  )}
                  <td>
                    <input className={`input mono${cpuErrs[p.name] || (fit && fit.pool === p.name) ? " invalid" : ""}`} inputMode="decimal"
                      aria-label={`${t.cpu_label} ${poolLabel(p.name)}`} data-testid={`pool-cpu-${p.name}`}
                      disabled={!!locked} value={cpuShown(p)}
                      onChange={e => setCpuTyped({ ...cpuTyped, [p.name]: e.target.value })} />
                  </td>
                  <td className="mono" data-testid={`pool-cpu-limit-${p.name}`}>
                    {sameCpu(cpuInEffect(p), p.cpu) ? p.cpu_limit : cpuLimit(cpuInEffect(p))}
                  </td>
                  <td>
                    {p.dedicated && (
                      <Btn variant="ghost" size="sm" data-testid={`cfg-pool-remove-${p.name}`} disabled={!!locked}
                        onClick={() => setDed({ ...ded, [p.name]: p.was ? null : undefined })}>{t.tier_remove}</Btn>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
        {!locked && DEDICATED.filter(k => !pools.some(p => p.name === k)).map(k => (
          <button key={k} type="button" className="btn-link" data-testid={`cfg-pool-add-${k}`}
            onClick={() => setDed({ ...ded, [k]: openDedicated(defaults, k) })}>
            <Icon name="plus" size={13} /> {fmt(t.cfg_add_pool, poolLabel(k))}
          </button>
        ))}
        {formErrs.map((e, i) => (
          <div key={i} className="hint" style={{ color: "var(--danger-text)", marginTop: 4 }}>{e}</div>
        ))}
        {mastersHint && <p className="hint" data-testid="cfg-masters-hint">{t.cfg_masters_hint}</p>}
        {fitErr && (
          <div className="hint" style={{ color: "var(--danger-text)", marginTop: 4 }} data-testid="fit-err">{fitErr}</div>
        )}
      </FormSection>

      <FormSection title={t.cfg_h_adv} desc={t.cfg_d_adv} testid="cfg-advanced">
        {!showAdv ? (
          <button type="button" className="btn-link" onClick={() => setShowAdv(true)}><Icon name="chevR" size={13} />{t.cfg_show_adv}</button>
        ) : (
          <>
            <Field label={t.extra} hint={t.extra_hint} htmlFor="cfg-extra">
              <textarea id="cfg-extra" className="textarea mono" value={extra} onChange={e => setExtra(e.target.value)}
                placeholder={"indices.query.bool.max_clause_count: 2048"} />
            </Field>
            {!extra.trim() && <button type="button" className="btn-link" onClick={() => setShowAdv(false)}><Icon name="chevD" size={13} />{t.cfg_hide_adv}</button>}
          </>
        )}
      </FormSection>

      <FormSection title={t.cfg_h_ret} desc={t.cfg_d_ret} testid="cfg-retention">
        <RetentionPanel d={d} lang={lang} locked={locked} />
      </FormSection>

      <FormSection title={t.cfg_h_ui} desc={t.cfg_d_ui} testid="cfg-ui">
        <NextUiPanel d={d} lang={lang} onToast={onToast} locked={locked} />
      </FormSection>

      {/* Locked while the deployment is busy: a restart mid-wave would only
          restart the pods the wave just brought back. The lock says why. */}
      <FormSection title={t.cfg_h_ops} desc={t.cfg_d_ops} testid="cfg-ops">
        <Btn variant="outline" icon="restart" data-testid="restart-deployment" disabled={!!locked} onClick={onRestartRequest}>{t.restart_dep}</Btn>
        {locked && <p className="hint" style={{ marginTop: 8 }}>{locked}</p>}
      </FormSection>

      {/* Never locked, by decision (ADR-050 invariant 4): a provision that
          never finishes is exactly when the user most needs to remove it. */}
      <FormSection title={<span style={{ color: "var(--danger-text)" }}>{t.cfg_h_danger}</span>} desc={t.cfg_d_danger} testid="cfg-danger">
        <Btn variant="danger" icon="trash" data-testid="delete-deployment" onClick={onDeleteRequest}>{t.delete_dep}</Btn>
        {locked && <p className="hint" style={{ marginTop: 8 }}>{t.act_delete_ok}</p>}
      </FormSection>

      {/* A save restarts the nodes: state the blast radius before acting. */}
      <Confirm open={confirm} title={t.edit_confirm_h} body={t.edit_confirm_p}
        confirmLabel={t.save} cancelLabel={t.cancel} icon="check" variant="primary" confirmTestid="edit-confirm"
        onCancel={() => setConfirm(false)}
        onConfirm={() => { setConfirm(false); save(); }}>
        {cpuChanged.length > 0 && (
          <p className="hint" data-testid="confirm-restart-pools">
            {t.cfg_cpu_restart.replace("{0}", cpuChanged.map(p => poolLabel(p.name)).join(", "))}
          </p>
        )}
        {removed.length > 0 && (
          <p className="hint" data-testid="confirm-remove-pools">
            {t.cfg_remove_confirm.replace("{0}", removed.map(poolLabel).join(", "))}
          </p>
        )}
      </Confirm>
    </div>
  );
}

/* ============================================================
   Data & integrations
   ============================================================ */
const INTEG_POLL_MS = 15000;

function monogram(id, title) {
  const base = (title || id || "?").replace(/[^A-Za-z0-9 ]/g, " ").trim();
  const parts = base.split(/\s+/);
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase();
  return base.slice(0, 2);
}

function EndpointRow({ t, label, value, href, onCopy }) {
  if (!value) return null;
  return (
    <div className="ep-row">
      <span className="lbl">{label}</span>
      <span className="val">
        <Copyable text={value} t={t} onCopy={onCopy} />
        {href && <a href={href} target="_blank" rel="noreferrer" className="btn-link" style={{ fontSize: 12.5 }}>{t.open}<Icon name="ext" size={12} /></a>}
      </span>
    </div>
  );
}

// The credential the published OTLP endpoints check. Behind a reveal, fetched
// only when asked.
function OtelCredentials({ d, t, user, onToast, locked }) {
  const [creds, setCreds] = useState(null);
  const [show, setShow] = useState(false);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const [confirming, setConfirming] = useState(false);

  async function reveal() {
    if (creds) { setShow(s => !s); return; }
    setBusy(true); setErr("");
    try {
      const c = await API.otelCredentials(d.id);
      if (c && c.password) { setCreds(c); setShow(true); }
      else setErr(t.otel_cred_missing);
    } catch (e) {
      setErr(e.message || t.otel_cred_missing);
    } finally {
      setBusy(false);
    }
  }

  async function reset() {
    setBusy(true); setErr("");
    try {
      const c = await API.resetOtelCredentials(d.id);
      setCreds(c); setShow(true);
      onToast(t.otel_cred_reset_done);
    } catch (e) {
      setErr(e.message || String(e));
    } finally {
      setBusy(false); setConfirming(false);
    }
  }

  return (
    <div style={{ display: "grid", gap: 8 }}>
      <div className="ep-row">
        <span className="lbl">{t.cred_user}</span>
        <span className="val"><Copyable text={(creds && creds.username) || user} t={t} onCopy={onToast} /></span>
      </div>
      <div className="ep-row">
        <span className="lbl">{t.cred_pass}</span>
        <span className="val">
          {creds && show
            ? <Copyable text={creds.password} t={t} onCopy={onToast} />
            : <span className="copyfield"><code>{"•".repeat(12)}</code></span>}
          <Btn variant="outline" size="sm" icon={show ? "eyeOff" : "eye"} disabled={busy} onClick={reveal}>
            {busy ? t.cred_loading : creds ? (show ? t.hide : t.show) : t.cred_reveal}
          </Btn>
          <Btn variant="outline" size="sm" icon="shield" disabled={busy || !!locked} onClick={() => setConfirming(true)}>
            {t.otel_cred_reset}
          </Btn>
        </span>
      </div>
      {err && <div className="field-err">{err}</div>}
      <Confirm open={confirming} icon="shield" title={t.otel_cred_reset_h} body={t.otel_cred_reset_p}
        confirmLabel={t.otel_cred_reset} cancelLabel={t.cancel}
        onCancel={() => setConfirming(false)} onConfirm={reset}>
        <ul style={{ margin: "4px 0 10px 18px", fontSize: 12.5, color: "var(--text-2)", lineHeight: 1.7 }}>
          <li>{t.otel_cred_reset_b1}</li>
          <li>{t.otel_cred_reset_b2}</li>
          <li>{t.otel_cred_reset_b3}</li>
        </ul>
      </Confirm>
    </div>
  );
}

/* --- The OTel observability stack (ADR-053): a compact card with the value
   and the cost; the component list and the addresses open on demand. --- */
function ObservabilityStackPanel({ d, lang, locked, onToggle, onToast }) {
  const t = STR[lang];
  const dashUrl = d.dashboard_url || "";
  const [info, setInfo] = useState(null);
  const [st, setSt] = useState(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const [confirming, setConfirming] = useState(false);
  const [dropData, setDropData] = useState(false);
  const [details, setDetails] = useState(false);
  const installed = !!d.otel_stack;

  useEffect(() => {
    let alive = true;
    API.otelStackInfo().then(i => alive && setInfo(i)).catch(() => {});
    return () => { alive = false; };
  }, []);

  useEffect(() => {
    if (!installed) { setSt(null); return; }
    let alive = true;
    const load = async () => {
      if (document.hidden) return;
      try {
        const s = await API.otelStackStatus(d.id);
        if (alive) setSt(s);
      } catch { /* still starting is not an error worth showing */ }
    };
    load();
    const h = setInterval(load, INTEG_POLL_MS);
    return () => { alive = false; clearInterval(h); };
  }, [d.id, installed]);

  async function act(install, deleteIndices = false) {
    setBusy(true); setErr("");
    try { await onToggle(d.id, install, deleteIndices); }
    catch (e) { setErr(e.message || String(e)); }
    finally { setBusy(false); }
  }

  const cost = info
    ? t.otel_cost
        .replace("{0}", fmtDec(info.cpu_millis / 1000, lang, 1))
        .replace("{1}", fmtDec(info.mem_mib / 1024, lang, 1) + " GiB")
        .replace("{2}", info.disk_gib)
    : "";
  const compLabel = {
    collector: t.otel_comp_collector,
    "data-prepper": t.otel_comp_data_prepper,
    cortex: t.otel_comp_cortex,
    alertmanager: t.otel_comp_alertmanager,
    "os-exporter": t.otel_comp_osexporter,
  };

  return (
    <div className={`card${installed ? " on" : ""}`} data-testid="otel-stack" data-installed={installed ? "true" : "false"} style={{ marginBottom: 18 }}>
      <div className="otel-card">
        <div style={{ minWidth: 0 }}>
          <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
            <b style={{ fontWeight: 600 }}>{t.otel_h}</b>
            <span className={`badge ${installed ? "green" : ""}`}>{installed ? t.otel_installed : t.otel_not_installed}</span>
            {!installed && <span className="badge blue">{t.otel_recommended}</span>}
          </div>
          <div style={{ color: "var(--text-2)", marginTop: 4, fontSize: 13.5 }}>{t.otel_lead}</div>
          {!installed && info && <div className="cost">{t.otel_cost_h}: {cost}</div>}
          {installed && st && (
            <div style={{ display: "flex", flexWrap: "wrap", gap: 6, marginTop: 8 }}>
              {(st.components || []).map(c => (
                <span key={c.name} className={`badge ${c.ready >= 1 ? "green" : ""}`}>
                  <Icon name={c.ready >= 1 ? "check" : "clock"} size={11} />{(compLabel[c.name] || c.name).split(" — ")[0]}
                </span>
              ))}
              <span className={`badge ${st.span_docs > 0 ? "green" : ""}`}>
                {st.span_docs > 0 ? `${fmtInt(st.span_docs, lang)} ${t.otel_spans}` : t.integ_waiting}
              </span>
            </div>
          )}
        </div>
        <div className="acts">
          <Btn variant="outline" size="sm" icon={details ? "chevD" : "chevR"} onClick={() => setDetails(x => !x)} data-testid="otel-details">
            {details ? t.otel_hide_details : t.otel_details}
          </Btn>
          {installed ? (
            <Btn variant="danger" size="sm" icon="trash" disabled={busy || !!locked} onClick={() => setConfirming(true)} data-testid="otel-uninstall">
              {t.otel_uninstall}
            </Btn>
          ) : (
            <Btn variant="primary" size="sm" icon="plus" disabled={busy || !!locked} onClick={() => act(true)} data-testid="otel-install">
              {busy ? t.otel_installing : t.otel_install}
            </Btn>
          )}
        </div>
      </div>

      {err && <div className="field-err" style={{ padding: "0 16px 12px" }}>{err}</div>}

      {details && (
        <div style={{ borderTop: "1px solid var(--border)", padding: "14px 16px", display: "grid", gap: 18 }}>
          {!installed && (
            <>
              <div>
                <div className="section-title">{t.otel_adds}</div>
                <ul style={{ margin: 0, paddingLeft: 18, fontSize: 13, color: "var(--text-2)", display: "grid", gap: 3 }}>
                  <li>{t.otel_add_traces}</li><li>{t.otel_add_agents}</li><li>{t.otel_add_metrics}</li><li>{t.otel_add_alerts}</li>
                </ul>
              </div>
              {info && (
                <div>
                  <div className="section-title">{t.otel_comp_h}</div>
                  <ul style={{ margin: 0, paddingLeft: 18, fontSize: 12.5, color: "var(--text-3)", display: "grid", gap: 3 }}>
                    {info.components.map(c => (
                      <li key={c.key}>{compLabel[c.key] || c.key} <span className="mono" style={{ fontSize: 11.5 }}>{c.image}</span></li>
                    ))}
                  </ul>
                </div>
              )}
            </>
          )}
          {installed && st && (
            <>
              <div>
                <div className="section-title">{t.otel_send_h}</div>
                <p className="hint" style={{ marginBottom: 10 }}>{t.otel_send_p}</p>
                <div style={{ display: "grid", gap: 8 }}>
                  <EndpointRow t={t} label={t.otel_ep_otlp_logs} value={st.otlp_logs_url} onCopy={onToast} />
                  <EndpointRow t={t} label={t.otel_ep_otlp_metrics} value={st.otlp_metrics_url} onCopy={onToast} />
                  <EndpointRow t={t} label={t.otel_ep_otlp_http} value={st.otlp_traces_url} onCopy={onToast} />
                </div>
                <p className="hint" style={{ marginTop: 8 }}>{t.otel_send_how}</p>
              </div>
              <div>
                <div className="section-title">{t.otel_cred_h}</div>
                <p className="hint" style={{ marginBottom: 10 }}>{t.otel_cred_p}</p>
                <OtelCredentials d={d} t={t} user={st.otlp_user} onToast={onToast} locked={locked} />
              </div>
              <div>
                <div className="section-title">{t.otel_screens_h}</div>
                <p className="hint" style={{ marginBottom: 10 }}>{t.otel_screens_p}</p>
                {dashUrl && st.workspace_path && (
                  <EndpointRow t={t} label={t.otel_ep_workspace} value={dashUrl + st.workspace_path} href={dashUrl + st.workspace_path} onCopy={onToast} />
                )}
                <ul style={{ margin: "10px 0 0 18px", fontSize: 12.5, color: "var(--text-2)", lineHeight: 1.7 }}>
                  <li>{t.otel_screen_traces}</li><li>{t.otel_screen_agent}</li><li>{t.otel_screen_metrics}</li>
                  <li>{t.otel_screen_alerts}</li><li>{t.otel_screen_boards}</li>
                </ul>
              </div>
            </>
          )}
        </div>
      )}

      <Confirm open={confirming} title={t.otel_uninstall_h} body={t.otel_uninstall_p}
        confirmLabel={t.otel_uninstall} cancelLabel={t.cancel}
        requireText={d.id} requireLabel={fmt(t.otel_uninstall_type, d.id)}
        onCancel={() => { setConfirming(false); setDropData(false); }}
        onConfirm={() => { setConfirming(false); act(false, dropData); setDropData(false); }}>
        <label className="check-row" style={{ alignItems: "flex-start", margin: "4px 0 12px", color: "var(--text-2)" }}>
          <input type="checkbox" checked={dropData} style={{ marginTop: 3 }} onChange={e => setDropData(e.target.checked)} />
          <span>
            {t.otel_uninstall_drop}
            <span style={{ display: "block", color: dropData ? "var(--danger-text)" : "var(--text-3)", fontSize: 12, marginTop: 3 }}>
              {dropData ? t.otel_uninstall_drop_on : t.otel_uninstall_drop_off}
            </span>
          </span>
        </label>
      </Confirm>
    </div>
  );
}

function loc(map, lang, alt) {
  if (!map) return alt;
  return map[lang] || map.en || Object.values(map)[0] || alt;
}

function fmtAge(sec, t) {
  if (sec == null) return "—";
  if (sec < 5) return t.integ_age_now;
  if (sec < 90) return t.integ_age_s.replace("{n}", String(sec));
  if (sec < 5400) return t.integ_age_m.replace("{n}", String(Math.round(sec / 60)));
  return t.integ_age_h.replace("{n}", String(Math.round(sec / 3600)));
}

// The runtime catalog (ADR-039 / ADR-047, #76). Installed first, then the
// catalog in a grid with search and categories. The degraded-registry states
// are RENDERED, not hidden.
function DataTab({ d, lang, onToggleStack, onToast, locked, onTab, intent }) {
  const t = STR[lang];
  const [view, setView] = useState(null);
  // The deployment's Mesh policies and which integrations each activates
  // (ADR-072 §6, ADR-073): an integration is added to a POLICY — the cluster
  // being the implicit one — so the tab shows, per integration, every target
  // it is collected on. No Mesh (or no permission) leaves this null and only
  // the cluster target exists.
  const [mesh, setMesh] = useState(null);
  const [meshTick, setMeshTick] = useState(0);
  useEffect(() => {
    let alive = true;
    API.meshOverview(d.id)
      .then(o => { if (alive) setMesh(o); })
      .catch(() => { if (alive) setMesh(null); });
    return () => { alive = false; };
  }, [d.id, meshTick]);
  const policies = (mesh && mesh.policies) || [];
  const hostPolicies = {};
  policies.forEach(p => (p.integrations || []).forEach(i => { (hostPolicies[i] = hostPolicies[i] || []).push(p.id); }));
  const agentsByPolicy = {};
  ((mesh && mesh.agents) || []).forEach(a => { if (a.policy_id && a.status !== "unenrolled") agentsByPolicy[a.policy_id] = (agentsByPolicy[a.policy_id] || 0) + 1; });

  // The onboarding dialog (ADR-073): { item, target?, initial? }. `intent`
  // is the one-shot `?integration=&policy=` the Mesh tab sends; it opens the
  // dialog once the catalog has loaded.
  const [dialog, setDialog] = useState(null);
  const [pendingPolicy, setPendingPolicy] = useState(intent && intent.policy ? intent.policy : null);
  const [loadErr, setLoadErr] = useState("");
  const [busy, setBusy] = useState({});
  const [itemErr, setItemErr] = useState({});

  const reload = useCallback(async () => {
    try {
      const v = await API.catalog(d.id);
      setView(v);
      setLoadErr("");
    } catch (e) {
      setLoadErr(e.message);
    }
  }, [d.id]);

  useEffect(() => { reload(); }, [reload]);

  const items = view ? view.integrations || [] : [];
  const monitors = d.monitors || [];
  const onCluster = (it) => it.installed_version != null || monitors.includes(it.id);
  // Active anywhere: the cluster or any policy of this deployment.
  const isInstalled = (it) => onCluster(it) || !!hostPolicies[it.id];

  useEffect(() => {
    if (!intent || !intent.integration || !items.length) return;
    const it = items.find(x => x.id === intent.integration);
    if (it) setDialog({ item: it, target: intent.policy || null });
    // Consumed once, like `?upgrade=1`.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [intent && intent.integration, items.length]);

  const openAdd = (it, target) => setDialog({ item: it, target: target || pendingPolicy || null });
  const openEdit = async (it, target) => {
    try {
      let initial = null;
      if (target === CLUSTER_TARGET) initial = it.installed_inputs || null;
      else {
        const doc = await API.meshPolicy(d.id, target);
        const act = ((doc.body || {}).activations || []).find(a => a.package_id === it.id);
        initial = act ? { inputs: act.inputs || {} } : null;
      }
      setDialog({ item: it, fixed: target, initial });
    } catch (e) { onToast(e.message); }
  };
  async function removeFrom(it, target) {
    setBusy(b => ({ ...b, [it.id]: "remove" }));
    setItemErr(e => ({ ...e, [it.id]: "" }));
    try {
      await API.removeIntegration(d.id, it.id, target);
      onToast(t.integ_removed_toast.replace("{target}", target === CLUSTER_TARGET ? t.integ_target_cluster : target));
      await reload(); setMeshTick(x => x + 1);
    } catch (e) {
      setItemErr(er => ({ ...er, [it.id]: e.status === 404 ? t.integ_dep_gone : e.message }));
    } finally {
      setBusy(b => ({ ...b, [it.id]: null }));
    }
  }

  // An update keeps the recorded inputs: the cluster target re-installed at
  // the catalog's version.
  async function act(id, kind, version) {
    setBusy(b => ({ ...b, [id]: kind }));
    setItemErr(e => ({ ...e, [id]: "" }));
    try {
      if (kind === "uninstall") await API.catalogUninstall(d.id, id);
      else await API.catalogInstall(d.id, id, version);
      onToast(kind === "uninstall" ? t.integ_uninstalled_toast : t.integ_installed_toast);
      await reload();
    } catch (e) {
      setItemErr(er => ({ ...er, [id]: e.status === 404 ? t.integ_dep_gone : e.message }));
    } finally {
      setBusy(b => ({ ...b, [id]: null }));
    }
  }

  if (loadErr) {
    return (
      <div className="view-enter" data-testid="integrations-tab">
        <p className="lead" style={{ marginBottom: 16 }}>{t.integ_lead}</p>
        <Banner tone="danger" title={t.integ_load_err} testid="catalog-error"
          action={<Btn variant="outline" size="sm" icon="clock" onClick={reload}>{t.integ_retry}</Btn>}>
          <span className="mono">{loadErr}</span>
        </Banner>
      </div>
    );
  }
  if (!view) {
    return (
      <div className="view-enter" data-testid="integrations-tab">
        <p className="lead" style={{ marginBottom: 16 }}>{t.integ_lead}</p>
        <p className="hint" data-testid="catalog-loading">{t.integ_loading}</p>
      </div>
    );
  }

  const age = fmtAge(view.age_seconds, t);
  const dashUrl = d.dashboard_url;
  const installedItems = items.filter(isInstalled);

  return (
    <div className="view-enter" data-testid="integrations-tab">
      <LockNotice reason={locked} />
      <p className="lead" style={{ marginBottom: 18 }}>{t.integ_lead}</p>
      {pendingPolicy && pendingPolicy !== CLUSTER_TARGET && (
        <Banner tone="info" testid="integ-adding-to" style={{ marginBottom: 14 }}
          action={<Btn variant="ghost" size="sm" onClick={() => setPendingPolicy(null)}>{t.close}</Btn>}>
          {t.integ_adding_to.replace("{policy}", pendingPolicy)}
        </Banner>
      )}
      <AddIntegrationDialog open={!!dialog} onClose={() => setDialog(null)} lang={lang} d={d}
        item={dialog && dialog.item} policies={policies} meshReady={!!mesh}
        fixedTarget={dialog && dialog.fixed} initialTarget={dialog && dialog.target} initial={dialog && dialog.initial}
        agentsByPolicy={agentsByPolicy} onToast={onToast}
        onDone={() => { setPendingPolicy(null); reload(); setMeshTick(x => x + 1); }} />

      {/* The second collection option (ADR-053) */}
      <ObservabilityStackPanel d={d} lang={lang} locked={locked} onToggle={onToggleStack} onToast={onToast} />

      {/* The catalogue is the registry's (ADR-074): the section below. What
          stays of the cluster's 1.x catalogue is what is INSTALLED on this
          cluster — shown only so it can still be configured or removed; no
          new 1.x integration is offered (the user's call, 2026-11-12). */}
      {installedItems.length > 0 && (
        <>
          <div className="section-title" style={{ justifyContent: "space-between" }}>
            <span>{t.integ_cluster_h} <span className="tab-count">{installedItems.length}</span></span>
          </div>
          {view.source !== "registry" && view.source === "cache" && (
            <Banner tone="warn" testid="catalog-degraded" title={t.integ_stale_h} className="catalog-degraded">
              <span data-source={view.source}>{t.integ_stale_p.replace("{age}", age)}</span>
              {view.error && <pre data-testid="catalog-error-reason">{view.error}</pre>}
            </Banner>
          )}
          <div className="integ-grid" data-testid="integ-cluster" style={{ marginBottom: 22 }}>
                {installedItems.map(it => {
                  const working = busy[it.id];
                  const err = itemErr[it.id];
                  const on = isInstalled(it);
                  const state = !on ? "available" : (it.update_available && onCluster(it) ? "update" : "installed");
                  const title = loc(it.title, lang, it.id);
                  return (
                    <div className={`card integ-card${on ? " on" : ""}`} key={it.id} data-testid={`integration-${it.id}`} data-state={state}>
                      <div className="top">
                        <span className={`integ-mono${on ? " on" : ""}`}>{monogram(it.id, title)}</span>
                        <b title={title}>{title}</b>
                      </div>
                      <div className="d">{loc(it.summary, lang, "")}</div>
                      {!it.compatible && (
                        <p className="hint" style={{ color: "var(--warn-text)" }} data-testid={`incompatible-${it.id}`}>
                          {t.integ_incompatible.replace("{v}", it.min_core_version || "?")}
                        </p>
                      )}
                      {err && <div className="field-err" data-testid={`error-${it.id}`}>{err}</div>}
                      <div className="ft">
                        {!on ? (
                          <Btn variant="outline" size="sm" icon="plus" disabled={!!working || !!locked || !it.compatible}
                            data-testid={`install-${it.id}`} onClick={() => openAdd(it, null)}>
                            {t.integ_add}
                          </Btn>
                        ) : (
                          <>
                            <span className="badge green" data-testid={`installed-${it.id}`}>
                              <Icon name="check" size={11} />{t.integ_installed_badge}
                            </span>
                            {state === "update" && (
                              <Btn variant="primary" size="sm" icon="arrowUp" disabled={!!working || !!locked}
                                data-testid={`update-${it.id}`} onClick={() => act(it.id, "install", it.version)}>
                                {working === "install" ? t.integ_installing : t.integ_update}
                              </Btn>
                            )}
                            <Menu label={t.more_actions} testid={`integ-menu-${it.id}`} items={[
                              ...(onCluster(it) ? [
                                { label: t.integ_edit_target.replace("{target}", t.integ_target_cluster), icon: "sliders", disabled: !!working || !!locked,
                                  testid: `edit-${it.id}-${CLUSTER_TARGET}`, onClick: () => openEdit(it, CLUSTER_TARGET) },
                                { label: t.integ_remove_target.replace("{target}", t.integ_target_cluster), icon: "trash", danger: true, disabled: !!working || !!locked,
                                  testid: `uninstall-${it.id}`, onClick: () => removeFrom(it, CLUSTER_TARGET) },
                              ] : []),
                              ...(hostPolicies[it.id] ? [
                                { sep: true },
                                { label: t.integ_policies_link.replace("{n}", hostPolicies[it.id].length), icon: "layers",
                                  testid: `integ-policies-${it.id}`, onClick: () => onTab("mesh", "policies") },
                              ] : []),
                              ...(dashUrl ? [{ sep: true }, { label: t.open_dashboard, icon: "ext", testid: `dash-${it.id}`, onClick: () => window.open(`${dashUrl}/app/dashboards`, "_blank", "noopener") }] : []),
                            ]} />
                          </>
                        )}
                        {it.builtin && <span className="badge">{t.integ_builtin}</span>}
                        {state === "update" && <span className="badge yellow" data-testid={`update-badge-${it.id}`}>{t.integ_update_badge} · {it.version}</span>}
                        <span className="badge mono" title={`${t.integ_version} ${it.version}`}>{on && it.installed_version ? it.installed_version : it.version}</span>
                      </div>
                    </div>
                  );
                })}
          </div>
        </>
      )}

      {/* Agent collection from Spec 2.0 packages (ADR-074): the Mesh path.
          The catalogue above stays the cluster's (1.x) until registry F6. */}
      <AgentCatalogue d={d} lang={lang} mesh={mesh} locked={locked} onToast={onToast}
        onChanged={() => setMeshTick(x => x + 1)} />
    </div>
  );
}

/* ============================================================
   Access
   ============================================================ */
// The per-deployment OpenSearch admin credentials. The password is fetched
// ONLY on an explicit reveal click — never eagerly into the page.
function CredentialsPanel({ d, lang, onToast, onReset, locked }) {
  const t = STR[lang];
  const [creds, setCreds] = useState(null);
  const [show, setShow] = useState(false);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const [resetting, setResetting] = useState(false);
  const [fresh, setFresh] = useState(null);

  async function doReset() {
    setResetting(true);
    try {
      const c = await onReset(d.id);
      if (c && c.password) { setCreds(c); setShow(true); setFresh(c); }
    } catch { /* the handler already toasted the reason */ }
    finally { setResetting(false); setConfirming(false); }
  }

  async function reveal() {
    if (creds) { setShow(s => !s); return; }
    setBusy(true);
    setErr(false);
    try {
      const c = await API.dashboardCredentials(d.id);
      if (c && c.username) { setCreds(c); setShow(true); }
      else setErr(true);
    } catch {
      setErr(true);
    } finally {
      setBusy(false);
    }
  }

  async function copyFresh() {
    const ok = await copyText(fresh.password);
    onToast(ok ? t.copied : t.copy_failed, ok);
    if (ok) setFresh(null);
  }

  const label = busy ? t.cred_loading : creds ? (show ? t.hide : t.show) : t.cred_reveal;

  return (
    <div className="card pad" style={{ marginBottom: 16 }} data-testid="cluster-credentials">
      <h3 className="section-title"><Icon name="shield" size={14} /> {t.cred_h}</h3>
      <p className="hint" style={{ marginBottom: 12 }}>{t.cred_desc}</p>

      <div style={{ display: "grid", gap: 8 }}>
        <div className="ep-row">
          <span className="lbl">{t.cred_user}</span>
          <span className="val">
            {creds ? <Copyable text={creds.username} t={t} onCopy={onToast} /> : <span className="hint">{t.cred_user_hidden}</span>}
          </span>
        </div>
        <div className="ep-row">
          <span className="lbl">{t.cred_pass}</span>
          <span className="val">
            {creds && show
              ? <Copyable text={creds.password} t={t} onCopy={onToast} />
              : <span className="copyfield"><code>{"•".repeat(12)}</code></span>}
            <Btn variant="outline" size="sm" icon={show ? "eyeOff" : "eye"} disabled={busy} onClick={reveal}
              data-testid="reveal-credentials">{label}</Btn>
          </span>
        </div>
      </div>
      {err && <p className="field-err">{t.cred_error}</p>}

      <div className="hr" style={{ margin: "16px 0 12px" }} />
      <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 4 }}>{t.sec_reset_h}</div>
      <p className="hint" style={{ marginBottom: 10 }}>{t.sec_reset_desc}</p>
      <Btn variant="danger" icon="shield" data-testid="reset-pass"
        disabled={resetting || !!locked} onClick={() => setConfirming(true)}>
        {resetting ? t.sec_reset_running : t.reset_pass}
      </Btn>

      <Confirm open={confirming} icon="shield" title={t.sec_reset_confirm_h} body={t.sec_reset_confirm_p}
        confirmLabel={t.reset_pass} cancelLabel={t.cancel}
        onConfirm={doReset} onCancel={() => setConfirming(false)} />

      <Confirm open={!!fresh} icon="shield" variant="primary" title={t.sec_new_pass_h} body={t.sec_new_pass_p}
        confirmLabel={t.copy} cancelLabel={t.close}
        onConfirm={copyFresh} onCancel={() => setFresh(null)}>
        <div style={{ margin: "10px 0" }}>
          <Copyable text={fresh ? fresh.password : ""} t={t} onCopy={onToast} />
        </div>
      </Confirm>
    </div>
  );
}

// Optional network restriction on this deployment's PUBLIC routes.
function IpAllowListPanel({ d, lang, onToast, locked }) {
  const t = STR[lang];
  const [text, setText] = useState((d.ip_allow_list || []).join("\n"));
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const saved = (d.ip_allow_list || []).join("\n");
  const dirty = text.trim() !== saved.trim();

  async function save() {
    setBusy(true); setErr("");
    try {
      const cidrs = text.split(/[\s,]+/).map(x => x.trim()).filter(Boolean);
      await API.setIpAllowList(d.id, cidrs);
      onToast(cidrs.length ? t.ipallow_saved : t.ipallow_cleared);
    } catch (e) {
      setErr(e.message || String(e));
    } finally {
      setBusy(false);
    }
  }

  const open = (d.ip_allow_list || []).length === 0;
  return (
    <div className="card pad" style={{ marginBottom: 16 }}>
      <h3 className="section-title"><Icon name="globe" size={14} /> {t.ipallow_h}</h3>
      <div style={{ display: "flex", alignItems: "center", gap: 10, flexWrap: "wrap", marginBottom: 10 }}>
        <span className={`badge ${open ? "" : "green"}`}>{open ? t.ipallow_state_open : fmt(t.ipallow_state_limited, (d.ip_allow_list || []).length)}</span>
        <span className="hint">{t.ipallow_desc}</span>
      </div>
      <Field label={t.ipallow_field} hint={t.ipallow_hint} htmlFor="ip-allow">
        <textarea id="ip-allow" className="textarea mono" rows={4} value={text} spellCheck={false}
          placeholder={"203.0.113.0/24\n198.51.100.7"}
          onChange={e => setText(e.target.value)} />
      </Field>
      <Btn variant="primary" icon="check" disabled={busy || !dirty || !!locked} onClick={save}>
        {busy ? t.saving : t.save}
      </Btn>
      {err && <div className="field-err">{err}</div>}
    </div>
  );
}

// Who can get in and from where — one tab. Credentials and the network rule
// are short; the SSO form is long and sits last with its own heading.
function AccessTab({ d, lang, onReset, onToast, locked }) {
  const t = STR[lang];
  return (
    <div className="view-enter" style={{ maxWidth: 820 }}>
      <CredentialsPanel d={d} lang={lang} onToast={onToast} onReset={onReset} locked={locked} />
      <IpAllowListPanel d={d} lang={lang} onToast={onToast} locked={locked} />
      <div className="card pad" data-testid="sso-panel">
        <h3 className="section-title"><Icon name="user" size={14} /> {t.access_h_sso}</h3>
        <AuthProviderTab d={d} lang={lang} onToast={onToast} locked={locked} />
      </div>
    </div>
  );
}

/* ============================================================
   Activity
   ============================================================ */
function ActivityTab({ d, lang, onToast }) {
  const t = STR[lang];
  const a = d.activity || { kind: "idle" };
  return (
    <div className="view-enter">
      <p className="lead" style={{ marginBottom: 16 }}>{t.act_tab_lead}</p>
      {a.kind === "idle" && <Banner tone="ok" icon="check" testid="activity-idle">{t.ov_no_activity}</Banner>}
      <ActivityPanel d={d} lang={lang} />
      <UpgradeFailure u={d.upgrade} lang={lang} />
      <div className="card pad">
        <h3 className="section-title">{t.act_log_h}</h3>
        <p className="hint" style={{ marginBottom: 6 }}>{t.act_log_p}</p>
        <ActivityDetails id={d.id} lang={lang} defaultOpen />
      </div>
    </div>
  );
}

/* ============================================================
   The view
   ============================================================ */
function DeploymentView({ d, lang, hostNodes = [], tab, sub, integration, policy, onTab, onToggleStack, onSaveEdit, onResetPass, onToast, onDelete, openUpgrade }) {
  const t = STR[lang];
  const [confirm, setConfirm] = useState(false);
  const [restartOpen, setRestartOpen] = useState(false);
  const [restarting, setRestarting] = useState(false);
  // Computed once from the server's verdict (ADR-050 invariant 3).
  const locked = lockReason(d, t);
  // The stamp goes on the CR and the operator does the rest; the header badge
  // and the Activity tab show the wave from the next SSE tick.
  const restart = async () => {
    setRestartOpen(false);
    setRestarting(true);
    try {
      await API.restartCluster(d.id);
      onToast(t.restart_started);
    } catch (e) {
      onToast(fmt(t.restart_fail, e.message || String(e)), false);
    } finally {
      setRestarting(false);
    }
  };
  const act = d.activity || { kind: "idle" };
  const busy = act.kind !== "idle";
  const tabs = [
    { key: "overview", label: t.tab_overview },
    { key: "data", label: t.tab_data, count: (d.monitors || []).length + (d.otel_stack ? 1 : 0) || null },
    { key: "backup", label: t.tab_snapshot },
    { key: "access", label: t.tab_access },
    { key: "config", label: t.tab_config },
    { key: "activity", label: t.tab_activity },
    // The deployment's fleet (ADR-072): its policies, its agents.
    { key: "mesh", label: t.tab_mesh },
  ];
  const snap = d.snapshot || { configured: false };
  const sizeMetaStr = fmt(t.dep_size_meta, sizeLabel(d.size, t), d.node_count || 3, fmtQty(d.mem, lang));

  return (
    <div className="view-enter">
      <PageHeader title={d.id} mono
        pill={<StatusPill health={d.health} t={t} testid="dep-status"
          busy={busy ? `${t[`act_badge_${act.kind}`] || t.upg_state_upgrading} · ${act.percent}%` : null} />}
        meta={<>
          <span>{t[`p_${d.purpose === "observability" ? "obs" : d.purpose === "security" ? "sec" : "search"}_t`]}</span>
          <span className="sep">·</span>
          {d.version && <><span>OpenSearch <span className="mono">{d.version}</span></span><span className="sep">·</span></>}
          <span>{sizeMetaStr}</span>
          <span className="sep">·</span>
          <span className={`badge ${snap.configured && snap.policy_state !== "ERROR" ? "green" : ""}`} data-testid="backup-chip">
            <Icon name="db" size={11} />
            {!snap.configured ? t.snap_chip_off
              : snap.policy_state === "ERROR" ? t.snap_chip_err
                : snap.policy_state === "PENDING" ? t.snap_chip_pending
                  : `${t.snap_chip_on}${snap.schedule ? ` ${snap.schedule}` : ""}`}
          </span>
          {d.created_at && <><span className="sep">·</span><span>{fmt(t.dep_created_ago, relAge(d.created_at, t))}</span></>}
        </>}
        actions={<>
          <UpgradeControl d={d} lang={lang} onToast={onToast} openUpgrade={openUpgrade} />
          {d.dashboard_url && (
            <a className="btn btn-primary" href={d.dashboard_url} target="_blank" rel="noreferrer" data-testid="open-dashboards">
              {t.dep_open_dash}<Icon name="ext" size={14} />
            </a>
          )}
          <Menu label={t.more_actions} testid="dep-menu" items={[
            { label: t.tab_config, icon: "sliders", onClick: () => onTab("config") },
            { label: t.tab_snapshot, icon: "db", onClick: () => onTab("backup") },
            { label: t.restart_dep, icon: "restart", testid: "menu-restart", disabled: !!locked || restarting,
              title: locked || undefined, onClick: () => setRestartOpen(true) },
            { sep: true },
            { label: t.delete_dep, icon: "trash", danger: true, testid: "menu-delete", onClick: () => setConfirm(true) },
          ]} />
        </>} />

      {/* The deployment's standing alerts: popups in the corner, on every
          tab (#26, #47), each mutable. */}
      <SingleCopyBanner d={d} lang={lang} hostNodes={hostNodes} onTab={onTab} />
      <ProvisioningBanner d={d} lang={lang} onToast={onToast} />

      <Tabs items={tabs} value={tab} onChange={onTab} label={t.dep_tabs_label} testidPrefix="dep-tab" />

      {tab === "overview" && <OverviewTab d={d} lang={lang} onToast={onToast} hostNodes={hostNodes} onTab={onTab} />}
      {tab === "data" && <DataTab d={d} lang={lang} onToggleStack={onToggleStack} onToast={onToast} locked={locked} onTab={onTab}
        intent={integration || policy ? { integration, policy } : null} />}
      {tab === "mesh" && <MeshTab d={d} lang={lang} sub={sub} onSub={(s, extra) => onTab("mesh", s, extra)} onToast={onToast}
        initialPolicy={policy || null} />}
      {tab === "backup" && <SnapshotTab d={d} lang={lang} onToast={onToast} locked={locked} />}
      {tab === "access" && <AccessTab d={d} lang={lang} onReset={onResetPass} onToast={onToast} locked={locked} />}
      {tab === "config" && <ConfigTab d={d} lang={lang} onSave={onSaveEdit} onToast={onToast} locked={locked} onDeleteRequest={() => setConfirm(true)}
        onRestartRequest={() => setRestartOpen(true)} />}
      {tab === "activity" && <ActivityTab d={d} lang={lang} onToast={onToast} />}

      {/* State the blast radius before acting: a single node means downtime. */}
      <Confirm open={restartOpen} title={t.restart_dep} body={t.restart_confirm_p}
        confirmLabel={t.restart_yes} cancelLabel={t.cancel} icon="restart" variant="primary"
        confirmTestid="restart-confirm" cancelTestid="restart-cancel"
        onCancel={() => setRestartOpen(false)} onConfirm={restart}>
        {(d.node_count || 0) <= 1 && (
          <p className="hint" style={{ margin: "0 0 10px", color: "var(--warn-text)" }} data-testid="restart-single-node">
            {t.restart_single_node}
          </p>
        )}
      </Confirm>

      {/* Type-to-confirm: naming the target is what separates "yes, this one"
          from "yes, whatever was open". The dialog also says what the person
          would be giving up: the backup state decides how bad this is. */}
      <Confirm open={confirm} title={t.delete_dep} body={t.delete_confirm}
        confirmLabel={t.delete} cancelLabel={t.cancel}
        requireText={d.id} requireLabel={fmt(t.delete_type_name, d.id)}
        confirmTestid="delete-confirm" cancelTestid="delete-cancel"
        onCancel={() => setConfirm(false)}
        onConfirm={() => { setConfirm(false); onDelete(d.id); }}>
        <p className="hint" style={{ margin: "0 0 10px", color: snap.configured ? undefined : "var(--warn-text)" }}>
          {snap.configured ? (snap.schedule ? fmt(t.single_copy_bak_sched, snap.schedule) : t.snap_state_ok) : t.del_no_backup}
        </p>
      </Confirm>
    </div>
  );
}

export { DeploymentView, healthTone };
