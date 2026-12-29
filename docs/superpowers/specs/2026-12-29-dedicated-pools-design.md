# Dedicated ML and coordinating pools, and Dashboards sizing — design

Status: approved 2026-12-29. Part of #288 (it is the #292 create scope minus
the masters, plus the #293 day-2 scope for these pools). Two stacked PRs on
`feat/pool-cpu-day2` (PR D): PR E `feat/pool-dedicated` (create),
PR F `feat/pool-dedicated-day2` (Config tab). PR E carries the whole
backend, save included (one `create_cluster` serves both); PR F is the
Config tab on top of it.

## Intent

The person running a deployment cannot size Dashboards' memory, and cannot
have dedicated machine-learning or coordinating nodes at all: the topology
model already reads, renders and carries `ml` and `coord` pools
(`topology.rs`), and `tiers.rs` already has their CPU rule, but no wizard
field, API field or Config row creates or edits them. They want each of
those sized on its own — CPU, memory, disk and count separately — at create
and after, with or without zones.

## Decisions (the person's)

1. **Dashboards:** memory and CPU editable, at create and in the Config tab.
   Also its replica count.
2. **Machine learning pool:** optional, with node count, memory, CPU and disk
   each its own field. At create and day-2 (add, resize, remove).
3. **Coordinating pool:** same as ML, included in this work.
4. Not tied to zones: offered whatever the zone count.
5. Two PRs: create (E), then the Config tab (F), stacked on PR D.

## Calls made while writing this up (mine, open to correction)

### Dashboards

- **Memory is one number, request = limit** (the ADR-035 rule the node pools
  follow). A new deployment's default becomes **1Gi** (was 512Mi request /
  1Gi limit: the limit it always had is now also what is reserved). Floor
  **512Mi**. An existing CR keeps whatever it carries until memory is edited;
  a CR with none reads as 512Mi/1Gi, what every earlier version wrote.
- **Replicas 1–3.** Stored as the desired count in a new annotation
  `veloxsearch.ai/dashboards-replicas` (absent = 1), because the spec's
  `replicas` is 0 while the first-boot or remediation hold is on (ADR-063,
  `LABEL_DASHBOARDS_HOLD`). The hold's release writes the desired count
  instead of the literal 1; a save writes the desired count when no hold is
  on, and leaves the spec's 0 alone (annotation updated) when one is.
- No `NODE_OPTIONS` heap tuning: Node.js already bounds itself by the
  container limit. Out of scope.

### ML and coordinating pools

- **Roles:** ML = `["ml"]`; coordinating = `[]` (OpenSearch's
  coordinating-only node). The operator CRD requires `roles` to be present,
  not non-empty, but whether operator 3.0.0 + OpenSearch boot a pool with
  `roles: []` is unverified — **PR E's first task is a live k3s spike**. If
  an empty list does not boot, coordinating renders `["remote_cluster_client"]`
  (no data, no cluster manager, no ingest: coordinating in effect) and the
  spike's finding goes in the ADR.
- **Defaults** (`GET /api/tier_defaults` gets a `dedicated` section):
  - ML: 1 node, 4Gi memory, 20Gi disk; CPU 1 vCPU per 2 GB (2 vCPU).
  - Coordinating: 2 nodes, 4Gi memory, 10Gi disk; CPU 1 vCPU per 4 GB (1 vCPU).
  - CPU is a suggestion from memory, editable, limit = 2 × request, floor
    500m — the existing `tiers::cpu_for` / `cpu_override` rule unchanged.
- **Bounds:** nodes ≥ 1 (at most 10, a typo guard); memory through
  `k8s::memory_check` (1Gi–62Gi, the node rule); disk a quantity ≥ 5Gi; on a
  save, disk only grows (`disk_resize_check`, per pool).
- **Count is the total**, not per zone (tiers count per zone because each
  tier needs a replica per zone; these pools hold no shards). On a zoned
  deployment a new ML/coord pool gets the same hard spread as every new pool
  (`with_zones`), at create and when added on a save (the zone count read
  off the CR, `topology::zones_of`).
- **Masters rule at create** counts ML and coordinating nodes too (#292):
  hot + warm + cold + ml + coord > 5 ⇒ 3 dedicated masters.
- **Masters rule on a save is not enforced:** adding ML/coord to a running
  deployment never moves `cluster_manager` (that migration is #294). When the
  total crosses 5 without dedicated masters, the save proceeds and the Config
  tab shows a hint that dedicated masters are recommended.
- **Remove** (save): the pool is dropped from `nodePools`; the operator
  drains it (`smartScaler`) — fast, these pools hold no shards. Its PVCs stay
  behind (operator behaviour, already noted in `topology.rs`); re-adding the
  pool reuses them. Cleanup is out of scope.

### API

- `ClusterReq` (create and save) gains:
  - `dedicated: Option<BTreeMap<String, Option<DedicatedReq>>>` keyed `ml` /
    `coord`; `DedicatedReq { nodes: u32, memory: String, disk: String }`.
    A key with an object = add or resize; a key with `null` = remove (save
    only; a create refuses it); an absent key = untouched. Any other key → 400.
  - `dashboards: Option<DashboardsReq>`, `DashboardsReq { memory: Option<String>,
    replicas: Option<u32> }`; absent fields keep what the CR carries.
  - CPU stays in the existing `cpu` map (`ml`, `coord`, `dashboards` keys are
    already valid). A new pool without a named CPU derives it from memory; a
    resized pool without one keeps its CPU as read (the save rule of
    amendment 3: a save never rewrites a CPU it was not given — the form
    sends the CPU when it follows the memory).
- `ClusterStatus` gains `dashboards_memory` and `dashboards_replicas` (the
  desired count). `pools` already lists `ml` / `coord`.
- The fit (amendment 3) needs no new code path: new pools enter
  `Topology::demand`; Dashboards' demand uses its memory and desired replicas
  and is counted when CPU, memory or replicas change (all replicas, no
  give-back — its Deployment surges).

### Frontend

- Wizard step 2: the Dashboards line gets memory and replicas beside CPU.
  Two collapsed cards after the tier cards, "+ Machine learning" and
  "+ Coordinating"; opened, each has nodes, memory, CPU (suggestion from
  memory) and disk. `wizardPods`, the masters-line rule and the fit include
  them. Testids: `dedicated-card-ml`, `dedicated-card-coord`,
  `dedicated-add-<kind>`, `dedicated-<kind>-{nodes,memory,cpu,disk}`,
  `dashboards-memory`, `dashboards-replicas`.
- Config tab: ML and coordinating rows edit nodes, memory, disk and CPU and
  have a remove action; a missing one has an "add" action that opens the row
  with the defaults. The Dashboards row edits memory and replicas beside CPU.
  The masters hint shows when the total crosses 5 without masters. The fit
  includes the changed rows (resized pools give back their old pods, as
  today's optimistic give-back).
- All strings in `i18n.jsx`, pt/en/es.

## Non-goals

- Resizing warm, cold or masters beyond their CPU (rest of #293).
- Adding/removing dedicated masters or tiers day-2 (#294).
- Cleaning up a removed pool's PVCs.
- The ML Commons settings (`only_run_on_ml_node`, model access): OpenSearch's
  defaults apply.

## Left to the builder

Component shapes and file placement in the frontend (`views_create_tiers.jsx`
already holds the cards), the exact wording of strings, and the test split,
within the plan.
