# Deployment topology (tiers + dedicated pools) and console admin password — design

Approved in conversation on 2026-12-18. Delivered as six individual PRs.

## Intent

Bring ECE-style deployment topology to VeloxSearch: hot/warm/cold data tiers with a
lifecycle, and dedicated master / ML / coordinating / Dashboards capacity — chosen at
create **and changed on a live deployment** (the operator called day-2 topology
changes strategic for administration). Separately, close a gap: the console admin
cannot change their own password.

## Goals

1. The installation admin changes the console password from Settings.
2. A create-wizard toggle turns on hot/warm/cold. Default lifecycle: 3 days hot,
   7 days warm, 14 days cold, then the index is **deleted**; every phase editable.
3. RAM:disk per tier — default / maximum:
   - hot 1 GB RAM : 16 GB disk / 1 : 32
   - warm 1 : 128 / 1 : 256
   - cold 1 : 512 / 1 : 1500
4. CPU follows memory (accepted proposal): 1 vCPU per 4 GB on hot, masters and
   coordinating; per 8 GB on warm; per 16 GB on cold; per 2 GB on ML and Dashboards.
   limit = 2 × request; floor 500m. Editable.
5. Dedicated pools, each with count, memory and CPU: Dashboards, machine learning,
   coordinating, masters.
6. Masters: above 5 OpenSearch nodes the deployment ALWAYS gets 3 dedicated masters;
   at 5 or fewer the `cluster_manager` role stays on the hot (`nodes`) pool.
7. Existing deployments change topology day-2 (topology "B"): enable/disable tiers,
   add/remove dedicated masters, add/remove/resize ML, coordinating, Dashboards,
   resize any pool.

## Non-goals

- Tiers for the `search` purpose (it has no retention, ADR-028). Tiers are offered for
  `observability` and `security` only.
- Searchable snapshots / remote-store cold tier. Cold is allocation-based.
- Two dedicated masters, ever.

## Anti-goals

- Any change that removes the `data` role from a pool in place: OpenSearch refuses to
  start a node without `data` that still has shards on disk.
- A topology change that runs while the deployment is not settled (ADR-050), or two at
  once.
- A legacy deployment whose manifest changes just because this code shipped.

## Constraints found in the operator (opensearch-k8s-operator 3.0.0, the vendored one)

- Adding a pool creates a StatefulSet; nodes join through `<name>-discovery`
  (`cluster.initial_master_nodes` names only the bootstrap pod).
- Removing a pool, once every remaining pool is ready, drains it one node at a time:
  allocation exclusion, wait for zero shards, voting-config exclusion for masters
  (`scaler.go removeStatefulSet`). Needs `confMgmt.smartScaler: true`, which velox
  already sets. PVCs of removed pools are left behind.
- Changing roles / `additionalConfig` / resources on a pool updates the StatefulSet
  (`OnDelete`) and the rolling-restart reconciler restarts one pod at a time,
  non-masters first; it restarts a master only if `ready > (total+1)/2`. With 2
  masters that lets the second restart drop quorum: hence never 2.
- Pools carry `roles`, `additionalConfig` (used for `node.attr.temp`), `resources`,
  `diskSize`, `persistence`; `dashboards` carries `replicas` and `resources`.

## Approaches considered (day-2 data-role changes)

- **In-place role change via rolling restart** — cheap, but removing `data` bricks the
  node. Used only for changes OpenSearch tolerates: adding a role, removing
  `cluster_manager` from a data node, adding `node.attr.temp`.
- **New pool + operator drain of the old one** — moves data, needs headroom; used
  whenever data has to leave a pool.
- **Allocation attribute moves** — ISM / index settings move shards between tiers
  before a pool is removed, so the drain finds it empty. Picked together with the
  first two: each change uses the cheapest safe mechanism.

## Design

- `src/topology.rs` (pure): the pool set of a deployment — `nodes` (always the hot /
  default data pool; renaming it would mean a new StatefulSet and a full data move),
  `warm`, `cold`, `masters`, `ml`, `coord`, plus Dashboards. Renders pool JSON,
  validates ratios, derives CPU. A CR with one `nodes` pool and the three legacy roles
  is the legacy topology and renders byte-identically.
- Tier ISM policy extends `profiles.rs`: hot (rollover) → warm at hot days
  (`allocation require temp=warm`, read_only, force_merge) → cold at hot+warm days
  (`temp=cold`) → delete at hot+warm+cold days. That sum replaces the ADR-062
  retention value for a tiered deployment.
- Day-2: every change is an intent stamped on CR annotations and walked in phases by a
  pure planner (the `provisioning.rs` shape), gated on settled, with pre-flight checks:
  - enable tiers: `nodes` gets `temp=hot` (restart, no data move); add `warm`/`cold`;
    switch the ISM policy on existing indices;
  - disable tiers: pre-flight hot disk ≥ warm+cold data; move indices back to hot;
    remove the pools; clean PVCs;
  - add masters: add `masters` (3), wait joined; remove `cluster_manager` from data
    pools (restart, quorum-guarded);
  - remove masters: add `cluster_manager` back to data pools; remove `masters`;
  - ML / coordinating / Dashboards / resize: direct apply. The ~15 `nodePools[0]`
    readers become pool-aware.
- The add/remove-masters migration relies on voting-config auto-shrink and the
  operator's exclusion sweep; it is validated live on k3s (spike) before its PR.

## Console admin password

- `POST /api/change_password` `{current, password, confirm}`, `AdminOnly`.
- Only for managed credentials (the `veloxsearch-credentials` Secret). Env credentials
  (`VELOX_ADMIN_PASSWORD`) are refused with an explanation: they are managed outside.
- Verifies the current password, bcrypt-hashes the new one, and **rotates
  `session_secret`**: every other session ends; the caller gets a fresh cookie. Side
  effect, already documented: ADR-060 profile pseudonyms change with the secret.
- Other replicas pick it up within the 30 s credential cache (`RECHECK_MS`).
- UI: an "Account" section in Settings, admin only.

## PRs

1. Console admin password change.
2. `topology.rs` refactor + multi-pool rendering + ADR-077; no behaviour change.
3. Wizard tiers toggle, ratios, tiered ISM policy.
4. Wizard dedicated pools + the >5-nodes masters rule.
5. Day-2 simple: per-pool resize, add/remove ML / coordinating / Dashboards.
6. k3s spike, then day-2 critical: enable/disable tiers, add/remove masters.

## Left to the builder

Copy wording (pt/en/es), exact placement of the toggle in the wizard, PVC cleanup
mechanics, ISM state names.
