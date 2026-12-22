# Availability zones — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** On a cluster with more than one server, a new deployment can be spread over N zones (servers), chosen once per deployment, so a shard and its copy never share a server.

**Architecture:** A pure server count (`capacity.rs`) says how many zones the cluster offers. `topology.rs` renders, for a deployment with zones > 1, an env var `node.attr.zone` from the downward API `spec.nodeName` and a hard `topologySpreadConstraints` on every pool; `create_cluster` adds the cluster awareness setting and carries it on saves. The API takes one `zones` value; tier and hot node counts become per zone. The wizard shows the zone choice above the cards.

**Tech Stack:** Rust (axum, kube, serde_json), React 19 SPA, opensearch-k8s-operator 3.0.0, Kubernetes ≥ 1.30 (`minDomains` GA), Python Playwright.

**Spec:** `docs/superpowers/specs/2026-12-20-tier-cards-and-zones-design.md` (Part B; Part A must be merged into the base branch first — plan `docs/superpowers/plans/2026-12-20-tier-cards.md`).

**Branch:** `feat/availability-zones` in a new worktree `/mnt/projetos/teste/veloxsearch-oss-zones`, cut from `feat/topology-tiers` after the tier-cards plan is done. Its PR targets `feat/topology-tiers` until #305 merges, then `develop`. A new English issue (part of #288) is opened with the PR — both need the user's authorization.

## Global Constraints

- Zone = server (Kubernetes node). A server counts when Ready, not cordoned, has no `NoSchedule`/`NoExecute` taint, and — when Longhorn is the storage (`ClusterCapacity.storage` is `Some`) — has a Longhorn node (`NodeCapacity.storage` is `Some`).
- Zones offered: 1 … min(3, servers); no zone control below 2 servers. One choice per deployment, applied to every pool (tiers and dedicated masters).
- Zones multiply: a tier's total = nodes per zone × zones. Tier minimums (hot 3, warm 2, cold 2) apply to totals. "N zones" = at least N servers.
- Defaults: servers ≥ 3 → 3 zones, 1 node per zone for hot and for an added warm/cold; servers < 3 → 1 zone and today's behaviour (request body unchanged).
- Rendered when zones > 1, on every pool: env `{"name": "node.attr.zone", "valueFrom": {"fieldRef": {"fieldPath": "spec.nodeName"}}}`; `topologySpreadConstraints: [{"maxSkew": 1, "topologyKey": "kubernetes.io/hostname", "whenUnsatisfiable": "DoNotSchedule", "minDomains": <zones>, "nodeTaintsPolicy": "Honor", "labelSelector": {"matchLabels": {"opensearch.org/opensearch-cluster": <deployment>, "opensearch.org/opensearch-nodepool": <component>}}}]`; and `spec.general.additionalConfig["cluster.routing.allocation.awareness.attributes"] = "zone"`. Zones = 1 renders exactly today's manifest.
- Zone count read back from the hot pool's `minDomains` (no annotation). Saves carry env/spread as read (ADR-077) and re-insert the awareness key when the CR is zoned.
- Admin only: a tenant scope (`!scope.is_admin()`) asking for zones > 1 gets a 400; `GET /api/cluster_capacity` stays `AdminOnly`.
- Exactly 2 servers and zones > 1: a warning banner on the size step (quorum), never a block.
- Pure module + `k8s.rs` writes; licence header; UI strings in `i18n.jsx` (pt, en, es); commits `git commit -s` + trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **Single-server cluster:** no zone control, `zones` absent from the request, manifest byte-identical to the tier-cards branch. → Task 2 (render with zones 1) and Task 5 (check on the single-server dev k3s).
2. **A Config-tab save of a zoned deployment** whose textarea no longer contains the awareness line must keep `cluster.routing.allocation.awareness.attributes: zone`, or new replicas stop respecting servers. → Task 3.
3. **zones larger than the servers counted at request time** (a server cordoned after the wizard loaded) → 400 naming the server count, nothing applied. → Task 4.
4. **Switching zones in the wizard** recomputes untouched per-zone counts to `ceil(min_nodes / zones)` so the default stays valid (3 → 1 per zone, 2 → 2 per zone, 1 → 3). → Task 5.
5. **Pods and shards on a real multi-server cluster:** every pool spread, `node.attr.zone` = node name, health green, and a primary and its replica on different servers. → Task 6.

---

### Task 1: Count the servers

**Files:**
- Modify: `src/api.rs` (`NodeCapacity.schedulable: bool` with `#[serde(default)]`; `ClusterCapacity.servers: u32` with `#[serde(default)]`)
- Modify: `src/capacity.rs` (fill both; new pure fn; tests)

**Interfaces:**
- Produces: `pub fn servers(nodes: &[NodeCapacity], longhorn: bool) -> u32` in `capacity.rs`; `ClusterCapacity.servers`; `pub async fn cluster_servers() -> Result<u32>` in `capacity.rs` (calls `cluster_capacity()` and returns `.servers`).

- [ ] **Step 1: Failing tests** in `capacity.rs`:

```rust
#[test]
fn servers_counts_ready_schedulable_storage_nodes() {
    let n = |ready, schedulable, storage: bool| NodeCapacity {
        ready, schedulable, storage: storage.then(ResUse::default), ..Default::default()
    };
    let nodes = [n(true, true, true), n(true, true, true), n(false, true, true), n(true, false, true), n(true, true, false)];
    assert_eq!(servers(&nodes, true), 2);
    assert_eq!(servers(&nodes, false), 3); // no Longhorn: storage is not a criterion
}
```

(Derive `Default` on `NodeCapacity` if it lacks it.)

- [ ] **Step 2: Run** `cargo test --lib capacity:: > …/z1.log 2>&1; echo exit=$?` → non-zero.
- [ ] **Step 3: Implement.** `schedulable` = `!spec.unschedulable` and no taint with effect `NoSchedule` or `NoExecute`. `servers` filters `ready && schedulable && (!longhorn || storage.is_some())`. `cluster_capacity` sets `servers` with `longhorn = storage.is_some()`.
- [ ] **Step 4: Run the suite** → `exit=0`.
- [ ] **Step 5: Commit** — `feat(capacity): count the servers a deployment can spread over`.

### Task 2: Render zones on the pools

**Files:**
- Modify: `src/topology.rs`

**Interfaces:**
- Produces: `pub const ZONE_ATTR: &str = "node.attr.zone"`; `pub const AWARENESS: &str = "cluster.routing.allocation.awareness.attributes"`; `pub const MAX_ZONES: u32 = 3`; `Topology::with_zones(self, zones: u32, deployment: &str) -> Topology`; `pub fn zones_of(data: &Value) -> u32` (hot pool's spread `minDomains` on `kubernetes.io/hostname`, else 1).

- [ ] **Step 1: Failing tests:**

```rust
#[test]
fn zones_put_the_server_and_a_hard_spread_on_every_pool() {
    let set = TierSet { hot: size(1), warm: Some(size(1)), cold: None };
    let pools = Topology::tiered(&set).with_zones(3, "logs").render(&json!({}));
    for p in &pools {
        let c = p["component"].as_str().unwrap();
        assert_eq!(p["env"], json!([{ "name": "node.attr.zone", "valueFrom": { "fieldRef": { "fieldPath": "spec.nodeName" } } }]));
        assert_eq!(p["topologySpreadConstraints"], json!([{
            "maxSkew": 1, "topologyKey": "kubernetes.io/hostname", "whenUnsatisfiable": "DoNotSchedule",
            "minDomains": 3, "nodeTaintsPolicy": "Honor",
            "labelSelector": { "matchLabels": { "opensearch.org/opensearch-cluster": "logs", "opensearch.org/opensearch-nodepool": c } }
        }]));
    }
}

#[test]
fn one_zone_renders_as_before() {
    let t = Topology::untiered(3, "5Gi", "2Gi", "500m", "1");
    assert_eq!(t.clone().with_zones(1, "logs").render(&json!({})), t.render(&json!({})));
}

#[test]
fn the_zone_count_reads_back_from_the_hot_pool() {
    let pools = Topology::untiered(3, "5Gi", "2Gi", "500m", "1").with_zones(2, "logs").render(&json!({}));
    assert_eq!(zones_of(&json!({ "spec": { "nodePools": pools } })), 2);
    assert_eq!(zones_of(&json!({ "spec": { "nodePools": [] } })), 1);
}
```

Note: with zones the tiered set above has 2 pools at 1 node per zone; the per-zone multiplication happens in the API (Task 4), not here — `TierSize.nodes` is already the total when it reaches `topology.rs`.

- [ ] **Step 2: Run** → compile errors.
- [ ] **Step 3: Implement.** `Pool` gains a private `zones: Option<(u32, String)>` set by `with_zones` when `zones > 1` on every pool, excluded from `PartialEq`; `Pool::render` adds `env` (appending to an existing `env` without duplicating the name) and `topologySpreadConstraints` only for pools without a `read` (a carried pool is restated as read).
- [ ] **Step 4: Run the suite** → `exit=0`.
- [ ] **Step 5: Commit** — `feat(topology): spread a zoned deployment's pools over servers`.

### Task 3: Create and save a zoned deployment

**Files:**
- Modify: `src/k8s.rs` (`CreateOverrides.zones: u32`, default 1; `create_cluster`; tests)

**Interfaces:**
- Consumes: `Topology::with_zones`, `zones_of`, `AWARENESS` (Task 2).
- Produces: `CreateOverrides.zones`.

- [ ] **Step 1: Failing tests** (follow the existing `create_cluster` manifest tests' fixture style):
  - `a_zoned_create_sets_awareness_and_spreads_every_pool`: new CR with `zones: 3` → `spec.general.additionalConfig["cluster.routing.allocation.awareness.attributes"] == "zone"`, every pool has `minDomains: 3`.
  - `a_save_keeps_awareness_when_the_textarea_drops_it`: existing CR zoned (pools with `minDomains: 3`, awareness set), save with empty `additional_config` → the rendered `general.additionalConfig` still has the awareness key; pools unchanged.
  - `an_unzoned_create_is_unchanged`: `zones: 1` → no awareness key, no `env`, no `topologySpreadConstraints`.
- [ ] **Step 2: Run** → fail.
- [ ] **Step 3: Implement.** New CR: `topology.with_zones(ov.zones, name)`; when `ov.zones > 1` insert `AWARENESS: "zone"` into `general.additionalConfig`. Existing CR: when `zones_of(&existing.data) > 1` and the key is missing from `ov.additional_config`, insert it.
- [ ] **Step 4: Run the suite** → `exit=0`.
- [ ] **Step 5: Commit** — `feat(k8s): zoned deployments get shard awareness, and a save keeps it`.

### Task 4: The create request carries zones

**Files:**
- Modify: `src/api.rs` (`ClusterReq.zones: Option<u32>`, create handler, `parse_tiers`, tests)

**Interfaces:**
- Consumes: `capacity::cluster_servers` (Task 1), `CreateOverrides.zones` (Task 3), `parse_tiers` / `hot_only_nodes_check` from the tier-cards plan.
- Produces: `pub fn zones_check(zones: Option<u32>, servers: u32, admin: bool) -> Result<u32, String>`; `parse_tiers(purpose: &str, req: TiersReq, zones: u32) -> Result<(TierSet, Lifecycle), String>` (tier `nodes` = per zone; totals checked against minimums).

- [ ] **Step 1: Failing tests:**

```rust
#[test]
fn zones_are_bounded_by_the_servers_and_admin_only() {
    assert_eq!(zones_check(None, 1, true), Ok(1));
    assert_eq!(zones_check(Some(3), 3, true), Ok(3));
    assert!(zones_check(Some(3), 2, true).unwrap_err().contains("2 servers"));
    assert!(zones_check(Some(4), 5, true).unwrap_err().contains("at most 3"));
    assert!(zones_check(Some(0), 3, true).is_err());
    assert!(zones_check(Some(2), 3, false).unwrap_err().contains("administrator"));
    assert_eq!(zones_check(Some(1), 3, false), Ok(1));
}

#[test]
fn tier_nodes_are_per_zone() {
    // hot 1 per zone × 3 = 3, cold 1 × 3 = 3
    let (set, _) = parse_tiers("observability", req(None, Some(tier_req(1, "2Gi", "1024Gi")), false, true), 3).unwrap();
    assert_eq!(set.hot.nodes, 3);
    assert_eq!(set.cold.unwrap().nodes, 3);
    // cold 1 per zone × 1 = 1 < 2
    assert!(parse_tiers("observability", req(None, Some(tier_req(1, "2Gi", "1024Gi")), false, true), 1).is_err());
}
```

(The `req` helper's hot `tier_req(3, …)` gives 9 hot nodes at 3 zones; use a hot of 1 in this test.)

- [ ] **Step 2: Run** → fail.
- [ ] **Step 3: Implement.** Create handler: when `req.zones` is `Some(z)` with `z > 1`, `servers = capacity::cluster_servers().await` (500 on error); else `servers = 1`. `zones = zones_check(req.zones, servers, scope.is_admin())?` (400). Tiered: `parse_tiers(.., zones)`. Hot-only: when `zones > 1`, `nodes` is required (400 `"nodes per zone is required with zones"`), replicas = nodes × zones; `hot_only_nodes_check` on the total. Set `ov.zones = zones`.
- [ ] **Step 4: Run** suite, clippy `-D warnings`, fmt (files + `exit=`) → three `exit=0`.
- [ ] **Step 5: Commit** — `feat(api): create a deployment spread over zones`.

### Task 5: The zone choice in the wizard

**Files:**
- Modify: `frontend/views_create.jsx`, `frontend/views_create_tiers.jsx`, `frontend/i18n.jsx`, `frontend/styles.css`
- Modify: `tests/tier_cards_check.py` (zone assertions with a routed `cluster_capacity`)

**Interfaces:**
- Consumes: `capacity.servers` (Task 1, already in the `cluster_capacity` response the app loads for admins); wire field `zones`.
- Produces: `zonesOffered(capacity) -> number` (0 = no control) in `views_create_tiers.jsx`; per-zone helpers take `zones`.

- [ ] **Step 1: Failing checks** in `tests/tier_cards_check.py`, using `page.route("**/api/cluster_capacity", …)` to fetch the real response and fulfil it with `servers` overridden:
  - `servers: 1` → no `[data-testid^=zones-]`; default body has no `zones` key (or `zones` null) and `nodes == ""`.
  - `servers: 3` → `zones-3` checked by default; hot total shows 3 nodes; default body `zones == 3`, `nodes == "1"`; add cold → `tiers.cold.nodes == 1` (per zone); choose `zones-1` → hot per zone becomes 3 and cold 2.
  - `servers: 2` → `zones-3` absent; choosing `zones-2` shows `[data-testid=zones-quorum]`.
- [ ] **Step 2: Run** on the dev k3s (staged build of this branch) → FAIL.
- [ ] **Step 3: Implement.** Zone radios (`zones-<n>`, n = 1…offered) under the "OpenSearch" title with the hint "espalhado em pelo menos {n} servidores"; default per the Global Constraints; on change, every per-zone count the person has not edited becomes `ceil(min_nodes / zones)` (hot 3, warm 2, cold 2); card totals and the capacity preview multiply by zones; `zones-quorum` banner when `servers === 2 && zones > 1`; payload `zones` only when offered (servers ≥ 2), and hot `nodes` = per zone when zones > 1.
- [ ] **Step 4: Build, stage, run** `tests/tier_cards_check.py` → PASS and `tests/journey_check.py` → PASS (single-server: unchanged path). Restore the original binary/SPA afterwards.
- [ ] **Step 5: Commit** — `feat(wizard): choose how many servers a deployment spreads over`.

### Task 6: A real multi-server check, and docs

**Files:**
- Modify: `docs/adr/ADR-077-deployment-topology.md` (amendment 2 — zones), `docs/adr/README.md`, `CHANGELOG.md`, `docs/ARCHITECTURE.md` + `.pt-BR.md` if a module row changes

- [ ] **Step 1: Scratch multi-server cluster.** Install the `k3d` binary user-locally (`~/.local/bin`), create `k3d cluster create zones --agents 3` with its own kubeconfig file (`k3d kubeconfig write zones`); **never** `~/.kube/config`, never the full installer. Apply the vendored operator (`deploy/bootstrap/operator.yaml`, cert-manager first as the bootstrap does). Storage: k3d's `local-path`.
- [ ] **Step 2: Apply a rendered zoned CR.** Add an `#[ignore]` test `dump_zoned_cr` in `k8s.rs` (pattern of `otel_stack::dump_manifests`) that prints the `OpenSearchCluster` manifest for a hot 1 per zone + warm 1 per zone, zones 3, deployment `zones-probe`, without cluster calls; `cargo test -- --ignored --nocapture dump_zoned_cr | kubectl apply -f -` against the k3d kubeconfig (admin credentials Secret created by hand as the operator needs).
- [ ] **Step 3: Verify.** Each pool's pods on 3 different nodes; `_cat/nodeattrs?v&h=node,attr,value` shows `zone` = node name; `_cluster/settings?include_defaults` shows awareness `zone`; an index with 1 replica has primary and replica on different `zone` values (`_cat/shards`); health green. Cordon one agent and confirm a new 4th pod stays Pending with the `minDomains` reason only when fewer than 3 eligible nodes remain. Delete the k3d cluster afterwards.
- [ ] **Step 4: Docs** — ADR-077 amendment 2 (the decision, the env/downward-API choice and the two rejected options, admin-only, the 2-server warning), CHANGELOG line.
- [ ] **Step 5: Commit** — `docs(adr): ADR-077 amendment 2 — availability zones`.
