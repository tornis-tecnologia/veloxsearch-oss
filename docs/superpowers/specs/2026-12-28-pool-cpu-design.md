# CPU per pool, at create and after — design

Status: draft for approval · 2026-12-28 · builds on ADR-077 (+ amendments 1, 2)

## Intent

The operator cannot set how much CPU a deployment's pods get. Today CPU is a
consequence: hot-only deployments take it from the size preset, tiered ones
derive it from memory (typed CPU only in a tier card's *Custom* mode), the
dedicated masters derive it, Dashboards is a constant, and the Config tab of a
live deployment has no CPU at all. The user wants the console to keep
**suggesting** a value but leave the field **always open**, for every pool, both
in the create wizard and on a deployment that already exists.

Success: on any pool, at create or on a live deployment, the person sees the
CPU the pool will get, changes it, saves, and the pods run with that CPU.

## Decisions (the user's)

- One field per pool: the CPU **request**, in vCPU (`1`, `1.5`, `500m`). The
  **limit is always 2 × the request** — the rule the tiers already use. Not two
  fields, not request = limit.
- The field is pre-filled with the suggestion and always editable — not hidden
  behind *Custom*.
- Both places: the create wizard and the Config tab (post-deploy).

## Approaches considered

1. **One field, limit 2×** — *chosen.* Keeps the rule already shipped
   (`tiers::cpu_for` / `cpu_from_request`), one input per pool, the limit shown
   as a fact.
2. Two fields (request + limit) — full control, twice the inputs, and invalid
   pairs (limit < request) to refuse.
3. One field, request = limit (Guaranteed CPU like memory) — predictable, but
   pods lose today's burst headroom and the cluster packs fewer pods.

## Goals

- **Create wizard.** A CPU field on every pool the wizard creates: hot (preset
  *and* Custom, tiered *and* hot-only), warm, cold, the dedicated masters (when
  the deployment gets them), and Dashboards. The placeholder/initial value is
  the suggestion; the card's total line keeps showing "up to N vCPU" from the
  value in effect.
- **Config tab.** A *Resources per pool* table listing every pool of the live
  deployment plus Dashboards: pool, nodes, memory, disk (facts), **CPU (editable)**,
  limit (fact, 2× of what is typed, or as read when untouched). It saves with the
  existing *Save* button and confirm dialog, in the same apply as the hot
  memory/disk edit.
- **Suggestion rules** (what the field starts with):
  - hot with a size preset: the preset's CPU (`k8s::sizing`: small 500m,
    medium/large 1) — so an untouched preset create renders byte-identical;
  - hot Custom, warm, cold, masters: `tiers::cpu_for(kind, memory)` (1 vCPU per
    4/8/16/4 GB, floor 500m);
  - Dashboards: 250m (limit 500m, today's limit);
  - on the Config tab: the CPU the pool runs with now, read off the CR.
- **Floors.** OpenSearch pools: 500m (`MIN_CPU_MILLIS`, existing). Dashboards:
  100m.
- **Ceiling.** A request larger than the allocatable CPU of the biggest
  schedulable server (`capacity::cluster_servers` / node capacity) is refused,
  at create and on save: such a pod never schedules and the rolling restart
  would stall with a node down.
- **One write path.** The CPU travels in the same `create_cluster` apply as
  everything else (ADR-077: `nodePools` is atomic, a save restates every pool).
  A save changes the CPU only of pools the request names; every other pool —
  and Dashboards — keeps the CPU **as read off the CR**.
- Changing a pool's CPU on a live deployment is a pod-template change: the
  operator rolls that pool's nodes one at a time, exactly as a hot memory edit
  does today. The save stays gated on the deployment being settled (ADR-050 —
  the tab is already locked otherwise). The confirm dialog names the pools that
  will restart.
- Zones (amendment 2) are untouched: CPU is per pod, a zone count does not change it.

## Non-goals

- Resizing memory, disk or node count of warm, cold or masters on a live
  deployment — that is #293. Only CPU becomes editable there; hot keeps its
  current memory/disk fields.
- ML / coordinating pools (#292) — when they land they get the same field.
- Changing the 2× rule or the floors of existing tiers.

## Anti-goals

- A save that touches nothing must not restart anything: untouched pools keep
  the exact CPU strings they were read with (`"1"` stays `"1"`, not `"1000m"`).
- A legacy deployment's manifest must not change just because this shipped:
  Dashboards' `200m/500m` on existing CRs is carried, not rewritten to the new
  250m default.
- No `&str` escape hatch into the K8s layer; the handler goes through
  `scope.require` as every save does.

## Shape (decided)

- **API.** `ClusterReq` gains `cpu: Option<BTreeMap<String, String>>`, keyed by
  pool component name (`nodes` = hot, `warm`, `cold`, `masters`) plus
  `dashboards`; the value is the request. Unknown keys and keys naming a pool
  the deployment does not have are a 400. Used by both create and save.
- **Read side.** The deployment DTO gains `pools: [{ name, replicas, memory,
  disk, cpu, cpu_limit }]` from `Topology::from_cr`, plus Dashboards' CPU, so
  the Config table needs no second call.
- **Pure side.** Validation and the "carry as read unless named" rule live in
  pure code (`tiers` / `topology`), unit-tested; `k8s.rs` only applies.
- **Two PRs**, stacked on #307: (1) create wizard + API map; (2) Config tab +
  DTO `pools` + save carry. Each with its English issue under #288.

## Calls made while writing this up (mine, open to correction)

- **Hot CPU on save when the person did not type one.** The Config tab's CPU
  field *follows the suggestion* while untouched: change the size preset or the
  hot memory and the field re-suggests (preset CPU, or `cpu_for` for Custom);
  once the person types in it, it stays what they typed. The form sends a
  pool's CPU in the map **only when the value in effect differs from what was
  read** off the CR. The backend then has one rule: a pool absent from the map
  keeps its CPU as read. So the save path's preset fallback
  (`(None, false) => Some((s.cpu_req, s.cpu_lim))`) and `hot_cpu_on_save` move
  out of `k8s.rs` into the form's suggestion; a save that only edits extra
  settings no longer rewrites a legacy CR's CPU to the preset's (e.g. a
  `500m`/`2` pool stays `500m`/`2`).
- **An edited pool's limit becomes 2× the new request**, even if it had more
  headroom before (a `500m`/`2` pool edited to `1` gets `1`/`2`; edited to
  `750m` gets `750m`/`1500m`). That is the user's "limit 2×" rule; untouched
  pools keep their limit as read.
- **The `size` label is not recomputed** when the hot CPU is custom: it stays
  the preset that names memory/disk ("Medium"), and the capacity planner keeps
  reading preset requests. The overview's resources line shows the CPU the
  pool really has (from `pools`), so nothing on screen is wrong.

## Left to the builder

- Whether the tier cards' existing `TierReq.cpu` folds into the new map or
  stays beside it (the tiers API is not released yet, so folding is allowed);
  if both survive, the map wins and the plan says so.
- Exact layout of the CPU input inside each card and of the Config table;
  `data-testid`s follow the existing pattern (`cpu-<pool>` in the wizard,
  `pool-cpu-<pool>` in Config).
- i18n strings (pt/en/es) and the CHANGELOG / ADR-077 amendment 3 wording.
- Verifying live on the dev k3s that a CPU-only save rolls just the named pool.
