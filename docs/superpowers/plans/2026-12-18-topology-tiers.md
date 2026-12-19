# Hot/warm/cold tiers at create, with dedicated masters — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A new `observability` or `security` deployment can be created with hot/warm/cold data tiers and a tiered lifecycle (hot → warm → cold → delete), and any deployment above 5 OpenSearch nodes gets 3 dedicated masters.

**Architecture:** A new pure `src/tiers.rs` owns the tier rules (lifecycle days, RAM:disk ratios, CPU from memory, the masters rule, the CR annotation). `topology.rs` builds the tiered pool set from it. `create_cluster` renders it and stamps the lifecycle on the CR (ADR-041/062 pattern); `profiles.rs` turns the stamped lifecycle into a tiered ISM policy and pins new indices to the hot tier. The wizard gets a tiers toggle on the size step.

**Tech Stack:** Rust (axum, kube, serde_json), React 19 SPA (`frontend/`), OpenSearch ISM + index templates, opensearch-k8s-operator 3.0.0.

**Spec:** `docs/superpowers/specs/2026-12-18-topology-and-admin-password-design.md` (goals 2–4 and 6; design bullets 1–2). ADR: `docs/adr/ADR-077-deployment-topology.md`. Issue #291 (tiers) and the masters half of #292.

**Branch:** `feat/topology-tiers`, stacked on `feat/topology-model` (PR #296). Its PR targets `develop` once #296 is merged (until then, `feat/topology-model`).

## Global Constraints

- Tiers are offered for `observability` and `security` only; `search` is refused (ADR-028).
- Default lifecycle: hot 3 days, warm 7 days, cold 14 days, then the index is **deleted**. Each phase ≥ 1 day; the sum ≤ `retention::MAX_DAYS` (3650). The sum is the deployment's retention (`veloxsearch.ai/retention`), stamped `override`.
- RAM:disk (GB of disk per GB of RAM), default / maximum: hot 16 / 32, warm 128 / 256, cold 512 / 1500. Disk above `memory × maximum` is refused. No minimum.
- CPU request = memory GB ÷ divisor vCPU (hot, masters, coordinating 4; warm 8; cold 16; ML, Dashboards 2), floor 500m; limit = 2 × request. Editable at create.
- Masters: above 5 OpenSearch nodes (every node of every pool except the masters themselves; Dashboards are not OpenSearch nodes) ALWAYS 3 dedicated masters, and `cluster_manager` leaves the data pools. At 5 or fewer, `cluster_manager` stays on `nodes`. Never 2.
- Minimum nodes per tier: hot 3, warm 2, cold 2 (one index replica needs a second node in its tier, or health is yellow forever). So every tiered deployment has ≥ 7 OpenSearch nodes and therefore dedicated masters.
- Dedicated masters (PR3 default, not editable until PR4): 3 × 2Gi memory, 5Gi disk, CPU from the rule (500m / 1).
- Tier pools carry `additionalConfig: {"node.attr.temp": "hot"|"warm"|"cold"}`. Roles: tiered `nodes` = `["data","ingest"]` (plus `cluster_manager` only when no dedicated masters); `warm`/`cold` = `["data"]`; `masters` = `["cluster_manager"]`.
- Legacy (untiered) creates and saves render byte-identically to today (ADR-077 anti-goal). Memory request = limit, no `jvm` (ADR-035).
- Pure module + `k8s.rs` writes. Every source file keeps the two-line licence header. UI strings in `i18n.jsx` (pt, en, es). Every `/api` route needs an `api::ROUTES` entry or startup panics.
- Commits signed off (`git commit -s`), trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **A no-change save of a tiered deployment** must not move anything: not the hot pool's CPU (the save path sets CPU from the size preset today), not its `temp` attribute or roles, not the tier annotation, not the retention. Expect `generation` unchanged. → test in Task 2 and Task 3, live check in Task 6.
2. **A purpose change on a tiered deployment:** to `search` must be refused (tiers are not offered for search; day-2 removal is PR6); `observability` ↔ `security` must keep the tier lifecycle and its retention instead of resetting retention to the purpose default (today's save does that). → Task 3.
3. **Retention actions on a tiered deployment:** "apply default to existing deployments" must skip it (reported as `tiered`), and "reset to default" must be refused with a message that the tiers set the lifecycle — either would otherwise write a flat policy over the tiered one. → Task 4.
4. **Indices that are not on velox's policy** (indices created before the policy, user indices, integration-package indices) must not land on warm/cold nodes: the shard balancer equalises shard counts, so without a `temp` requirement new shards drift to the emptier warm/cold nodes. → Task 4 (catch-all template, sweep, package templates).
5. **Policy drift detection:** two tiered lifecycles with the same total (3/7/14 vs 4/6/14) must not read as "current"; and a live policy as OpenSearch returns it (with `retry`, `schema_version`, `last_updated_time` added) must read as current, or every pass rewrites it. → Task 4.

---

### Task 1: The tier rules — `src/tiers.rs` (pure)

**Files:**
- Create: `src/tiers.rs`
- Modify: `src/lib.rs` (register `#[cfg(feature = "ssr")] pub mod tiers;` beside `topology`, ADR-077 comment), `src/k8s.rs:839` (`parse_mem_mib` → `pub(crate)`)

**Interfaces:**
- Produces:
  - `pub enum Tier { Hot, Warm, Cold }` with `name(self) -> &'static str` (`"hot"|"warm"|"cold"`) and `kind(self) -> topology::PoolKind`.
  - `pub struct Ratio { pub default: u32, pub max: u32 }`; `pub fn ratio(t: Tier) -> Ratio`.
  - `pub fn cpu_for(kind: PoolKind, memory: &str) -> Option<(String, String)>` — `(request, limit)` as K8s quantities: whole vCPU as `"N"`, else millicores `"Nm"`. `None` when `memory` does not parse.
  - `pub fn disk_check(t: Tier, memory: &str, disk: &str) -> Result<(), String>`.
  - `pub struct Lifecycle { pub hot: u32, pub warm: u32, pub cold: u32 }` with `DEFAULT` (3/7/14), `total()`, `validate() -> Result<(), String>`, `render() -> String`, `parse(&str) -> Option<Lifecycle>`.
  - `pub const ANNOTATION: &str = "veloxsearch.ai/tiers";` value format `hot=3d,warm=7d,cold=14d` (ages through `retention::render_age` / `parse_age`).
  - `pub const MIN_NODES: [(Tier, u32); 3]` = hot 3, warm 2, cold 2; `pub fn min_nodes(t: Tier) -> u32`.
  - `pub const DEDICATED_MASTERS: u32 = 3; pub const MASTERS_ABOVE: u32 = 5;` `pub fn needs_dedicated_masters(opensearch_nodes: u32) -> bool` (`> 5`).
  - `pub const MASTER_MEMORY: &str = "2Gi"; pub const MASTER_DISK: &str = "5Gi";`
  - `#[derive(Serialize)] pub struct Defaults` — the `/api/tier_defaults` payload: `lifecycle {hot,warm,cold}`, per tier `{tier, default_ratio, max_ratio, min_nodes, cpu_per_gb}`, `masters {above, count, memory, disk}`. `pub fn defaults() -> Defaults`.

- [ ] **Step 1: Write the failing tests** (in `src/tiers.rs` `mod tests`)
  - `ratios_are_the_spec_values`: `ratio(Hot) == Ratio{16,32}`, `Warm {128,256}`, `Cold {512,1500}`.
  - `cpu_follows_memory_per_kind`: `cpu_for(Hot,"8Gi") == ("2","4")`; `(Warm,"8Gi") == ("1","2")`; `(Cold,"8Gi") == ("500m","1")` (floor); `(Cold,"32Gi") == ("2","4")`; `(Ml,"3Gi") == ("1500m","3")`; `(Masters,"2Gi") == ("500m","1")`; `(Hot,"6Gi") == ("1500m","3")`; `(Hot,"nope") == None`.
  - `disk_above_the_maximum_ratio_is_refused`: `(Hot,"2Gi","64Gi")` ok; `(Hot,"2Gi","65Gi")` Err containing `"1:32"`; `(Cold,"2Gi","3000Gi")` ok; `(Cold,"2Gi","3001Gi")` Err; `(Warm,"2Gi","1Gi")` ok (no minimum).
  - `lifecycle_round_trips_and_validates`: `DEFAULT.render() == "hot=3d,warm=7d,cold=14d"`; `parse` of it equals `DEFAULT`; `total() == 24`; `{0,7,14}.validate()` Err; `{3000,600,51}` Err (sum 3651); `parse("hot=3d,warm=7d")` None; `parse("garbage")` None.
  - `masters_rule_is_strictly_above_five`: `needs_dedicated_masters(5) == false`, `(6) == true`.

- [ ] **Step 2: Run** `cargo test --lib tiers::` — Expected: FAIL to compile (`tiers` items missing).
- [ ] **Step 3: Implement** the items above. Memory/disk in MiB via `crate::k8s::parse_mem_mib`; CPU in millicores `max(500, mem_mib * 1000 / (1024 * divisor))`, divisor from the kind (Hot/Masters/Coord 4, Warm 8, Cold 16, Ml 2). Dashboards has no `PoolKind` and is not sized here (PR4) — leave it out of `cpu_for`. The wizard derives default disks from the payload's `default_ratio`, so there is no backend `default_disk`.
- [ ] **Step 4: Run** `cargo test --lib tiers::` — Expected: PASS.
- [ ] **Step 5: Commit** `feat(tiers): the tier rules — lifecycle, RAM:disk ratios, CPU from memory, masters rule`

### Task 2: The tiered topology — `src/topology.rs`

**Files:**
- Modify: `src/topology.rs`, `src/k8s.rs` (the `with_hot` call in `create_cluster`)

**Interfaces:**
- Consumes: Task 1 (`Tier`, `cpu_for`, `needs_dedicated_masters`, `DEDICATED_MASTERS`, `MASTER_MEMORY`, `MASTER_DISK`).
- Produces:
  - `Pool.temp: Option<String>` — modelled, part of `PartialEq`; read from `additionalConfig["node.attr.temp"]`; a new pool with `Some(t)` renders `additionalConfig: {"node.attr.temp": t}`; a carried pool (`read`) overwrites only that key when `temp` was edited.
  - `pub struct TierSize { pub nodes: u32, pub memory: String, pub disk: String, pub cpu: Option<(String, String)> }` (`cpu: None` = `tiers::cpu_for`).
  - `pub fn Topology::tiered(hot: &TierSize, warm: &TierSize, cold: &TierSize) -> Topology` — pools `nodes`/`warm`/`cold` with `temp` hot/warm/cold and the roles from Global Constraints, plus `masters` (3 × `MASTER_MEMORY`, `MASTER_DISK`, roles `["cluster_manager"]`, no `temp`) when `needs_dedicated_masters(hot+warm+cold)`; when not, `nodes` also carries `cluster_manager`.
  - `Topology::with_hot(self, replicas, disk, memory, cpu: Option<(&str, &str)>)` — `None` keeps the hot pool's CPU as read. `create_cluster` passes `None` when the CR carries `tiers::ANNOTATION`, else `Some((s.cpu_req, s.cpu_lim))` (legacy unchanged).

- [ ] **Step 1: Write the failing tests**
  - `tiered_default_has_three_tiers_and_dedicated_masters`: `tiered(3×2Gi/32Gi, 2×2Gi/256Gi, 2×2Gi/1024Gi)` renders 4 pools in order `nodes, warm, cold, masters`; `nodes` roles `["data","ingest"]`, `additionalConfig["node.attr.temp"] == "hot"`, cpu `500m`/`1`; `warm` roles `["data"]`, temp `warm`; `masters` replicas 3, memory `2Gi` request = limit, roles `["cluster_manager"]`, no `additionalConfig`; no pool has `jvm`.
  - `five_nodes_keep_cluster_manager_on_hot` (the rule itself, below the tier minimums: build `tiered` with 3/1/1 directly): no `masters` pool; `nodes` roles contain `cluster_manager`.
  - `a_tiered_cr_reads_back_equal`: `Topology::from_cr` of a CR holding `tiered(...)`'s render equals `tiered(...)` (temp included).
  - `a_save_keeps_a_tiered_hot_pools_cpu_and_temp`: `from_cr(tiered CR).with_hot(3,"32Gi","2Gi",None).render(..)` == the CR's pools exactly.
  - Existing legacy tests stay green after `with_hot`'s signature change (callers pass `Some(..)`).
- [ ] **Step 2: Run** `cargo test --lib topology::` — Expected: FAIL to compile.
- [ ] **Step 3: Implement.** Thread `temp` through `Pool::new` (new last parameter `temp: Option<&str>`), `from_value`, `render`, `carried`.
- [ ] **Step 4: Run** `cargo test --lib topology:: k8s::` — Expected: PASS (all k8s tests too: `create_cluster`'s call changed).
- [ ] **Step 5: Commit** `feat(topology): a tiered pool set, with dedicated masters above five nodes`

### Task 3: Create and save — `src/api.rs`, `src/k8s.rs`

**Files:**
- Modify: `src/api.rs` (`ClusterReq`, `create_cluster`, `save_cluster`, `ROUTES`, new handler `tier_defaults`), `src/k8s.rs` (`CreateOverrides`, `create_cluster`, `RetentionOnCr`/`retention_from`), `frontend/api.jsx` (`tierDefaults` wrapper — the UI uses it in Task 5)

**Interfaces:**
- Consumes: Tasks 1–2.
- Produces:
  - Request: `ClusterReq.tiers: Option<TiersReq>` (`#[serde(default)]`, create only). `TiersReq { hot: TierReq, warm: TierReq, cold: TierReq, days: Lifecycle }`, `TierReq { nodes: u32, memory: String, disk: String, #[serde(default)] cpu: Option<String> }` — `cpu` is the request; the limit is 2 × it.
  - `pub fn parse_tiers(purpose: &str, req: TiersReq) -> Result<(topology::TierSize ×3, tiers::Lifecycle), String>` in `api.rs` (pure): refuses `search`; per tier `nodes ≥ tiers::min_nodes`, `k8s::memory_check` (made `pub(crate)`; 1Gi..62Gi), `disk_check`, `cpu` a valid quantity ≥ 500m; `days.validate()`.
  - `CreateOverrides.tiers: Option<([TierSize; 3], Lifecycle)>`. In `create_cluster`, for a NEW CR only: `Topology::tiered(..)`, annotations `tiers::ANNOTATION = lifecycle.render()`, `retention::ANNOTATION = render_age(total)`, `SOURCE_ANNOTATION = override`. On every apply `tiers::ANNOTATION` is carried like the retention keys (the `carried` closure). A tiered CR saves with `with_hot(.., None)`.
  - `RetentionOnCr.tiers: Option<String>` (raw annotation).
  - `GET /api/tier_defaults` → `tiers::defaults()`; `ROUTES` entry with the same policy as `sizing_presets`.
  - `pub fn tiered_save_rule(before_purpose: &str, purpose: &str, tiered: bool) -> Result<bool, String>` (pure, `api.rs`): `Err` when `tiered && purpose == "search"`; `Ok(true)` = "reset retention to the new purpose's default" only when `!tiered && before_purpose != purpose`.
- [ ] **Step 1: Write the failing tests** (`api.rs` tests)
  - `tiers_are_refused_for_search`, `a_tier_below_its_minimum_nodes_is_refused` (warm 1 → message names `warm` and `2`), `a_disk_beyond_the_ratio_is_refused`, `tier_days_out_of_range_are_refused`, `a_valid_tier_request_parses_with_derived_cpu` (no `cpu` → `cpu_for`; `cpu:"2"` → `("2","4")`).
  - `a_tiered_deployment_cannot_become_search` and `a_tiered_purpose_change_keeps_its_retention` (`tiered_save_rule("observability","security",true) == Ok(false)`; untiered → `Ok(true)`).
  - `the_tier_defaults_route_is_in_the_policy_table` (pattern of the existing route-table test).
  - `k8s.rs`: `a_tiered_create_stamps_lifecycle_and_retention` over the pure annotation builder you extract from `create_cluster` (`fn tier_annotations(lifecycle) -> Map`), asserting `veloxsearch.ai/tiers == "hot=3d,warm=7d,cold=14d"`, `veloxsearch.ai/retention == "24d"`, source `override`.
- [ ] **Step 2: Run** `cargo test --lib api:: k8s::` — Expected: FAIL to compile.
- [ ] **Step 3: Implement.** In `create_cluster` (api): when `req.tiers` is `Some`, a `retention_days` that differs from the tier total is a 400 (`"the tiers set the retention: hot + warm + cold days"`), and `ov.retention` comes from the total. In `save_cluster`: read `retention_of` once, apply `tiered_save_rule`.
- [ ] **Step 4: Run** `cargo test` (whole suite) — Expected: PASS; `cargo clippy --all-targets -- -D warnings` clean.
- [ ] **Step 5: Commit** `feat(api): create a deployment with data tiers; a save keeps them`

### Task 4: Lifecycle and placement in OpenSearch — `src/profiles.rs`, `src/integrations.rs`, `src/api.rs`

**Files:**
- Modify: `src/profiles.rs`, `src/k8s.rs` (the two `profiles::apply` call sites pass `tiers`), `src/api.rs` (`apply_default_retention`, `reset_retention`), `src/integrations.rs:141` (package index templates)

**Interfaces:**
- Consumes: Task 1 (`Lifecycle`, `ANNOTATION`), Task 3 (`RetentionOnCr.tiers`).
- Produces:
  - `profiles::apply(dep, purpose, retention, stamp, tiers: Option<&str>)`. A parseable `tiers` value → tiered policy; else today's flat one.
  - `pub enum Lifecycle { Flat(u32), Tiered(tiers::Lifecycle) }` in `profiles.rs`; `ensure_retention(dep, lifecycle: Lifecycle, stamp, force)`.
  - `fn tiered_policy(l: &tiers::Lifecycle) -> Value` — same `POLICY_ID`, `ism_template`, description `"VeloxSearch purpose-profile retention (<total>d): hot → warm → cold → delete"` (a `fn(&str) -> String` of the total age, so `is_customized` keeps working). States:
    - `hot`: `allocation {require: {temp: hot}, wait_for: false}`, `rollover` (as today) → `warm` at `min_index_age = hot`d
    - `warm`: `allocation {require: {temp: warm}}`, `read_only`, `force_merge {max_num_segments: 1}`, `snapshot` (as today's snapshot state) → `cold` at `hot+warm`d
    - `cold`: `allocation {require: {temp: cold}}` → `delete` at `total`d
    - `delete`: `delete`
  - `fn transition_ages(doc) -> Vec<(String, String)>` — `(state_name, min_index_age)` of every transition in order; `policy_is_current` compares that list (plus patterns) instead of only the delete age.
  - Hot placement when tiered, all idempotent, all in `profiles::apply` before the policy write:
    - `PUT _template/velox-tier-hot` `{index_patterns:["*"], order: 0, settings: {"index.routing.allocation.require.temp": "hot"}}` — legacy, so it composes with Data Prepper's legacy templates and applies wherever no composable template matches.
    - Sweep: `GET _all/_settings/index.routing.allocation.require.temp` (non-hidden), and for every index with no `temp` requirement `PUT <index>/_settings` the hot requirement. Pure `fn untiered_indices(settings: &Value) -> Vec<String>` (skips names starting with `.`).
  - `pub fn pin_hot(template: &mut Value)` in `tiers.rs` (pure): sets `template.settings["index.routing.allocation.require.temp"] = "hot"`, creating `template`/`settings` as needed; `integrations.rs` applies it to each package index template when the CR carries `tiers::ANNOTATION`.
  - `apply_default_retention`: a tiered deployment is skipped with outcome `"tiered"`. `reset_retention`: tiered → 400 `"this deployment's lifecycle comes from its data tiers; it has no default to reset to"`.
- [ ] **Step 1: Write the failing tests** (`profiles.rs`, `tiers.rs`, `api.rs`)
  - `the_tiered_policy_walks_hot_warm_cold_delete`: default lifecycle → states named `hot, warm, cold, delete`; transition ages `3d, 10d, 24d`; hot's first action requires `temp: hot`; warm's actions include `read_only` and `force_merge`; delete has `delete`; `delete_age == "24d"`.
  - `same_total_other_split_is_not_current`: live = `tiered_policy(3/7/14)` → not current for `4/6/14`; current for `3/7/14`.
  - `a_live_policy_with_opensearch_additions_is_current`: take `tiered_policy(DEFAULT)`, add `retry: {count: 3, backoff: "exponential", delay: "1m"}` to every action and top-level `policy_id`, `schema_version`, `last_updated_time` → still current.
  - `a_flat_policy_is_unchanged`: `retention_policy("30d")` output identical to today's (regression guard for untiered deployments).
  - `untiered_indices_lists_only_indices_without_a_temp`: from a sample `_settings` response with `logs-a` (no setting), `logs-b` (`warm`), `.kibana_1` (none) → `["logs-a"]`.
  - `pin_hot_adds_the_requirement_and_keeps_other_settings`: template with `settings.number_of_shards: 1` → both keys present; template without `template` → created.
  - `api.rs`: the skip/refuse rule as a pure fn `retention_action_for(tiered: bool) -> Option<&'static str>` with tests `apply_default_skips_a_tiered_deployment`, `reset_refuses_a_tiered_deployment`.
- [ ] **Step 2: Run** `cargo test --lib profiles:: tiers:: api::` — Expected: FAIL.
- [ ] **Step 3: Implement.** The OTel stack's own policies stay flat (total days) on a tiered deployment; record it as a follow-up (Task 6). Spec 2.0 / Mesh-written templates are not pinned here (the Mesh writes them, not this path); the sweep catches their indices on the next profile apply — follow-up for a periodic sweep.
- [ ] **Step 4: Run** `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check` — Expected: all clean.
- [ ] **Step 5: Commit** `feat(profiles): a tiered lifecycle, and new indices start on the hot tier`

### Task 5: The wizard — `frontend/`

**Files:**
- Modify: `frontend/views_create.jsx`, `frontend/app.jsx` (`createCluster` passes `tiers`), `frontend/api.jsx` (`tierDefaults: () => get("tier_defaults")` if not added in Task 3), `frontend/i18n.jsx` (pt, en, es)

**Interfaces:**
- Consumes: `GET /api/tier_defaults` (Task 3), `ClusterReq.tiers` wire shape (Task 3): `{hot:{nodes,memory,disk,cpu?}, warm:{…}, cold:{…}, days:{hot,warm,cold}}`.

- [ ] **Step 1: Size step.** When `purpose !== "search"`, a toggle `data-testid="tiers-toggle"` ("Data tiers (hot / warm / cold)"). On: the size cards are replaced by a three-row table (hot, warm, cold) with `nodes`, `memory`, `disk`, `CPU` inputs (`tier-<t>-nodes|memory|disk|cpu`). Defaults: nodes = `min_nodes`, memory = the selected preset's memory, disk = memory × `default_ratio` (re-derived while the user has not edited disk), CPU placeholder = derived value. Inline errors for nodes below minimum and disk above `memory × max_ratio`, using the payload's numbers. Below the table, the lifecycle: three day inputs (`tier-days-hot|warm|cold`, defaults 3/7/14) and the total ("indices are deleted after {n} days"). A read-only masters row (`tier-masters`) when the node total is above `masters.above`: "3 dedicated masters, 2Gi each — added because the deployment has more than 5 nodes".
- [ ] **Step 2: Purpose step.** With tiers on, the retention input is disabled and shows the tier total, hint "set by the data tiers". Switching purpose to `search` turns tiers off.
- [ ] **Step 3: Review step and capacity preview.** Review lists each tier (`review-tiers`) and the masters; the capacity bars sum every pool (tiers + masters) instead of `preset × 3`.
- [ ] **Step 4: Submit.** `finish()` → `onCreate({..., tiers})`; `app.jsx` sends `tiers` (null when off) and `retention_days: null` when tiers are on.
- [ ] **Step 5: Verify.** `cd frontend && npm run build` — Expected: builds with no error. Keep every existing `data-testid`; run `tests/journey_check.py` against the live console in Task 6 (it creates an untiered deployment: must still pass).
- [ ] **Step 6: Commit** `feat(wizard): data tiers on the size step`

### Task 6: ADR, docs and the live check

**Files:**
- Modify: `docs/adr/ADR-077-deployment-topology.md` (amendment 1: the tiers annotation, the lifecycle → ISM mapping, hot placement by template + sweep + package templates, masters at create, a save keeps a tiered hot pool's CPU, OTel policies stay flat), `CHANGELOG.md` (`[Unreleased] → Added`), `docs/ARCHITECTURE.md` + `docs/ARCHITECTURE.pt-BR.md` (`tiers.rs` row)

- [ ] **Step 1: Docs** as listed.
- [ ] **Step 2: Live check on the local k3s** (`KUBECONFIG=~/.kube/k3s.yaml`; swap the release binary into the hostPath as in PR2, back up and restore the original, `cmp` it). Check node allocatable first; size the tiers to fit (e.g. memory 1Gi each, disks 2Gi/4Gi/8Gi, masters as fixed).
  - Create a tiered `observability` deployment through `POST /api/create_cluster`. Expected: 4 StatefulSets (`-nodes`, `-warm`, `-cold`, `-masters`), all pods Ready, health green; `_cat/nodeattrs` shows `temp` hot/warm/cold; `_cat/nodes` shows `cluster_manager` only on masters; the CR carries `veloxsearch.ai/tiers` and `retention: 24d`.
  - After the profile applies: `velox-retention` has states hot/warm/cold/delete; `_template/velox-tier-hot` exists; a new test index has `require.temp: hot` and its shards on hot nodes only.
  - A no-change `save_cluster`: `generation` unchanged, no pod restarted.
  - Purpose change to `search` → 400. `reset_retention` → 400.
  - The existing untiered deployment: a no-change save keeps `generation` (regression).
  - `tests/journey_check.py` passes.
  - Delete the tiered test deployment and its PVCs afterwards.
- [ ] **Step 3: Commit** `docs(adr): ADR-077 amendment 1 — tiers at create`
- [ ] **Step 4: Follow-up issues** (English, when the PR is opened): OTel stack policies on a tiered deployment; Mesh / Spec 2.0 templates and a periodic hot-placement sweep; day-2 edit of tier days.
