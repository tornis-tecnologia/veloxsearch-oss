# Tier cards: hot always, warm and cold optional — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The wizard's size step becomes ECE-style cards — hot always on, warm and cold each added on demand — and the backend accepts any of hot, hot+warm, hot+cold, hot+warm+cold, with the masters rule extended to hot-only deployments above 5 nodes.

**Architecture:** `tiers::Lifecycle` gets optional warm/cold days; `profiles.rs` builds ISM states only for present tiers; `topology.rs` builds the pool set from a `TierSet` with optional warm/cold, and a new `Topology::untiered` adds dedicated masters to a hot-only create above 5 nodes. `api::parse_tiers` checks tier/days presence. The wizard replaces the tiers toggle and table with cards (`views_create_tiers.jsx`). Part A of the spec; zones (Part B) are a separate plan.

**Tech Stack:** Rust (axum, kube, serde_json), React 19 SPA, OpenSearch ISM, opensearch-k8s-operator 3.0.0, Python Playwright for the e2e check.

**Spec:** `docs/superpowers/specs/2026-12-20-tier-cards-and-zones-design.md` (Part A). Also read `docs/superpowers/plans/2026-12-18-topology-tiers.md` (what #305 built) and `docs/adr/ADR-077-deployment-topology.md` (amendment 1).

**Branch:** `feat/topology-tiers` (worktree `/mnt/projetos/teste/veloxsearch-oss-tiers`), adding commits to PR #305. Pushing needs the user's authorization.

## Global Constraints

- Hot always present; warm and cold each optional. A *tiered* deployment = hot + at least one of warm/cold. Hot alone is **untiered**: today's legacy path, flat ADR-062 retention, no `temp` attribute.
- `search` purpose: hot card only, no add buttons, `tiers` refused server-side (ADR-028) — unchanged.
- Days: hot and each present tier ≥ 1; total ≤ `retention::MAX_DAYS` (3650); index deleted at the end of the last present tier. Defaults when added: hot 3, warm 7, cold 14.
- Annotation `veloxsearch.ai/tiers` lists present tiers in order hot, warm, cold: `hot=3d,warm=7d`, `hot=3d,cold=14d`, `hot=3d,warm=7d,cold=14d`. Hot alone, or anything else, parses as "not tiered".
- The read-only, force-merge (1 segment) and snapshot actions run on entering the **first** non-hot tier (warm if present, else cold).
- Minimum nodes per tier total: hot 3, warm 2, cold 2. Ratios unchanged (hot 16/32, warm 128/256, cold 512/1500); hot ratio rules apply only when tiered.
- Masters rule: more than 5 OpenSearch nodes ⇒ 3 dedicated masters (2Gi / 5Gi), `cluster_manager` leaves the data pools. Applies to tiered and, new, to a hot-only **create** above 5 nodes. An existing deployment's save never adds masters.
- Default path (press *Next* on every step, any purpose): the `create_cluster` request body is byte-identical to today's — `nodes: ""`, `tiers: null`, `size: "small"`.
- Warm/cold size ladder: memory 2, 4, 8, 16, 32 GiB; disk = memory × tier default ratio; CPU from `tiers::cpu_for`.
- Hot size select: presets `small` / `medium` / `large` (values from `SIZES`) plus *Personalizado* = today's advanced block (memory, disk, extra config) plus a CPU field shown only when tiered.
- Test hooks: add `tier-card-<t>`, `tier-add-<t>`, `tier-remove-<t>`, `tier-<t>-size`, `tier-<t>-per-zone`, `tier-<t>-total`, `tier-days-<t>`, `tier-masters`, `tier-days-total`; keep `wizard-next`, `create-submit`, `review-tiers`, `size-advanced`; remove `tiers-toggle`, `tiers-editor`.
- Pure module + `k8s.rs` writes; licence header on new files; UI strings in `i18n.jsx` (pt, en, es; pt uses "nós"); commits `git commit -s` with trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **A tiered deployment created by #305's three-tier shape** (annotation `hot=3d,warm=7d,cold=14d`) must still parse, render and produce the same policy — test-only deployments exist on the dev k3s. → Task 1 keeps the three-tier tests green unchanged.
2. **Removing a tier in the wizard after editing its days** must drop those days from the payload, or the server answers 400 "days for an absent tier". → Task 4 e2e check removes warm and inspects the request body.
3. **Hot-only create with 6+ nodes** must get masters; a hot-only create with 3–5 nodes must render byte-identically to `Topology::legacy`. → Task 2.
4. **hot + cold = 5 nodes** (3 + 2) gets no masters and keeps `cluster_manager` on hot; hot + cold with 4 hot (6 total) gets masters. → Task 2.
5. **The default path's request body** is unchanged for every purpose, including `search`. → Task 4 e2e check.

---

### Task 1: Optional warm/cold in the lifecycle and the ISM policy

**Files:**
- Modify: `src/tiers.rs` (`Lifecycle`, its tests)
- Modify: `src/profiles.rs` (`tiered_policy`, its tests)

**Interfaces:**
- Produces: `pub struct Lifecycle { pub hot: u32, pub warm: Option<u32>, pub cold: Option<u32> }` with `#[serde(default, skip_serializing_if = "Option::is_none")]` on warm/cold; `Lifecycle::DEFAULT` = hot 3, warm `Some(7)`, cold `Some(14)`; `pub fn tiers(&self) -> Vec<(Tier, u32)>` (present tiers in order, hot first); `total`, `validate`, `render`, `parse` keep their signatures.

- [ ] **Step 1: Write the failing tests** in `src/tiers.rs`:

```rust
#[test]
fn a_lifecycle_may_skip_warm_or_cold() {
    let hc = Lifecycle { hot: 3, warm: None, cold: Some(14) };
    assert_eq!(hc.render(), "hot=3d,cold=14d");
    assert_eq!(Lifecycle::parse("hot=3d,cold=14d"), Some(hc));
    assert_eq!(hc.total(), 17);
    let hw = Lifecycle { hot: 3, warm: Some(7), cold: None };
    assert_eq!(Lifecycle::parse("hot=3d,warm=7d"), Some(hw));
    assert_eq!(hw.tiers(), vec![(Tier::Hot, 3), (Tier::Warm, 7)]);
}

#[test]
fn hot_alone_is_not_a_lifecycle() {
    assert_eq!(Lifecycle::parse("hot=3d"), None);
    let e = Lifecycle { hot: 3, warm: None, cold: None }.validate().unwrap_err();
    assert!(e.contains("warm or cold"), "{e}");
}

#[test]
fn absent_tiers_are_absent_on_the_wire() {
    let l: Lifecycle = serde_json::from_str(r#"{"hot":3,"cold":14}"#).unwrap();
    assert_eq!(l, Lifecycle { hot: 3, warm: None, cold: Some(14) });
    assert_eq!(serde_json::to_string(&l).unwrap(), r#"{"hot":3,"cold":14}"#);
    assert!(Lifecycle { hot: 3, warm: Some(0), cold: None }.validate().is_err());
}
```

And in `src/profiles.rs`:

```rust
#[test]
fn hot_then_cold_merges_on_entering_cold() {
    let p = tiered_policy(&Lifecycle { hot: 3, warm: None, cold: Some(14) });
    let names: Vec<_> = p["policy"]["states"].as_array().unwrap().iter()
        .map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["hot", "cold", "delete"]);
    let cold = &p["policy"]["states"][1];
    assert!(cold["actions"].to_string().contains("force_merge"));
    assert!(cold["actions"].to_string().contains("read_only"));
    assert_eq!(p["policy"]["states"][0]["transitions"][0]["state_name"], "cold");
    assert_eq!(p["policy"]["states"][0]["transitions"][0]["conditions"]["min_index_age"], "3d");
    assert_eq!(cold["transitions"][0]["conditions"]["min_index_age"], "17d");
}

#[test]
fn hot_then_warm_deletes_after_warm() {
    let p = tiered_policy(&Lifecycle { hot: 3, warm: Some(7), cold: None });
    let warm = &p["policy"]["states"][1];
    assert_eq!(warm["name"], "warm");
    assert_eq!(warm["transitions"][0]["state_name"], "delete");
    assert_eq!(warm["transitions"][0]["conditions"]["min_index_age"], "10d");
}
```

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test --lib tiers:: profiles:: 2>&1 | tail -20` (redirect to a file and check the exit code: `rtk` hides failures)
Expected: compile errors (`warm` is `u32`, `tiers()` missing).

- [ ] **Step 3: Implement.** `validate` errors: `"add a warm or cold tier: hot alone is not tiered"` when both absent; per-tier `"{t} tier: an index spends at least 1 day in each tier"`. `parse` accepts present keys once each, requires `hot` and validates. `tiered_policy` walks `l.tiers()`: each state allocates its `temp`; hot keeps the rollover; the first non-hot state carries `read_only`, `force_merge` 1, `snapshot`; every state transitions to the next present tier at the cumulative age, the last to `delete` at `total`. Fix every other compile error from the type change (`k8s.rs`, `api.rs` tests building `Lifecycle`) by wrapping in `Some(..)`. The existing three-tier tests (including the exact flat-policy regression `a_flat_policy_is_unchanged` and the three-tier policy test) must pass **unchanged**.

- [ ] **Step 4: Run the whole suite**

Run: `cargo test --lib > /tmp/claude-1000/s/950478631379/scratchpad/t1.log 2>&1; echo exit=$?`
Expected: `exit=0`.

- [ ] **Step 5: Commit**

```bash
git add src/tiers.rs src/profiles.rs src/k8s.rs src/api.rs
git commit -s -m "feat(tiers): warm and cold are each optional in the lifecycle" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 2: Pool sets with optional tiers, and masters on a large hot-only create

**Files:**
- Modify: `src/topology.rs` (`Topology::tiered`, new `TierSet`, new `Topology::untiered`, tests)
- Modify: `src/k8s.rs` (`CreateOverrides.tiers`, the topology match in `create_cluster`, tests)

**Interfaces:**
- Consumes: `tiers::Lifecycle` (Task 1).
- Produces: `pub struct TierSet { pub hot: TierSize, pub warm: Option<TierSize>, pub cold: Option<TierSize> }` with `pub fn nodes(&self) -> u32`; `Topology::tiered(set: &TierSet) -> Topology`; `Topology::untiered(replicas: u32, disk: &str, memory: &str, cpu_request: &str, cpu_limit: &str) -> Topology`; `CreateOverrides.tiers: Option<(TierSet, Lifecycle)>`.

- [ ] **Step 1: Write the failing tests** in `src/topology.rs`:

```rust
#[test]
fn hot_and_cold_at_five_nodes_keep_cluster_manager_on_hot() {
    let t = Topology::tiered(&TierSet { hot: size(3), warm: None, cold: Some(size(2)) });
    let kinds: Vec<_> = t.pools().iter().map(|p| p.kind).collect();
    assert_eq!(kinds, [PoolKind::Hot, PoolKind::Cold]);
    assert!(t.hot().roles.contains(&"cluster_manager".to_string()));
    assert_eq!(t.pools()[1].temp.as_deref(), Some("cold"));
}

#[test]
fn hot_and_cold_above_five_get_masters() {
    let t = Topology::tiered(&TierSet { hot: size(4), warm: None, cold: Some(size(2)) });
    assert!(t.pools().iter().any(|p| p.kind == PoolKind::Masters));
    assert!(!t.hot().roles.contains(&"cluster_manager".to_string()));
}

#[test]
fn a_small_hot_only_create_is_the_legacy_topology() {
    for n in 3..=5 {
        assert_eq!(
            Topology::untiered(n, "5Gi", "2Gi", "500m", "1").render(&json!({})),
            Topology::legacy(n, "5Gi", "2Gi", "500m", "1").render(&json!({}))
        );
    }
}

#[test]
fn a_hot_only_create_above_five_gets_masters_and_no_tier() {
    let t = Topology::untiered(6, "5Gi", "2Gi", "500m", "1");
    assert_eq!(t.pools().len(), 2);
    assert_eq!(t.hot().roles, ["data", "ingest"]);
    assert_eq!(t.hot().temp, None);
    assert_eq!(t.pools()[1].kind, PoolKind::Masters);
}
```

(`size(n)` = a test helper returning `TierSize { nodes: n, memory: "2Gi".into(), disk: "32Gi".into(), cpu: None }`.) The existing three-tier test `tiered_default_has_three_tiers_and_dedicated_masters` is ported to `TierSet` with both `Some` and must assert the same pools.

In `src/k8s.rs`, a test that a create with `TierSet { hot, warm: None, cold: Some }` and `Lifecycle { hot: 3, warm: None, cold: Some(14) }` stamps `veloxsearch.ai/tiers = "hot=3d,cold=14d"` and `veloxsearch.ai/retention = "17d"` (follow `a_tiered_create_stamps_lifecycle_and_retention`).

- [ ] **Step 2: Run to verify failure**

Run: `cargo test --lib topology:: k8s:: > /tmp/claude-1000/s/950478631379/scratchpad/t2.log 2>&1; echo exit=$?`
Expected: non-zero (compile errors: `TierSet`, `untiered` missing).

- [ ] **Step 3: Implement.** `tiered` builds hot, then the present tiers, then masters when `tiers::needs_dedicated_masters(set.nodes())`. `untiered` returns `legacy(..)` when `!needs_dedicated_masters(replicas)`; otherwise a hot pool with roles `["data","ingest"]`, `temp: None`, plus the masters pool exactly as `tiered` builds it (extract one private helper for the masters pool). `create_cluster`: `(None, Some((set, _)))` → `Topology::tiered(set)`; `(None, None)` → `Topology::untiered(..)` instead of `legacy`. Saves (`(Some(t), _)`) unchanged.

- [ ] **Step 4: Run the whole suite**

Run: `cargo test --lib > /tmp/claude-1000/s/950478631379/scratchpad/t2.log 2>&1; echo exit=$?`
Expected: `exit=0`.

- [ ] **Step 5: Commit**

```bash
git add src/topology.rs src/k8s.rs
git commit -s -m "feat(topology): optional warm and cold pools; masters on a hot-only create above five nodes" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 3: The create request with optional tiers

**Files:**
- Modify: `src/api.rs` (`TiersReq`, `parse_tiers`, tests)

**Interfaces:**
- Consumes: `TierSet` (Task 2), `Lifecycle` (Task 1).
- Produces: `TiersReq { hot: TierReq, warm: Option<TierReq>, cold: Option<TierReq>, days: Lifecycle }` (`#[serde(default)]` on warm/cold); `parse_tiers(purpose: &str, req: TiersReq) -> Result<(TierSet, Lifecycle), String>`.

- [ ] **Step 1: Write the failing tests** in `api.rs`'s test module:

```rust
#[test]
fn tiers_may_be_hot_and_cold() {
    let (set, days) = parse_tiers("observability", req(Some(tier_req(2, "2Gi", "1024Gi")), None, true, false)).unwrap();
    assert!(set.warm.is_none());
    assert_eq!(set.cold.unwrap().nodes, 2);
    assert_eq!(days.cold, Some(14));
}

#[test]
fn days_must_match_the_tiers_present() {
    // warm days without a warm tier
    let e = parse_tiers("observability", req(None, Some(tier_req(2, "2Gi", "1024Gi")), true, true)).unwrap_err();
    assert!(e.contains("warm"), "{e}");
    // a cold tier without cold days
    let e = parse_tiers("observability", req(None, Some(tier_req(2, "2Gi", "1024Gi")), false, false)).unwrap_err();
    assert!(e.contains("cold"), "{e}");
    // hot alone
    let e = parse_tiers("observability", req(None, None, false, false)).unwrap_err();
    assert!(e.contains("warm or cold"), "{e}");
}
```

```rust
#[test]
fn a_hot_only_create_needs_three_nodes() {
    assert!(hot_only_nodes_check(Some(2)).unwrap_err().contains("at least 3"));
    assert!(hot_only_nodes_check(Some(6)).is_ok());
    assert!(hot_only_nodes_check(None).is_ok()); // "" = the 3-node default
}
```

(`hot_only_nodes_check(replicas: Option<u32>) -> Result<(), String>`, called by the create handler on the untiered path only — never on a save — with `parse_overrides`'s replicas; message `"at least 3 nodes, so every index keeps a replica on a second node"`.)

(`req(warm, cold, warm_days, cold_days)` = a helper building `TiersReq` with hot `tier_req(3, "2Gi", "32Gi")`, hot days 3, warm days `Some(7)` when `warm_days`, cold days `Some(14)` when `cold_days`; reshape the existing `tiers_req()` helper onto it.) Messages: `"warm tier: days given for a tier that is not added"`, `"cold tier: added without its days"`.

- [ ] **Step 2: Run to verify failure** — `cargo test --lib api:: > …/t3.log 2>&1; echo exit=$?` → non-zero.
- [ ] **Step 3: Implement** the presence check before `days.validate()`, then size each present tier as today; add `hot_only_nodes_check` and call it in the create handler's untiered branch.
- [ ] **Step 4: Run the whole suite** — `cargo test --lib`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, each redirected to a file with `echo exit=$?`. Expected: three `exit=0`.
- [ ] **Step 5: Commit** — `git commit -s -m "feat(api): a tiered create names only the tiers it adds"` (+ trailer).

### Task 4: Tier cards on the wizard's size step

**Files:**
- Modify: `frontend/views_create_tiers.jsx` (replace the table editor by cards; keep the pure helpers, reshaped)
- Modify: `frontend/views_create.jsx` (size step, payload, summary, review)
- Modify: `frontend/i18n.jsx` (pt, en, es)
- Modify: `frontend/styles.css` (`.tier-card` rules; drop `.tier-table`)
- Create: `tests/tier_cards_check.py` (Playwright, intercepts `create_cluster`); add it to `tests/README.md`

**Interfaces:**
- Consumes: wire shape of Task 3 (`tiers.warm`/`tiers.cold` optional; `days.warm`/`days.cold` only for present tiers); `GET /api/tier_defaults` (unchanged; `lifecycle` now serialises only present tiers, so read defaults with `?? 7` / `?? 14`).
- Produces (exported from `views_create_tiers.jsx`): `initialTiers(defaults)` → `{ warm: null, cold: null, days: { hot: "3" } }`; `addTier(tiers, t, defaults)` / `removeTier(tiers, t)` (removing deletes `days[t]` too); `isTiered(tiers)`; `tierErrors(tiers, hot, defaults, t)`; `tiersPayload(tiers, hot)`; `tierLines(tiers, hot, defaults, lang)`; components `HotCard`, `TierCard`, `MastersLine`, `LifecycleLine`. `hot` = `{ nodes, memory, disk, cpu }` resolved by `CreateView` from the preset or the custom fields.

- [ ] **Step 1: Write the failing e2e check** `tests/tier_cards_check.py <base> <user> <pw>` (stdlib + Playwright, same login and alert-tray hiding as `journey_check.py`). It routes `**/api/create_cluster` to a handler that records `request.post_data_json` and fulfils `200 "tc-fake"` — nothing is created. Assertions, each its own function:
  - default path, `observability`: body has `nodes == ""`, `tiers is None`, `size == "small"`;
  - default path, `search`: same, and `[data-testid=tier-add-warm]` has count 0;
  - `tier-card-hot` visible; `tier-card-warm` shows `tier-add-warm`; click it → `tier-days-warm` visible and `tier-days-hot` visible; the first step's retention input is disabled and shows `10`;
  - add cold, then remove warm → body `tiers.warm is None`, `"warm" not in tiers["days"]`, `tiers.days == {"hot": 3, "cold": 14}`, `tiers.cold.nodes == 2`;
  - hot custom with per-zone `6` and no tiers → `tier-masters` visible and body `nodes == "6"`;
  - warm size select set to the 8 GiB rung → `tiers.warm.memory == "8Gi"`, `tiers.warm.disk == "1024Gi"`.
  Exit 0 and print `PASS` only when all pass.

- [ ] **Step 2: Run it against the dev k3s with the current SPA** to see it fail: `python3 tests/tier_cards_check.py http://veloxsearch.192.168.1.200.sslip.io <user> <pw>` (use a minted session cookie as in the #305 run if the console password must not be typed). Expected: FAIL at `tier-card-hot`.

- [ ] **Step 3: Implement the cards.** Layout and copy per the spec's screen sketch: section title "OpenSearch"; `HotCard` (size select of presets + *Personalizado* which reuses `size-advanced`, per-zone number, total line, hot days only when tiered); `TierCard` for warm and cold (collapsed with `tier-add-<t>` and a one-line description; expanded: size select over the ladder + *Personalizado* with memory/disk/CPU, per-zone number, total, days, `tier-remove-<t>`); `MastersLine` when total OpenSearch nodes > `defaults.masters.above`; `LifecycleLine` ("hot 3d → warm 7d → apagado (10 dias)") when tiered. Search purpose: `HotCard` only. Payload: when `isTiered`, `tiers: tiersPayload(tiers, hot)`; else today's fields with `nodes: hot.nodes === 3 ? "" : String(hot.nodes)`. Remove the toggle state from `views_create.jsx`; `tiersInvalid` gating of *Next*/*Create* stays. Review step lists `tierLines`.

- [ ] **Step 4: Build and run the check.** `cd frontend && npm run build` (exit 0); stage the build on the dev k3s as in the #305 run (binary + SPA via the hostPath, restart `deploy/veloxsearch`, restore afterwards) and run `tests/tier_cards_check.py` → `PASS`; then `tests/journey_check.py` → PASS.

- [ ] **Step 5: Commit**

```bash
git add frontend/views_create_tiers.jsx frontend/views_create.jsx frontend/i18n.jsx frontend/styles.css tests/tier_cards_check.py tests/README.md
git commit -s -m "feat(wizard): tier cards — hot always on, warm and cold added on demand" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 5: Docs and a live create

**Files:**
- Modify: `docs/adr/ADR-077-deployment-topology.md` (amendment 1: optional tiers, first-non-hot actions, hot-only masters), `docs/adr/README.md` if its line changes, `CHANGELOG.md` (the #305 entry)

- [ ] **Step 1: Update the docs** — say what changed against amendment 1 as written, in its register.
- [ ] **Step 2: Live create on the dev k3s** (staged as in Task 4): an `observability` deployment with hot 3 + cold 2 through the wizard. Expected: 2 pools (`nodes`, `cold`), 5 pods Ready, no `masters`; `_cat/nodeattrs` shows `temp` hot/cold; annotation `hot=3d,cold=14d`, retention `17d`; ISM policy states hot → cold (with `force_merge`) → delete at 17d; a no-change save leaves `generation` unchanged. Delete it afterwards (and its `<dep>-veloxagent-user` Secret, #304); restore the original binary and SPA (`cmp` / `diff -r`).
- [ ] **Step 3: Commit** — `git commit -s -m "docs(adr): ADR-077 amendment 1 — warm and cold are optional"` (+ trailer).
