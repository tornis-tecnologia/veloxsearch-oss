# Multi-pool topology model (PR 2) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give a deployment's OpenSearch node pools a pure, typed model (`src/topology.rs`) and make every reader and writer of `spec.nodePools` work with more than one pool, without changing anything a legacy (single `nodes` pool) deployment renders or shows.

**Architecture:** `topology.rs` is pure (the `provisioning.rs` / `upgrade.rs` shape): it parses the pools from a CR, renders them back, and answers "which pool is this pod in". `k8s.rs` keeps every cluster call. The save path (`create_cluster`) stops building one literal pool and builds the topology instead: a new deployment gets the legacy one-pool topology, and an existing one is read from its CR, its hot pool edited by the form, and every other pool carried as it is. That carry is what later PRs need: today a save would prune any second pool.

**Tech Stack:** Rust 2021, axum, kube-rs, serde_json; inline `#[cfg(test)]` modules.

**Spec:** `docs/superpowers/specs/2026-12-18-topology-and-admin-password-design.md` (sections "Design" and "PRs" item 2).

## Global Constraints

- No behaviour change: a CR with one `nodes` pool renders the same `spec.nodePools` value as before this PR (`serde_json::Value` equality with the pre-PR `node_pool(...)` output), and the UI shows the same numbers.
- Pool component names, fixed: `nodes` (hot / default data pool, never renamed), `warm`, `cold`, `masters`, `ml`, `coord`. Dashboards stays `spec.dashboards`, not a pool.
- Legacy roles: `["cluster_manager", "data", "ingest"]`, in that order.
- No `jvm` field on any pool (ADR-035); memory request = limit.
- Persistence comes from `node_persistence(longhorn_sc)` for every pool (ADR-031/061).
- ADR number: **ADR-077**. ADR-076 is taken on branch `feat/integration-install-contract`.
- Every new file starts with the two-line copyright/SPDX header. Register the module like its pure neighbours: `#[cfg(feature = "ssr")] pub mod topology;` in `src/lib.rs` (only ssr code uses it).
- Never add a `&str`-taking escape hatch to the K8s layer; the new readers take `&Deployment` or the CR's `data` as they do today.
- Commits signed off (DCO): `git commit -s`.

## Review Focus

1. Saving an existing deployment that has a second pool (`ml`, `warm`, …) must keep that pool, its replicas, disk, resources and roles: the server-side apply would otherwise prune it.
2. A CR whose pools carry a component this code does not know (hand-written) must make the save refuse with a clear error, never silently drop the pool.
3. A save must carry the restart stamp of every pool, not only the first: pruning one is a new pod template, i.e. an unasked rolling restart of that pool.
4. Pod-name matching must not claim another deployment's pods: `abc` must not match `abc-ml-nodes-0` (deployment `abc-ml`) nor `abc-nodes-nodes-0` (deployment `abc-nodes`).
5. Status during a create, when a pool's StatefulSet does not exist yet, must count that pool as 0 ready and its spec replicas as desired, never as settled.

---

### Task 1: `src/topology.rs` — the pure model, plus ADR-077

**Files:**
- Create: `src/topology.rs`
- Modify: `src/lib.rs` (register the module next to `provisioning`)
- Create: `docs/adr/ADR-077-deployment-topology.md`
- Modify: `docs/adr/README.md` (index row after ADR-075), `CLAUDE.md` (module table row)

**Interfaces:**
- Produces:
  - `pub enum PoolKind { Hot, Warm, Cold, Masters, Ml, Coord }` with `pub const ALL: [PoolKind; 6]` (in that order), `pub fn component(self) -> &'static str`, `pub fn from_component(c: &str) -> Option<PoolKind>`.
  - `pub const LEGACY_ROLES: [&str; 3] = ["cluster_manager", "data", "ingest"];`
  - `#[derive(Clone, Debug, PartialEq, Eq)] pub struct Pool { pub kind: PoolKind, pub replicas: u32, pub disk: String, pub memory: String, pub cpu_request: String, pub cpu_limit: String, pub roles: Vec<String> }`
  - `impl Pool { pub fn render(&self, persistence: &serde_json::Value) -> serde_json::Value }` — the exact shape `k8s::node_pool` renders today, `component` from `kind`, `roles` from the field.
  - `#[derive(Clone, Debug, PartialEq, Eq)] pub struct Topology { pools: Vec<Pool> }` (private field; invariant: exactly one `Hot` pool, components unique, kept in `PoolKind::ALL` order).
  - `impl Topology`:
    - `pub fn legacy(replicas: u32, disk: &str, memory: &str, cpu_request: &str, cpu_limit: &str) -> Topology` — one `Hot` pool, `LEGACY_ROLES`.
    - `pub fn from_cr(data: &serde_json::Value) -> anyhow::Result<Option<Topology>>` — reads `/spec/nodePools`. `Ok(None)` when the array is absent or empty. `Err` on an unknown component, a duplicate component, or pools without a `nodes` one. Missing `roles` reads as `LEGACY_ROLES`; missing numbers/strings read as `0` / `""`.
    - `pub fn with_hot(self, replicas: u32, disk: &str, memory: &str, cpu_request: &str, cpu_limit: &str) -> Topology` — replaces those five fields on the hot pool, keeps its roles and every other pool.
    - `pub fn hot(&self) -> &Pool`, `pub fn pools(&self) -> &[Pool]`.
    - `pub fn render(&self, persistence: &serde_json::Value) -> Vec<serde_json::Value>` — `ALL` order, hot first.
    - `pub fn desired_nodes(&self) -> u32` — sum of replicas.
  - Lenient readers for status paths (never fail):
    - `pub fn hot_pool(data: &serde_json::Value) -> Option<&serde_json::Value>` — the pool with component `nodes`, else the first pool.
    - `pub fn spec_pools(data: &serde_json::Value) -> Vec<(String, u32)>` — `(component, replicas)` of every pool as written, unknown components included.
  - `pub fn pool_of_pod(deployment: &str, pod: &str) -> Option<PoolKind>` — `pod` must be exactly `{deployment}-{component}-{digits}` with a known component.

- [ ] **Step 1: Write the failing tests** (in `src/topology.rs` `mod tests`):

```rust
#[test]
fn legacy_topology_renders_the_pre_topology_pool() {
    let persistence = json!({ "pvc": { "accessModes": ["ReadWriteOnce"], "storageClass": "longhorn" } });
    let pools = Topology::legacy(3, "10Gi", "2Gi", "500m", "1").render(&persistence);
    assert_eq!(pools, vec![json!({
        "component": "nodes", "replicas": 3, "diskSize": "10Gi",
        "roles": ["cluster_manager", "data", "ingest"],
        "resources": { "requests": { "memory": "2Gi", "cpu": "500m" },
                       "limits":   { "memory": "2Gi", "cpu": "1" } },
        "persistence": persistence,
    })]);
    assert!(pools[0].get("jvm").is_none());
}

#[test]
fn a_rendered_topology_reads_back_equal() // legacy, and hot + ml + warm: from_cr(&json!({"spec":{"nodePools": t.render(&p)}})) == Ok(Some(t))

#[test]
fn a_save_edits_the_hot_pool_and_carries_the_others() {
    // CR with nodes (3, roles [data, ingest]) + ml (2, 8Gi, roles ["ml"]).
    // with_hot(5, "40Gi", "4Gi", "1", "2"): hot has 5/40Gi/4Gi/1/2 and STILL roles [data, ingest];
    // ml pool equal to what was read.
}

#[test]
fn unknown_or_duplicate_components_or_no_hot_pool_are_refused() {
    // [{nodes},{data}] -> Err containing "data"; [{nodes},{nodes}] -> Err; [{ml}] -> Err containing "nodes"
}

#[test]
fn no_pools_is_none_not_an_error() // absent nodePools and [] -> Ok(None)

#[test]
fn missing_roles_read_as_the_legacy_roles()

#[test]
fn pools_render_in_a_fixed_order() // built from a CR listing coord, nodes, warm -> rendered components ["nodes","warm","coord"]

#[test]
fn desired_nodes_sums_every_pool() // nodes 3 + masters 3 + ml 2 == 8

#[test]
fn pod_names_map_to_their_pool_and_never_to_a_neighbour_deployment() {
    assert_eq!(pool_of_pod("abc", "abc-nodes-0"), Some(PoolKind::Hot));
    assert_eq!(pool_of_pod("abc", "abc-ml-12"), Some(PoolKind::Ml));
    assert_eq!(pool_of_pod("abc", "abc-ml-nodes-0"), None);     // deployment abc-ml
    assert_eq!(pool_of_pod("abc", "abc-nodes-nodes-0"), None);  // deployment abc-nodes
    assert_eq!(pool_of_pod("abc", "abc-dashboards-7f9c-x2"), None);
    assert_eq!(pool_of_pod("abc", "abc-nodes-"), None);
    assert_eq!(pool_of_pod("abc", "abcd-nodes-0"), None);
}

#[test]
fn lenient_readers_never_fail() // hot_pool picks "nodes" even when not first; falls back to first; None on no pools; spec_pools keeps unknown components
```

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test topology::`
Expected: FAIL to compile (`topology` module / items not found).

- [ ] **Step 3: Implement the items in the Interfaces block in `src/topology.rs`**, register `#[cfg(feature = "ssr")] pub mod topology;` in `src/lib.rs` with a one-paragraph comment citing ADR-077. Module doc-comment: why pools are typed, why `nodes` is never renamed (new StatefulSet = full data move), why the save carries non-hot pools (SSA prunes), the operator facts from the spec's "Constraints" section that later PRs rely on.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test topology::`
Expected: PASS, 10 tests.

- [ ] **Step 5: Write ADR-077** (`docs/adr/ADR-077-deployment-topology.md`, status *proposed*, same headings as ADR-075): context (one pool, `nodePools[0]` readers), decision (the pool set and names, `nodes` = hot forever, typed model in `topology.rs`, save carries non-hot pools, tiers via `node.attr.temp` + ISM delete at end of cold, masters rule >5 nodes ⇒ 3 dedicated, never 2), consequences (operator drain on pool removal, PVCs left behind, day-2 intents gated on settled), the six PRs. Add the README index row and the CLAUDE.md module-table row (`topology.rs` — pure pool model: parse/render `spec.nodePools`, pod → pool, ADR-077).

- [ ] **Step 6: Commit**

```bash
git add src/topology.rs src/lib.rs docs/adr/ADR-077-deployment-topology.md docs/adr/README.md CLAUDE.md docs/superpowers
git commit -s -m "feat(topology): a pure model of a deployment's node pools (ADR-077)"
```

### Task 2: the write path — create/save renders the topology

**Files:**
- Modify: `src/k8s.rs` — `node_pool` (~924, removed), `create_cluster` (~1028–1215), `cluster_spec` (~1241), `carry_restart_stamps` (~2198), `restart_wait_secs` (~2233), `validate_disk_resize` (~677), tests (~10175, ~10270–10400)

**Interfaces:**
- Consumes: Task 1's `Topology::{legacy, from_cr, with_hot, render, hot}`, `topology::hot_pool`.
- Produces: `fn cluster_spec(name: &str, general: Value, dashboards: Value, node_pools: Vec<Value>) -> Value`; `fn carry_restart_stamps(spec: &mut Value, existing: Option<&Value>)` (same signature, per-pool behaviour); `fn hot_disk_of(data: &Value) -> Option<&str>` (pure, used by `validate_disk_resize`).

- [ ] **Step 1: Write the failing tests** (k8s.rs `mod tests`):

```rust
#[test]
fn a_save_keeps_every_pool_the_cr_has() {
    // existing CR: nodes(3,"30Gi","4Gi") + ml(2,"10Gi","8Gi",roles ["ml"])
    // topology = Topology::from_cr(&cr).unwrap().unwrap().with_hot(4, "30Gi", "4Gi", "500m", "2");
    // spec = cluster_spec("prod", general, dashboards, topology.render(&node_persistence(true)));
    // spec["nodePools"] has 2 pools; [0].replicas == 4; [1] == the ml pool rendered from the CR.
}

#[test]
fn a_save_carries_each_pools_own_restart_stamp() {
    // existing CR: nodes stamped "2026-12-01T00:00:00Z", ml stamped "2026-12-02T00:00:00Z"
    // after carry_restart_stamps on a fresh spec with both pools: each pool keeps ITS stamp,
    // matched by component, not position (render the spec with ml first to prove it).
}

#[test]
fn the_disk_guard_reads_the_hot_pool_wherever_it_sits() {
    // CR pools [ml(diskSize "10Gi"), nodes(diskSize "30Gi")] -> hot_disk_of == Some("30Gi")
}
```

Rewrite the four existing tests that call `node_pool(...)` (`every_apply_turns_on_the_smart_scaler`, the restart tests at ~10270/~10356, `node_pool_delegates_heap_to_the_operator`) to build pools with `Topology::legacy(...).render(&node_persistence(true))`; their assertions stay as they are.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test k8s::tests::a_save_`
Expected: FAIL to compile (`cluster_spec` arity, `hot_disk_of` missing).

- [ ] **Step 3: Implement.**
  - `create_cluster`: after `existing` is read, `let topology = match existing.as_ref().map(|o| Topology::from_cr(&o.data)).transpose()?.flatten() { Some(t) => t.with_hot(replicas, &disk, &mem, s.cpu_req, s.cpu_lim), None => Topology::legacy(replicas, &disk, &mem, s.cpu_req, s.cpu_lim) };` and pass `topology.render(&node_persistence(longhorn_sc))` to `cluster_spec`. A `from_cr` error is returned with context `"reading the deployment's node pools"` **before** anything is written. Note: `existing` is read after `ensure_admin_secret` today; move the `from_cr` check so it happens before the first write of an existing deployment (read `existing` earlier, right after `ensure_namespace_exists`), keeping the rest of the order.
  - Delete `node_pool`; move its doc-comment (ADR-035 rationale) onto `Pool::render`.
  - `carry_restart_stamps`: for each pool in the new spec, copy the stamp of the CR pool with the same `component`; Dashboards unchanged.
  - `restart_wait_secs`: the newest parseable stamp over all pools.
  - `validate_disk_resize`: use `hot_disk_of(&obj.data)`, which reads `topology::hot_pool(data)?.get("diskSize")`.

- [ ] **Step 4: Run the k8s and topology tests**

Run: `cargo test k8s:: 2>&1 | tail -5`
Expected: `test result: ok.` 0 failed.

- [ ] **Step 5: Commit**

```bash
git add src/k8s.rs src/topology.rs
git commit -s -m "feat(topology): a save keeps every node pool the deployment has"
```

### Task 3: the read path — status and pod lookups over every pool

**Files:**
- Modify: `src/k8s.rs` — `status_from` (~3247 spec read, ~3343 StatefulSet read, ~3424 `target_nodes`), `node_pool_age_secs` (~3893), #27 remediation pod list (~4310), `pod_restarts` (~4963), `node_pod_block_in` (~5022)
- Modify: `src/activity.rs` doc-comments at ~388, ~578, ~906 (wording only: "the sum of `spec.nodePools[*].replicas`"); `frontend/api.jsx:380` comment likewise

**Interfaces:**
- Consumes: `topology::{hot_pool, spec_pools, pool_of_pod}`.
- Produces: `fn sum_pool_status(per_pool: &[Option<(i32, i32, i32)>]) -> (i32, i32, i32)` (pure; `None` = StatefulSet absent, counts as zeros).

- [ ] **Step 1: Write the failing tests:**

```rust
#[test]
fn status_sums_every_pools_statefulset_and_a_missing_one_counts_zero() {
    assert_eq!(sum_pool_status(&[Some((3, 3, 3)), None, Some((1, 2, 2))]), (4, 5, 5));
    assert_eq!(sum_pool_status(&[]), (0, 0, 0));
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test sum_pool_status`
Expected: FAIL to compile (`sum_pool_status` not found).

- [ ] **Step 3: Implement.**
  - `status_from`: the edit-form fields (`replicas`, `disk`, `memory`, `heap`) read `topology::hot_pool(&obj.data)`; the StatefulSet read loops over `spec_pools(&obj.data)` (falling back to `[("nodes", 0)]` when empty) reading `{name}-{component}`, summed with `sum_pool_status`; `target_nodes` is the sum of `spec_pools` replicas when > 0, else the summed StatefulSet desired.
  - The four pod-prefix sites use `topology::pool_of_pod(name, pod).is_some()` instead of `starts_with("{name}-nodes-")`. Keep the #27 remediation's own comment about node names being pod names.

- [ ] **Step 4: Run the whole suite, clippy and fmt**

Run: `cargo test 2>&1 | grep "test result" ; cargo clippy --all-targets -- -D warnings 2>&1 | tail -2 ; cargo fmt --check && echo FMT-OK`
Expected: every `test result: ok.`, 0 failed; clippy clean; `FMT-OK`.

- [ ] **Step 5: Commit**

```bash
git add src/k8s.rs src/activity.rs frontend/api.jsx
git commit -s -m "feat(topology): status and pod lookups count every node pool"
```

### Task 4: live read-only check — real CRs render back unchanged

**Files:**
- Modify: `src/topology.rs` (one `#[ignore]` test)

- [ ] **Step 1: Add the ignored test** `live_crs_render_back_identically`: reads the file named by `VELOX_TOPOLOGY_CRS` (a `kubectl get opensearchclusters -A -o json` list), and for each item asserts `Topology::from_cr(&item)?.unwrap().render(&item_persistence)` equals `item.spec.nodePools` with each pool's `annotations` and any legacy `jvm` removed (a save already drops `jvm` today, ADR-035, so it is not a regression), where `item_persistence` is the first pool's own `persistence`. Doc-comment says how to produce the file and that it never writes.

- [ ] **Step 2: Dump the dev cluster's CRs (read-only) and run it**

Run: `KUBECONFIG=~/.kube/k3s.yaml kubectl get opensearchclusters -A -o json > $SCRATCH/crs.json && VELOX_TOPOLOGY_CRS=$SCRATCH/crs.json cargo test live_crs_render_back_identically -- --ignored`
Expected: PASS for every CR on the k3s host (never `~/.kube/config`). A failure names the CR and the differing pool: that is a real byte-identity break to fix in Task 2, not in the test.

- [ ] **Step 3: Commit**

```bash
git add src/topology.rs
git commit -s -m "test(topology): check real CRs render back unchanged"
```
