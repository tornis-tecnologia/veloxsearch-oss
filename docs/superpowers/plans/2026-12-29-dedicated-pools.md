# Dedicated ML/coordinating pools and Dashboards sizing — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let a deployment have dedicated machine-learning and coordinating pools (count, memory, CPU, disk each its own field) and size Dashboards' memory and replicas, at create (PR E) and in the Config tab (PR F).

**Architecture:** The topology model already parses/renders/carries `ml` and `coord` (`src/topology.rs`); this adds builders for them, a per-pool size in the shared create/save DTO, Dashboards memory/replicas in `k8s.rs` (with the hold release restoring the desired replicas), and the wizard/Config UI. The fit (ADR-077 am. 3) picks the new pods up through `Topology::demand` and the Dashboards demand.

**Tech Stack:** Rust (axum, kube, serde_json), React 19 + Vite, Playwright e2e (Python).

**Spec:** `docs/superpowers/specs/2026-12-29-dedicated-pools-design.md`

## Global Constraints

- Branches: PR E `feat/pool-dedicated` (from `feat/pool-cpu-day2`), Tasks 1–7; PR F `feat/pool-dedicated-day2` (from PR E's head), Tasks 8–9. Merge PR E's later fixes into PR F.
- Commits: `git commit -s`, trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. No push, no PR without the person's go.
- Every new source file starts with the two-line copyright/SPDX header.
- UI strings only in `frontend/i18n.jsx`, pt + en + es. Vocabulary: *deployment*, never *cluster*.
- Keep existing `data-testid`s; new ones as the spec names them: `dedicated-card-ml`, `dedicated-card-coord`, `dedicated-add-<kind>`, `dedicated-<kind>-{nodes,memory,cpu,disk}`, `dashboards-memory`, `dashboards-replicas`.
- Values (verbatim from the spec): ML default 1 node / 4Gi / 20Gi, CPU 1 vCPU per 2 GB; coordinating 2 nodes / 4Gi / 10Gi, 1 vCPU per 4 GB; nodes 1–10; memory via `k8s::memory_check` (1Gi–62Gi); disk ≥ 5Gi, never shrinks on a save; Dashboards memory default 1Gi request = limit, floor 512Mi, replicas 1–3, annotation `veloxsearch.ai/dashboards-replicas` (absent = 1); legacy Dashboards memory reads 512Mi/1Gi.
- Masters rule counts ML + coordinating nodes at create; a save never adds masters.
- `cargo clippy` exit code checked from a log file (rtk hides it); Rust tests with `rtk proxy cargo test`.
- Local k3s only through `KUBECONFIG=~/.kube/k3s.yaml`; never touch the user's own deployments or Mesh agents.

## Review Focus

1. A save during Dashboards' first-boot hold that sets replicas 2 — the hold must stay (spec replicas 0) and the release must start 2, not 1. Pinned in Task 4 (`a_held_save_keeps_zero_and_records_the_desired`, `the_release_restores_the_desired_replicas`).
2. A coordinating pool read back off the CR with `roles: []` must stay `[]` — reading it as the legacy roles would roll it into a data node on the next save. Pinned in Task 3 (`an_empty_roles_list_reads_back_empty`).
3. A save shrinking an ML/coord disk — must be a 400, like the hot pool's guard. Pinned in Task 5 (`a_dedicated_disk_never_shrinks`).
4. A save naming `ml: null` on a deployment with no ML pool — a 400 naming the pool, not a silent no-op or a 500. Pinned in Task 3 (`without_an_absent_pool_is_refused`) and its 400 mapping in Task 5.
5. A blank or zero node count typed in a dedicated card — an inline error and a disabled submit, never a `NaN` in the body. Pinned in Task 6 (`dedicated_field_errors`).

---

## PR E — `feat/pool-dedicated` (create)

### Task 1: Spike — can a pool run with `roles: []`?

**Files:** none committed but the ledger line; scratch script in the session scratchpad.

**Interfaces:**
- Produces: `topology::COORD_ROLES: [&str; N]` value decided here — `[]` if the spike passes, `["remote_cluster_client"]` if not (Task 3 defines the const with it).

- [ ] **Step 1:** Create a throwaway deployment `coordspike-<4 random>` through the console API (admin cookie, 3 nodes small, purpose `search`), wait until settled (`activity` idle, health green).
- [ ] **Step 2:** Add a pool by JSON patch: `kubectl --kubeconfig ~/.kube/k3s.yaml -n <ns> patch opensearchclusters.opensearch.org <name> --type=json -p '[{"op":"add","path":"/spec/nodePools/-","value":{"component":"coord","replicas":1,"diskSize":"5Gi","roles":[],"resources":{"requests":{"memory":"2Gi","cpu":"500m"},"limits":{"memory":"2Gi","cpu":"1"}}}}]'`.
- [ ] **Step 3:** Wait ≤ 10 min for `<name>-coord-0` Ready; then `_cat/nodes?h=name,node.roles` from inside a `nodes` pod (`kubectl exec … curl -sk -u admin:<pw> https://localhost:9200/_cat/nodes?h=name,node.roles`).
Expected: the pod Ready and its `node.roles` column empty or `-` (coordinating only). If the pod crash-loops (`unknown role []` / empty role) repeat Step 2–3 with `"roles":["remote_cluster_client"]` and expect `remote_cluster_client`.
- [ ] **Step 4:** Delete the deployment through the console API; confirm no CR or PVC left with its name. Ledger: `Task 1: Ruling: COORD_ROLES = <value> — <pod log line / _cat line> — cost if wrong: coordinating pool crash-loops`.

### Task 2: Defaults — dedicated pools and Dashboards in `tiers.rs`

**Files:**
- Modify: `src/tiers.rs` (constants near `MASTER_MEMORY`, `Defaults`, `DashboardDefaults`, `defaults()`; tests module)
- Modify: `frontend/views_create_tiers.jsx:47` (`TIER_DEFAULTS_FALLBACK` mirrors the new fields)

**Interfaces:**
- Produces (all `pub` in `tiers`):
  - `const ML_NODES: u32 = 1; ML_MEMORY: &str = "4Gi"; ML_DISK: &str = "20Gi"; COORD_NODES: u32 = 2; COORD_MEMORY: &str = "4Gi"; COORD_DISK: &str = "10Gi"; DEDICATED_MAX_NODES: u32 = 10; DEDICATED_MIN_DISK: &str = "5Gi";`
  - `const DASHBOARDS_MEMORY: &str = "1Gi"; DASHBOARDS_MIN_MEMORY: &str = "512Mi"; DASHBOARDS_MAX_REPLICAS: u32 = 3;`
  - `struct DedicatedDefaults { pool: &'static str, nodes: u32, memory: &'static str, disk: &'static str, gb_per_vcpu: u64, max_nodes: u32, min_disk: &'static str }` (Serialize); `Defaults.dedicated: Vec<DedicatedDefaults>` in order `ml`, `coord`.
  - `DashboardDefaults` gains `memory: &'static str`, `min_memory: &'static str`, `max_replicas: u32`.

- [ ] **Step 1: Write the failing test** `defaults_carry_dedicated_pools_and_dashboards_memory` in `tiers.rs` tests:

```rust
let d = defaults();
let ml = &d.dedicated[0];
assert_eq!((ml.pool, ml.nodes, ml.memory, ml.disk, ml.gb_per_vcpu), ("ml", 1, "4Gi", "20Gi", 2));
let co = &d.dedicated[1];
assert_eq!((co.pool, co.nodes, co.memory, co.disk, co.gb_per_vcpu), ("coord", 2, "4Gi", "10Gi", 4));
assert_eq!((ml.max_nodes, ml.min_disk), (10, "5Gi"));
assert_eq!((d.dashboards.memory, d.dashboards.min_memory, d.dashboards.max_replicas), ("1Gi", "512Mi", 3));
```

- [ ] **Step 2:** `rtk proxy cargo test defaults_carry_dedicated` — Expected: FAIL to compile (`no field dedicated`).
- [ ] **Step 3:** Implement the constants, structs and `defaults()` fields; mirror them in `TIER_DEFAULTS_FALLBACK` (`dedicated: [{pool:"ml",…},{pool:"coord",…}]`, `dashboards: {cpu:"250m", min_cpu_millis:100, memory:"1Gi", min_memory:"512Mi", max_replicas:3}`).
- [ ] **Step 4:** Same test — Expected: PASS; `cd frontend && npm run build` succeeds.
- [ ] **Step 5:** Commit `feat(tiers): defaults for dedicated ML/coordinating pools and Dashboards memory`.

### Task 3: Topology — dedicated pools at create and on a save

**Files:**
- Modify: `src/topology.rs` (`Topology` impl after `with_zones`; tests)

**Interfaces:**
- Consumes: `TierSize` (existing; reused as the dedicated pool's size, `cpu: None` = derive on add / keep on resize), `tiers::cpu_for`, `tiers::needs_dedicated_masters`, Task 1's `COORD_ROLES` value, Task 2 constants.
- Produces:
  - `pub const COORD_ROLES: [&str; N]` (Task 1's value).
  - `pub fn with_new_dedicated(self, ml: Option<&TierSize>, coord: Option<&TierSize>) -> Topology` — for a NEW topology: adds the pools (ML roles `["ml"]`, coord `COORD_ROLES`; CPU from `size.cpu` else `cpu_for(kind, memory)`), then applies the masters rule over every non-master node: if `needs_dedicated_masters(sum)` and no `masters` pool, drop `cluster_manager` from the hot pool's roles and add `masters_pool()`. Keeps `ALL` order.
  - `pub fn with_dedicated(self, kind: PoolKind, size: &TierSize, zones: u32, deployment: &str) -> Result<Topology>` — a save: resize the pool if present (replicas, memory, disk; CPU only when `size.cpu` is `Some`), else add it (spread when `zones > 1`). Never touches masters or roles of other pools. `bail!` for a kind other than `Ml`/`Coord`.
  - `pub fn without(self, kind: PoolKind) -> Result<Topology>` — drop an `Ml`/`Coord` pool; `bail!("the deployment has no {component:?} pool")` when absent; `bail!` for any other kind.

- [ ] **Step 1: Write the failing tests** in `topology.rs` tests (helpers `tier(nodes, mem, disk)`, `cr(...)` exist):
  - `dedicated_pools_render_with_their_roles`: `Topology::untiered(3, "30Gi", "4Gi", "1", "2").with_new_dedicated(Some(&tier(1, "4Gi", "20Gi")), Some(&tier(1, "4Gi", "10Gi")))` → kinds `[Hot, Ml, Coord]`, ML roles `["ml"]` cpu `("2","4")`, coord roles `COORD_ROLES` cpu `("1","2")`, hot roles `LEGACY_ROLES` (3+1+1 = 5: no masters).
  - `dedicated_nodes_count_for_the_masters_rule`: same with coord `tier(2, …)` → a `Masters` pool present, hot roles `["data","ingest"]`.
  - `a_save_adds_a_dedicated_pool_with_the_zones_spread`: `from_cr(cr(json!([hot])))` + `.with_dedicated(Ml, &tier(1,"4Gi","20Gi"), 3, "abc")` → rendered ML has `topologySpreadConstraints[0].minDomains == 3`; `render()[0]` equals the hot pool as read.
  - `a_save_resizes_a_dedicated_pool_and_keeps_its_cpu`: CR with ML (`cpu` 2/4) → `.with_dedicated(Ml, &tier(2,"8Gi","30Gi"), 1, "abc")` → replicas 2, memory `8Gi`, disk `30Gi`, cpu still `("2","4")`.
  - `a_save_never_adds_masters_for_dedicated_pools`: legacy 3-node CR + `.with_dedicated(Coord, &tier(3, …), 1, "abc")` → no `Masters` pool, hot roles `LEGACY_ROLES`.
  - `without_drops_only_ml_or_coord`: `without(Ml)` removes it; `without(Hot)` and `without(Warm)` are `Err`.
  - `without_an_absent_pool_is_refused`: legacy CR `.without(Ml)` → `Err` whose text contains `"ml"`.
  - `an_empty_roles_list_reads_back_empty`: `from_cr(cr(json!([hot, {"component":"coord","replicas":1,"roles":[]}])))` → coord roles `vec![]`, and `render` of an unedited read writes `"roles": []`.
- [ ] **Step 2:** `rtk proxy cargo test topology::` — Expected: FAIL to compile (methods missing).
- [ ] **Step 3:** Implement the const and three methods per the Interfaces block.
- [ ] **Step 4:** Same command — Expected: all topology tests PASS (an_empty_roles_list may already pass: record that, it pins existing behaviour).
- [ ] **Step 5:** Commit `feat(topology): dedicated ML and coordinating pools`.

### Task 4: Dashboards memory and replicas in `k8s.rs`

**Files:**
- Modify: `src/k8s.rs` (`dashboards_spec` ~5503, `dashboards_cpu_for_apply`, `dashboards_demand`, hold patch/step ~5618/5711 and their callers ~5311/5353/5758, `CreateOverrides`, `create_cluster` ~1168/1280/1306, `Status` ~3361/3795; tests, including every existing `dashboards_spec(…)` call)
- Modify: `src/api.rs` (`ClusterStatus` ~110 gains the two fields, and its mapping ~1228)

**Interfaces:**
- Consumes: Task 2 constants.
- Produces:
  - `fn dashboards_spec(version: &str, replicas: i64, cpu: (&str, &str), memory: (&str, &str)) -> Value`.
  - `fn dashboards_memory_of(data: &Value) -> Option<(String, String)>` (request, limit as stored); `fn dashboards_memory_for_apply(existing: Option<&Value>, named: Option<&str>) -> (String, String)`: named → `(m, m)`; existing → stored else `("512Mi","1Gi")`; new → `(DASHBOARDS_MEMORY, DASHBOARDS_MEMORY)`.
  - `const LABEL_DASHBOARDS_REPLICAS: &str = "veloxsearch.ai/dashboards-replicas"`; `fn dashboards_desired_of(annotations: Option<&BTreeMap<String,String>>) -> u32` (absent/unparseable/0 → 1).
  - `fn dashboards_replicas_for_apply(stored: i64, held: bool, desired: u32) -> i64` (held → stored, else desired).
  - `fn dashboards_hold_patch(reason: Option<&str>, desired: u32) -> Value` (release writes `desired`); `fn hold_step_patch(step: HoldStep, resource_version: &str, desired: u32) -> Option<Value>`; callers pass `dashboards_desired_of` of the CR they hold (fetch it where none is at hand).
  - `struct DashboardsRes { cpu: String, memory: String, replicas: u32 }`; `fn dashboards_demand(now: &DashboardsRes, before: Option<&DashboardsRes>) -> Vec<PodDemand>`: every `now.replicas` pod at `now.cpu`/`now.memory` request when `before` is `None` or differs in CPU millis, memory bytes or replicas; else none.
  - `CreateOverrides.dashboards_memory: Option<String>`, `CreateOverrides.dashboards_replicas: Option<u32>` (already checked by Task 5).
  - `Status.dashboards_memory: String` (the stored limit, `""` when none), `Status.dashboards_replicas: u32` (desired); same two on `api::ClusterStatus`.
  - Every apply writes `LABEL_DASHBOARDS_REPLICAS` (the named value, else carried, else none on a create without one) like the retention keys — omitted it would be pruned.

- [ ] **Step 1: Write the failing tests** (k8s.rs tests):
  - `dashboards_memory_is_one_number`: `dashboards_memory_for_apply(None, Some("2Gi")) == ("2Gi","2Gi")`; `(None, None) == ("1Gi","1Gi")`; for a CR rendered with `("512Mi","1Gi")` and `named = None` → `("512Mi","1Gi")`; for `json!({"spec":{"dashboards":{}}})` → `("512Mi","1Gi")`.
  - `the_release_restores_the_desired_replicas`: `dashboards_hold_patch(None, 2)["spec"]["dashboards"]["replicas"] == 2`; `hold_step_patch(HoldStep::Release, "7", 3)` the same with 3.
  - `a_held_save_keeps_zero_and_records_the_desired`: `dashboards_replicas_for_apply(0, true, 2) == 0`; `(1, false, 2) == 2`; `dashboards_desired_of` of `{LABEL_DASHBOARDS_REPLICAS: "2"}` == 2, of none == 1, of `"0"` == 1.
  - `dashboards_demands_on_memory_or_replicas_change`: replace `dashboards_demands_only_when_its_cpu_changes` — same CPU/memory/replicas → empty; memory 1Gi→2Gi → 1 pod at 2Gi; replicas 1→2 → 2 pods; `before = None` with replicas 2 → 2 pods.
- [ ] **Step 2:** `rtk proxy cargo test dashboards` — Expected: FAIL to compile.
- [ ] **Step 3:** Implement; wire `create_cluster`: memory via `dashboards_memory_for_apply`, replicas via `dashboards_replicas_for_apply` (create: held at 0, desired from `ov.dashboards_replicas` else 1), the annotation, the fit's `dashboards_demand` with `before` from the CR (create counts `desired` pods). Update existing tests' `dashboards_spec` calls with `("512Mi","1Gi")`.
- [ ] **Step 4:** `rtk proxy cargo test` — Expected: whole suite PASS.
- [ ] **Step 5:** Commit `feat(dashboards): memory and replicas, the hold release restores the desired count`.

### Task 5: API — `dedicated` and `dashboards` on create and save

**Files:**
- Modify: `src/api.rs` (`ClusterReq` ~880, new DTOs, `parse_dedicated`, `parse_dashboards`, `create_cluster` ~2078 and `save_cluster` ~2218 handlers; tests)
- Modify: `src/k8s.rs` (`CreateOverrides.dedicated`, `topology_for_apply` ~5475, a per-pool disk guard in `create_cluster`)

**Interfaces:**
- Consumes: Task 3 methods, Task 4 overrides, `k8s::memory_check`, `disk_resize_check`, `crate::bootstrap::deployment_sc_allows_expansion`.
- Produces:
  - `ClusterReq.dedicated: Option<BTreeMap<String, Option<DedicatedReq>>>`; `DedicatedReq { nodes: u32, memory: String, disk: String }`; `ClusterReq.dashboards: Option<DashboardsReq>`; `DashboardsReq { memory: Option<String>, replicas: Option<u32> }` (all `#[serde(default)]`).
  - `pub fn parse_dedicated(req: Option<BTreeMap<String, Option<DedicatedReq>>>, create: bool) -> Result<BTreeMap<PoolKind, Option<TierSize>>, String>` — keys `ml`/`coord` only; nodes 1–`DEDICATED_MAX_NODES`; `memory_check`; disk a quantity ≥ `DEDICATED_MIN_DISK`; `null` on a create → Err; messages prefixed `machine learning:` / `coordinating:`. `TierSize.cpu` is `None` (CPU comes from the `cpu` map).
  - `pub fn parse_dashboards(req: Option<DashboardsReq>) -> Result<(Option<String>, Option<u32>), String>` — memory a quantity ≥ 512Mi, replicas 1–3.
  - `CreateOverrides.dedicated: BTreeMap<PoolKind, Option<TierSize>>`.
  - `topology_for_apply` gains `dedicated: &BTreeMap<PoolKind, Option<TierSize>>`: new → `.with_new_dedicated(ml, coord)` before `.with_zones`; existing → for each entry `with_dedicated(kind, size, zones, name)` or `without(kind)`; then `with_cpu` as today (so a CPU named for a pool added in the same request applies).
  - `fn dedicated_disk_check(before: Option<&Topology>, dedicated: &BTreeMap<PoolKind, Option<TierSize>>, sc_allows: Option<bool>) -> Result<()>` — `disk_resize_check` for each resized pool; `create_cluster` asks the StorageClass only when some disk grows.
  - `pub struct PoolEditError(pub String)` (Display = the text, `std::error::Error`) in `topology.rs`: `with_dedicated`/`without` return it inside the `anyhow::Error`; `api::apply_error` downcasts it to a 400 beside `FitError`, and `whole_or_rolled_back` keeps it a 400 like a `FitError`.

- [ ] **Step 1: Write the failing tests** (api.rs / k8s.rs tests):
  - `parse_dedicated_checks_each_field`: `{"ml": {1,"4Gi","20Gi"}}` → `{Ml: Some(TierSize{1,"4Gi","20Gi",None})}`; nodes 0 → Err containing `machine learning`; nodes 11 → Err; memory `"512Mi"` → Err; disk `"1Gi"` → Err; key `"warm"` → Err; `{"ml": null}` with `create = true` → Err; with `create = false` → `{Ml: None}`.
  - `parse_dashboards_bounds`: `memory "256Mi"` → Err; replicas 0 and 4 → Err; `("2Gi", 2)` → Ok.
  - `topology_for_apply_adds_dedicated_on_create`: no existing, `dedicated = {Ml: Some(1/4Gi/20Gi)}`, cpu map `{ml: ("3","6")}` → ML pool cpu `("3","6")`.
  - `a_dedicated_disk_never_shrinks`: before with ML disk `20Gi`, dedicated ML `10Gi` → Err containing `cannot shrink`; `30Gi` with `sc_allows Some(false)` → Err; `30Gi` with `None` → Ok.
  - `a_pool_edit_refusal_is_a_400`: like `a_fit_refusal_is_a_400`, for a `without` of an absent pool.
- [ ] **Step 2:** `rtk proxy cargo test dedicated` — Expected: FAIL to compile.
- [ ] **Step 3:** Implement and wire both handlers (`ov.dedicated = parse_dedicated(req.dedicated, true|false)`, `(ov.dashboards_memory, ov.dashboards_replicas) = parse_dashboards(req.dashboards)`, all mapped to 400).
- [ ] **Step 4:** `rtk proxy cargo test`; `cargo clippy --all-targets -- -D warnings > $LOG 2>&1; echo $?`; `cargo fmt --check` — Expected: all PASS, clippy exit 0.
- [ ] **Step 5:** Commit `feat(api): dedicated ML/coordinating pools and Dashboards sizing on create and save`.

### Task 6: Wizard — dedicated cards and Dashboards memory/replicas

**Files:**
- Modify: `frontend/views_create_tiers.jsx` (`DashboardsLine`, new `DedicatedCard`, `dedicatedErrors`, `dedicatedPayload`, `dashboardsPayload`, `cpuPayload`, `wizardPods`)
- Modify: `frontend/views_create.jsx` (state, masters rule, errors, payload ~295, render ~431–439)
- Modify: `frontend/app.jsx:230` (pass `dedicated`, `dashboards` to `API.createCluster`)
- Modify: `frontend/i18n.jsx` (pt/en/es: card titles, add buttons, field labels, errors, the masters-hint text Task 8 reuses)
- Test: `tests/tier_cards_check.py`

**Interfaces:**
- Consumes: Task 2 `defaults.dedicated` / `defaults.dashboards`; Task 5 body shape.
- Produces:
  - `DedicatedCard({ kind, value, onChange, defaults, errors, lang })` — `value` `null` = collapsed (`dedicated-add-<kind>` opens it with the defaults), else `{nodes, memory, disk, cpu}` strings; CPU field suggestion `derivedCpu(memory, gb_per_vcpu, min_cpu_millis)`; a remove control closes it.
  - `dedicatedErrors(dedicated, defaults, t) -> {"<kind>.<field>": text}` (nodes 1–max, memory ≥ 1Gi, disk ≥ min_disk, CPU floor via `cpuError`).
  - `dedicatedPayload(dedicated) -> {ml?: {nodes: Number, memory, disk}, coord?: …} | null`.
  - `dashboardsPayload({memory, replicas}) -> {memory?, replicas?: Number} | null` — only typed fields.
  - `cpuPayload({…, dedicated})` adds `ml`/`coord` typed CPUs.
  - `wizardPods({…, dedicated, dashboardsMemory, dashboardsReplicas})` — ML/coord pods (spread = zones > 1), Dashboards `replicas` pods at its memory.
  - The masters line shows when hot + warm + cold + ml + coord nodes > `defaults.masters.above`.

- [ ] **Step 1: Write the failing checks** in `tests/tier_cards_check.py`, added to the run list:
  - `dedicated_closed_by_default`: default path body has no `dedicated` key (or `null`) and no `dashboards`.
  - `ml_payload`: open `dedicated-add-ml`, fill `dedicated-ml-cpu` `3` → `body["dedicated"] == {"ml": {"nodes": 1, "memory": "4Gi", "disk": "20Gi"}}` and `body["cpu"]["ml"] == "3"`.
  - `coord_counts_for_masters`: hot 3 (default), open coord, nodes `3` → `tier-masters` visible; nodes `2` → hidden.
  - `dashboards_sizing_payload`: `dashboards-memory` `2Gi`, `dashboards-replicas` `2` → `body["dashboards"] == {"memory": "2Gi", "replicas": 2}`.
  - `dedicated_field_errors`: ML nodes blank → error under the card and `create-submit` disabled; nodes `0`, disk `1Gi`, Dashboards memory `256Mi`, replicas `4` → each an error.
  - `dedicated_fit_blocks`: rooms 3 × (8000m, 64Gi), ML nodes `4`, CPU `7` → `fit-err` on the ML card, submit disabled.
- [ ] **Step 2:** Build the SPA, publish it to the dev console (deploy loop), run `runcheck.sh tests/tier_cards_check.py` — Expected: the 6 new checks FAIL, the 24 old PASS.
- [ ] **Step 3:** Implement per the Interfaces block.
- [ ] **Step 4:** Rebuild, republish, rerun — Expected: 30/30 PASS.
- [ ] **Step 5:** Commit `feat(wizard): dedicated ML/coordinating cards, Dashboards memory and replicas`.

### Task 7: Docs, gates and a live create on k3s

**Files:**
- Modify: `docs/adr/ADR-077-deployment-topology.md` (amendment 4: dedicated pools at create/save, COORD_ROLES and the spike's evidence, Dashboards memory/replicas + annotation, the save never adds masters), `docs/adr/README.md` (index line), `CHANGELOG.md`
- Test: scratch `dedlive.py` (session scratchpad, not committed)

- [ ] **Step 1:** Write the docs.
- [ ] **Step 2:** Gates: `rtk proxy cargo test`, clippy exit 0 from log, `cargo fmt --check`, `npm run build`, deploy loop into dev-all + rollout.
- [ ] **Step 3:** `dedlive.py` against the console: create `dedlive-<4>` (search, 3 nodes small) with `dedicated {ml 1/4Gi/20Gi, coord 1/2Gi/5Gi}`, `dashboards {memory "1Gi", replicas 2}`. Expected: 200; within 15 min pods `-ml-0` and `-coord-0` Ready; CR `spec.dashboards.replicas == 2` after the hold release and 2 Dashboards pods Ready with memory request = limit = 1Gi; `_cat/nodes?h=name,node.roles` shows `ml` for the ML node and Task 1's roles for coord. Then delete; nothing left.
- [ ] **Step 4:** Commit `docs(adr): ADR-077 amendment 4 — dedicated pools and Dashboards sizing`.

---

## PR F — `feat/pool-dedicated-day2` (Config tab)

### Task 8: Config tab — add, resize, remove ML/coordinating; Dashboards memory/replicas

**Files:**
- Modify: `frontend/api.jsx:390` (`adaptDeployment`: `dashboards_memory`, `dashboards_replicas`)
- Modify: `frontend/views_deployment.jsx` (ConfigTab ~728–790: rows, actions, fit, save payload, masters hint)
- Modify: `frontend/i18n.jsx`
- Create: `tests/config_dedicated_check.py` (header; same harness as `config_cpu_check.py`: real deployment, `finally` deletes it)

**Interfaces:**
- Consumes: Task 5 body (`dedicated` with `null` = remove; `dashboards`), Task 4 status fields, Task 6 `DedicatedCard` field validation (`dedicatedErrors`) and `fitPods`.
- Produces: testids `cfg-pool-<kind>-{nodes,memory,disk,cpu}`, `cfg-pool-remove-<kind>`, `cfg-pool-add-<kind>`, `cfg-dashboards-{memory,replicas}`, `cfg-masters-hint`.
  - A save sends `dedicated` only for rows changed/added/removed and `dashboards` only for changed fields; a resized row sends its CPU in `cpu` when it follows the memory (the amendment-3 rule).
  - Fit: added/resized rows demand every replica; resized rows give their old pods back (today's optimistic give-back); Dashboards demand all desired replicas at its memory when any Dashboards field changes.
  - `cfg-masters-hint` when non-master nodes after the change > 5 and the deployment has no `masters` pool.

- [ ] **Step 1: Write the failing checks** in `tests/config_dedicated_check.py` (`main` creates `cfgded-<4>`, 3 nodes small, waits settled):
  - `cfg_add_ml`: `cfg-pool-add-ml`, defaults, Save → status `pools` has `ml` replicas 1 memory `4Gi`; wait settled.
  - `cfg_resize_ml_memory`: `cfg-pool-ml-memory` `6Gi` → status ML memory `6Gi`, CPU follows (`3`); hot pods' uids unchanged.
  - `cfg_ml_disk_never_shrinks`: `cfg-pool-ml-disk` `10Gi` → inline error, Save disabled.
  - `cfg_remove_ml`: `cfg-pool-remove-ml`, Save → status has no `ml` pool within 10 min.
  - `cfg_dashboards_memory`: `cfg-dashboards-memory` `1Gi` → status `dashboards_memory == "1Gi"`.
  - `cfg_masters_hint`: open coord with nodes `3` → `cfg-masters-hint` visible (no save).
- [ ] **Step 2:** Publish the SPA without the change, run it — Expected: FAIL at the first missing testid.
- [ ] **Step 3:** Implement per the Interfaces block.
- [ ] **Step 4:** Rebuild, republish, rerun `config_dedicated_check.py` and `config_cpu_check.py` — Expected: both PASS.
- [ ] **Step 5:** Commit `feat(config): add, resize and remove ML/coordinating pools; Dashboards memory and replicas`.

### Task 9: Docs and gates for PR F

**Files:**
- Modify: `docs/adr/ADR-077-deployment-topology.md` (amendment 4: the Config tab's part), `CHANGELOG.md`

- [ ] **Step 1:** Write the docs.
- [ ] **Step 2:** Gates: `rtk proxy cargo test`, clippy exit 0 from log, fmt, `npm run build`, `tier_cards_check.py` 30/30, deploy into dev-all + rollout for the person's functional tests.
- [ ] **Step 3:** Commit `docs(adr): ADR-077 amendment 4 — the Config tab sizes dedicated pools`.
