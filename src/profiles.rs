// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! Purpose-profile application (ADR-017 / ADR-028): what actually makes an
//! `observability` deployment different from `security` or `search`.
//!
//! Profiles are applied AFTER a deployment reports green (the deferred task in
//! `app.rs`) and re-applied on every save — everything here must be an
//! idempotent upsert. Per-profile effects:
//!   - `observability` → ISM retention: rotate → snapshot → delete (30 days
//!                       unless the deployment says otherwise, ADR-062)
//!   - `security`      → ISM retention (rotate → snapshot → delete, 90d by
//!                       default) + detectors
//!   - `search`        → NO agents (enforced at create/save), search-tuned
//!                       index template, no retention — data kept forever
//!
//! The retention policy is a starting point, not a policy velox enforces
//! (ADR-062): once a user edits `velox-retention` inside OpenSearch, velox
//! stops writing it. See [`crate::retention::is_customized`].
//!
//! Ordering matters: the profile runs BEFORE the monitoring recipes in the
//! deferred task, so the ISM `ism_template` exists before the log indices are
//! created and auto-attaches to them. For pre-existing indices (purpose
//! changed on a live deployment) we additionally best-effort attach/detach.

use crate::recipes::{http, os_base, recipe_pattern, RECIPES};
use crate::scope::Deployment;
use anyhow::{bail, Context, Result};

/// Single retention policy per deployment; the purpose decides its age limit.
const POLICY_ID: &str = "velox-retention";
/// Snapshot repository the retention policy backs indices up to before they are
/// deleted. Registered best-effort by `ensure_retention`; it is an `fs` repo, so
/// the cluster must expose a shared `path.repo` for the snapshot action to
/// actually run (live-cluster prerequisite — see ADR-005/028 notes).
const SNAPSHOT_REPO: &str = "velox-snapshots";
/// Roll the active write index over once it reaches either bound (rotation).
const ROLLOVER_AGE: &str = "1d";
const ROLLOVER_SIZE: &str = "25gb";
/// Index template applied by the `search` profile.
const SEARCH_TEMPLATE: &str = "velox-search-defaults";
/// Indices the user's own application writes to under the `search` profile.
const SEARCH_PATTERN: &str = "app-*";

/// Retention covers every index the recipe catalog can write — derived, so a
/// new recipe can't silently escape the purpose profile's retention window.
/// Version-agnostic (`veloxagent-<recipe>-<signal>-v*`, ADR-071), so a `-v1`
/// index keeps ageing out after `-v2` ships.
///
/// `pub(crate)` so `otel_stack` can assert its own patterns are disjoint from
/// these: the two collection modes coexist only because they never write the
/// same indices (ADR-053 decision 5), and that is proven, not assumed.
pub(crate) fn log_patterns() -> Vec<String> {
    RECIPES.iter().map(|r| recipe_pattern(r)).collect()
}

/// Apply the purpose profile to a green deployment. Idempotent.
///
/// `retention` is the deployment's own value, read off its CR by the caller
/// (`retention::ANNOTATION`); `stamp` is what velox last wrote
/// (`retention::STAMP_ANNOTATION`). A policy the user customized is left alone.
///
/// `tiers` is the deployment's `tiers::ANNOTATION`, raw (ADR-077 amendment
/// 1): a deployment created with data tiers gets the tiered lifecycle, and
/// every new index is placed on the hot tier first.
pub async fn apply(
    deployment: &Deployment,
    purpose: &str,
    retention: Option<&str>,
    stamp: Option<&str>,
    tiers: Option<&str>,
) -> Result<()> {
    match purpose {
        "search" => {
            remove_retention(deployment).await;
            ensure_search_template(deployment).await
        }
        _ => {
            // Every non-search purpose has a value; observability's is also
            // the fallback for legacy/unlabeled deployments.
            let days = crate::retention::effective_days(purpose, retention)
                .unwrap_or(crate::retention::BUILTIN_OBSERVABILITY_DAYS);
            let lifecycle = lifecycle_of(tiers, days);
            if tiers.is_some() && !matches!(lifecycle, Lifecycle::Tiered(_)) {
                tracing::warn!(
                    "{deployment}: the {} annotation does not parse; applying a flat \
                     {days}-day retention",
                    crate::tiers::ANNOTATION
                );
            }
            if matches!(lifecycle, Lifecycle::Tiered(_)) {
                ensure_hot_placement(deployment).await?;
            }
            ensure_retention(deployment, lifecycle, stamp, false).await?;
            if purpose == "security" {
                ensure_detectors(deployment).await?;
            }
            Ok(())
        }
    }
}

/// Start of the description velox writes. Recognizing it is how a policy
/// written before the stamp existed is still told apart from a user's.
const DESCRIPTION_PREFIX: &str = "VeloxSearch purpose-profile retention";

fn retention_description(age: &str) -> String {
    format!("{DESCRIPTION_PREFIX} ({age}): rotate → snapshot → delete")
}

/// A tiered policy's description: the same prefix (so it is still velox's),
/// the total age, and the tiers it walks. One function per tier set rather
/// than one taking the set, because the unstamped heuristic
/// (`retention::is_customized`) takes a plain `fn(&str) -> String`.
fn tiered_description(age: &str) -> String {
    format!("{DESCRIPTION_PREFIX} ({age}): hot → warm → cold → delete")
}

fn hot_warm_description(age: &str) -> String {
    format!("{DESCRIPTION_PREFIX} ({age}): hot → warm → delete")
}

fn hot_cold_description(age: &str) -> String {
    format!("{DESCRIPTION_PREFIX} ({age}): hot → cold → delete")
}

fn tiered_describe(l: &crate::tiers::Lifecycle) -> fn(&str) -> String {
    match (l.warm, l.cold) {
        (Some(_), None) => hot_warm_description,
        (None, Some(_)) => hot_cold_description,
        _ => tiered_description,
    }
}

/// What `velox-retention` should say for one deployment: the flat
/// `rotate → snapshot → delete` of ADR-062, or a tiered deployment's
/// `hot → warm → cold → delete` (ADR-077 amendment 1). One policy id either
/// way, so a deployment is never managed by both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    Flat(u32),
    Tiered(crate::tiers::Lifecycle),
}

impl Lifecycle {
    pub fn policy(&self) -> serde_json::Value {
        match self {
            Lifecycle::Flat(days) => retention_policy(&crate::retention::render_age(*days)),
            Lifecycle::Tiered(l) => tiered_policy(l),
        }
    }

    /// The description builder `retention::is_customized` recognizes an
    /// unstamped velox policy by.
    pub fn describe(&self) -> fn(&str) -> String {
        match self {
            Lifecycle::Flat(_) => retention_description,
            Lifecycle::Tiered(l) => tiered_describe(l),
        }
    }
}

/// The deployment's lifecycle: tiered when its CR carries a lifecycle that
/// parses, else the flat `days`.
pub fn lifecycle_of(tiers: Option<&str>, days: u32) -> Lifecycle {
    match tiers.and_then(crate::tiers::Lifecycle::parse) {
        Some(l) => Lifecycle::Tiered(l),
        None => Lifecycle::Flat(days),
    }
}

#[cfg(test)]
use crate::retention::delete_age;
pub use crate::retention::RetentionOutcome;

/// Does velox's own live policy already say what it should? Every transition
/// (state and age, in order) and the index patterns — the patterns are
/// derived from the recipe catalog, so a build that adds a recipe must still
/// reach an unchanged-age policy. Comparing the whole walk rather than the
/// delete age alone is what tells 3/7/14 from 4/6/14 (same total), and flat
/// from tiered; comparing only these keys is what keeps the fields
/// OpenSearch adds on a GET (`retry`, `schema_version`, …) from reading as
/// drift.
fn policy_is_current(live: &serde_json::Value, want: &serde_json::Value) -> bool {
    let patterns: Option<Vec<&str>> = live["policy"]["ism_template"][0]["index_patterns"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| p.as_str()).collect());
    transition_ages(live) == transition_ages(want)
        && patterns.is_some_and(|p| {
            p == log_patterns()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        })
}

/// `(target state, min_index_age)` of every transition, in state order.
fn transition_ages(doc: &serde_json::Value) -> Vec<(String, String)> {
    doc["policy"]["states"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["transitions"].as_array())
        .flatten()
        .map(|t| {
            (
                t["state_name"].as_str().unwrap_or_default().to_string(),
                t["conditions"]["min_index_age"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect()
}

/// The tiered lifecycle (ADR-077 amendment 1). One state per tier present,
/// each first moving the index's shards to its tier through the `temp` node
/// attribute the tier's pool advertises:
///   - **hot**: written and rolled over as in the flat policy. Its
///     allocation does not wait (`wait_for: false`) — an index is created
///     where it should already be (the hot template), and a write must never
///     queue behind a move.
///   - **the first tier after hot** (warm, or cold when there is no warm):
///     read-only, merged to one segment (what lets a warm or cold node hold
///     many times the data per GB of RAM), then backed up — the snapshot the
///     flat policy takes, moved to the first state in which the index no
///     longer changes.
///   - **cold** after warm, when both are present: allocation only.
///   - **delete** at the total: the user's rule, an index is removed at the
///     end of the last tier present.
///
/// Every transition fires at the cumulative age of the tiers before it.
fn tiered_policy(l: &crate::tiers::Lifecycle) -> serde_json::Value {
    let age = crate::retention::render_age;
    let alloc = |temp: &str| serde_json::json!({ "allocation": { "require": { "temp": temp }, "wait_for": false } });
    let tiers = l.tiers();
    let mut states = Vec::with_capacity(tiers.len() + 1);
    let mut elapsed = 0u32;
    for (i, (tier, days)) in tiers.iter().enumerate() {
        elapsed = elapsed.saturating_add(*days);
        let mut actions = vec![alloc(tier.name())];
        if i == 0 {
            actions.push(serde_json::json!({ "rollover": { "min_index_age": ROLLOVER_AGE, "min_primary_shard_size": ROLLOVER_SIZE } }));
        } else if i == 1 {
            actions.push(serde_json::json!({ "read_only": {} }));
            actions.push(serde_json::json!({ "force_merge": { "max_num_segments": 1 } }));
            actions.push(serde_json::json!({ "snapshot": { "repository": SNAPSHOT_REPO, "snapshot": "{{ctx.index}}" } }));
        }
        let next = tiers.get(i + 1).map_or("delete", |(t, _)| t.name());
        states.push(serde_json::json!({
            "name": tier.name(),
            "actions": actions,
            "transitions": [{ "state_name": next, "conditions": { "min_index_age": age(elapsed) } }]
        }));
    }
    states.push(
        serde_json::json!({ "name": "delete", "actions": [{ "delete": {} }], "transitions": [] }),
    );
    serde_json::json!({
        "policy": {
            "description": tiered_describe(l)(&age(l.total())),
            "default_state": "hot",
            "states": states,
            "ism_template": [{ "index_patterns": log_patterns(), "priority": 100 }]
        }
    })
}

/// The legacy template that puts every new index on the hot tier. Legacy on
/// purpose: legacy templates merge (by `order`) with the other legacy ones
/// (Data Prepper's), and apply wherever no composable template matches — the
/// composable ones velox writes are pinned on their own
/// ([`crate::tiers::pin_hot`]). Order 0, so any template that sets a tier
/// itself wins.
const HOT_TEMPLATE: &str = "velox-tier-hot";

fn hot_template() -> serde_json::Value {
    serde_json::json!({
        "index_patterns": ["*"],
        "order": 0,
        "settings": { "index.routing.allocation.require.temp": "hot" }
    })
}

/// From a flat `GET _all/_settings/index.uuid,…require.temp` response: the
/// indices with no tier requirement, which the shard balancer would spread
/// over warm and cold nodes (it equalises shard counts, and those nodes are
/// the emptiest). Dot-prefixed system indices are left to OpenSearch — except
/// `.ds-*`, a data stream's backing indices, which is where the Mesh's
/// (Spec 2.0) data lives.
fn untiered_indices(settings: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = settings
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| !name.starts_with('.') || name.starts_with(".ds-"))
        .filter(|(_, v)| {
            v["settings"]["index.routing.allocation.require.temp"]
                .as_str()
                .is_none()
        })
        .map(|(name, _)| name.clone())
        .collect();
    out.sort();
    out
}

/// Put a tiered deployment's new and untiered indices on the hot tier: the
/// catch-all template for indices created from now on, and a sweep of the
/// ones that exist (created before the template, or by a path that does not
/// pin). Idempotent. The template is required; the sweep is best-effort per
/// batch — an index it misses is caught on the next profile apply.
async fn ensure_hot_placement(deployment: &Deployment) -> Result<()> {
    let base = os_base(deployment);
    let c = http()?;
    let (u, p) = crate::k8s::admin_creds(deployment).await;
    c.put(format!("{base}/_template/{HOT_TEMPLATE}"))
        .basic_auth(&u, Some(&p))
        .json(&hot_template())
        .send()
        .await
        .context("creating the hot-tier template")?
        .error_for_status()
        .context("hot-tier template rejected")?;

    let settings: serde_json::Value = match c
        .get(format!(
            "{base}/_all/_settings/index.uuid,index.routing.allocation.require.temp?flat_settings=true&expand_wildcards=all"
        ))
        .basic_auth(&u, Some(&p))
        .send()
        .await
        .and_then(|r| r.error_for_status())
    {
        Ok(r) => r.json().await.unwrap_or_default(),
        Err(e) => {
            tracing::warn!("{deployment}: listing index tiers for the hot sweep: {e:#}");
            return Ok(());
        }
    };
    for batch in untiered_indices(&settings).chunks(50) {
        let r = c
            .put(format!("{base}/{}/_settings", batch.join(",")))
            .basic_auth(&u, Some(&p))
            .json(&serde_json::json!({ "index.routing.allocation.require.temp": "hot" }))
            .send()
            .await
            .and_then(|r| r.error_for_status());
        if let Err(e) = r {
            tracing::warn!("{deployment}: placing existing indices on the hot tier: {e:#}");
        }
    }
    Ok(())
}

/// The retention ISM policy document (`hot → snapshot → delete`). Pure so the
/// state machine can be asserted without a live cluster.
fn retention_policy(age: &str) -> serde_json::Value {
    serde_json::json!({
        "policy": {
            "description": retention_description(age),
            "default_state": "hot",
            "states": [
                { "name": "hot", "actions": [
                    { "rollover": { "min_index_age": ROLLOVER_AGE, "min_primary_shard_size": ROLLOVER_SIZE } }
                ], "transitions": [
                    { "state_name": "snapshot", "conditions": { "min_index_age": ROLLOVER_AGE } }
                ]},
                { "name": "snapshot", "actions": [
                    { "snapshot": { "repository": SNAPSHOT_REPO, "snapshot": "{{ctx.index}}" } }
                ], "transitions": [
                    { "state_name": "delete", "conditions": { "min_index_age": age } }
                ]},
                { "name": "delete", "actions": [{ "delete": {} }], "transitions": [] }
            ],
            "ism_template": [{ "index_patterns": log_patterns(), "priority": 100 }]
        }
    })
}

/// Upsert the retention ISM policy. The lifecycle is
/// `hot → snapshot → delete`:
///   - **hot** (rotation): roll the active write index over once it hits
///     `ROLLOVER_AGE` or `ROLLOVER_SIZE`, then move on after `ROLLOVER_AGE`.
///   - **snapshot** (backup): snapshot the rolled index into `SNAPSHOT_REPO`,
///     then move on once it reaches the retention `age`.
///   - **delete**: drop the index at `age` — the original retention contract.
///
/// The `ism_template` auto-attaches it to log indices created later; for indices
/// that already exist we best-effort attach (add) and update (change_policy).
///
/// Prerequisites that only a live cluster can satisfy: the snapshot action needs
/// `SNAPSHOT_REPO` registered against a shared `path.repo` (registered
/// best-effort below — a rejection here is non-fatal), and the rollover action
/// needs managed indices to carry a `rollover_alias` write alias. Where those
/// are absent the policy is still accepted and valid; only the snapshot/rollover
/// steps no-op until the prerequisites exist.
///
/// Apply-once (ADR-062): a policy someone edited inside OpenSearch is left
/// alone and reported as [`RetentionOutcome::Customized`] — the same rule
/// `Item::DashboardsDefault` follows, for the same reason: velox provides the
/// starting point, the user owns it afterwards. `force` is the explicit
/// "reset to default" and overwrites it anyway. After every write the new
/// `_seq_no:_primary_term` is stamped on the CR so the next pass can tell.
pub async fn ensure_retention(
    deployment: &Deployment,
    lifecycle: Lifecycle,
    stamp: Option<&str>,
    force: bool,
) -> Result<RetentionOutcome> {
    let base = os_base(deployment);
    let c = http()?;
    let (u, p) = crate::k8s::admin_creds(deployment).await;

    // ADR-049: registration moved OUT of here. This function used to
    // best-effort register `SNAPSHOT_REPO` as an `fs` repo, which needed a
    // shared `path.repo` no multi-tenant cluster can safely provide (ADR-042) —
    // so it almost never worked, and the ISM snapshot state silently no-op'd.
    // The repository is now an S3 target the user configures per deployment,
    // written onto the CR and reconciled by the operator. This policy simply
    // references it: where the user configured one, the snapshot state works;
    // where they did not, the state no-ops exactly as it did before.
    let policy = lifecycle.policy();

    let url = format!("{base}/_plugins/_ism/policies/{POLICY_ID}");
    let (outcome, written) = crate::retention::apply_once(
        &c,
        (&u, &p),
        &crate::retention::IsmPolicy {
            url: &url,
            id: POLICY_ID,
            body: &policy,
            describe: lifecycle.describe(),
        },
        stamp,
        force,
        |live| policy_is_current(live, &policy),
    )
    .await?;
    if outcome == RetentionOutcome::Customized {
        return Ok(outcome);
    }

    // Stamp what velox wrote. Best-effort: without a stamp the next pass falls
    // back to recognizing velox's description, which still holds for a policy
    // velox just wrote.
    if let Some(new) = written.filter(|s| Some(s.as_str()) != stamp) {
        if let Err(e) = crate::k8s::set_retention(deployment, None, Some(&new)).await {
            tracing::warn!("recording the retention policy stamp on {deployment}: {e:#}");
        }
    }

    // Pre-existing indices: ism_template only covers indices created after the
    // policy, so attach/update explicitly. Both calls legitimately fail when
    // no indices match yet (fresh deployment) — best-effort by design.
    for pat in log_patterns() {
        let _ = c
            .post(format!("{base}/_plugins/_ism/add/{pat}"))
            .basic_auth(&u, Some(&p))
            .json(&serde_json::json!({ "policy_id": POLICY_ID }))
            .send()
            .await;
        let _ = c
            .post(format!("{base}/_plugins/_ism/change_policy/{pat}"))
            .basic_auth(&u, Some(&p))
            .json(&serde_json::json!({ "policy_id": POLICY_ID }))
            .send()
            .await;
    }
    Ok(outcome)
}

/// Where the live retention policy stands, for the edit tab: `absent`,
/// `managed` (velox's own, still as velox wrote it) or `customized`. Read-only.
///
/// `tiered`: the deployment carries `tiers::ANNOTATION`, so velox's own
/// policy is the tiered one and is recognized by that description.
pub async fn retention_state(
    deployment: &Deployment,
    stamp: Option<&str>,
    tiered: bool,
) -> Result<&'static str> {
    let base = os_base(deployment);
    let c = http()?;
    let (u, p) = crate::k8s::admin_creds(deployment).await;
    let url = format!("{base}/_plugins/_ism/policies/{POLICY_ID}");
    let describe = if tiered {
        tiered_description
    } else {
        retention_description
    };
    let (state, _) = crate::retention::live_state(&c, (&u, &p), &url, stamp, describe).await?;
    Ok(state)
}

/// `search` keeps data forever: detach the retention policy from any managed
/// indices and drop it. Both best-effort — absent policy is the desired state.
async fn remove_retention(deployment: &Deployment) {
    let base = os_base(deployment);
    let Ok(c) = http() else { return };
    let (u, p) = crate::k8s::admin_creds(deployment).await;
    for pat in log_patterns() {
        let _ = c
            .post(format!("{base}/_plugins/_ism/remove/{pat}"))
            .basic_auth(&u, Some(&p))
            .send()
            .await;
    }
    let _ = c
        .delete(format!("{base}/_plugins/_ism/policies/{POLICY_ID}"))
        .basic_auth(&u, Some(&p))
        .send()
        .await;
}

/// SA field-alias mappings (ADR-028 caveat 1, the lever this issue wires up).
/// The KEY is the schema field the log type's pre-packaged Sigma rules query;
/// `path` is the field the #7 ingest pipelines actually produce. Without these
/// the rules compile but match nothing (the rules ask for ECS-style fields, the
/// data has our parsed names), so detection efficacy ≈ 0. SA uses dotted
/// ECS-style alias names (the live `mappings/view` returned `dns.question.name`
/// &c., research §3c). `timestamp→@timestamp` is the ONE correspondence verified
/// live on 3.0.0; the rest target the documented ECS schema and want a live
/// `mappings/view` to confirm acceptance per log type. Safe regardless: the
/// mappings call is `partial` + best-effort, so an alias a log type doesn't know
/// is silently tolerated — a wrong guess is a no-op, never a profile failure.
///
/// nginx COMBINEDAPACHELOG fields (`recipes::configure_nginx`) → `others_web`.
const NGINX_ALIASES: &[(&str, &str)] = &[
    ("timestamp", "@timestamp"),
    ("http.request.method", "verb"),
    ("http.response.status_code", "response"),
    ("source.ip", "clientip"),
    ("url.original", "request"),
    ("user_agent.original", "agent"),
    ("http.response.bytes", "bytes"),
];

/// ssh/auth syslog fields (`recipes::configure_ssh`, #7) → `linux`. The linux
/// log type carries SSH/auth system-activity rules; map the parsed auth fields
/// onto the source/user/process/outcome schema those rules query.
const SSH_ALIASES: &[(&str, &str)] = &[
    ("timestamp", "@timestamp"),
    ("source.ip", "src_ip"),
    ("source.port", "src_port"),
    ("user.name", "auth_user"),
    ("process.name", "program"),
    ("host.hostname", "host"),
    ("event.outcome", "auth_result"),
];

/// Security Analytics detectors over the log indices, loaded with every
/// pre-packaged Sigma rule of the matching log type. API shapes verified live
/// against OpenSearch 3.0.0 (docs/research/2026-06-11-profile-apis-*.md):
/// there is no kubernetes/nginx log type (§3a), so nginx access logs map to
/// `others_web` (49 rules) and host/auth logs to `linux` (188 rules). Each
/// detector ships its field-alias mappings so its rules match the parsed fields
/// the #7 recipes produce (ADR-028 caveat 1) instead of compiling dead.
async fn ensure_detectors(deployment: &Deployment) -> Result<()> {
    // nginx access logs → web threat rules, aliased onto the grok'd web fields.
    ensure_detector(
        deployment,
        "velox-nginx-threats",
        "others_web",
        &recipe_pattern("nginx"),
        NGINX_ALIASES,
    )
    .await?;
    // ssh/auth logs (#7 security source) → linux system-activity/auth rules,
    // aliased onto the parsed auth fields. This is where the SSH brute-force /
    // failed-login rules get fields to fire on.
    ensure_detector(
        deployment,
        "velox-ssh-threats",
        "linux",
        &recipe_pattern("ssh"),
        SSH_ALIASES,
    )
    .await?;
    // Raw container logs: the line stays unparsed in `log`/`message`, so there
    // are no security fields to alias — auto mode. Efficacy here grows only once
    // container lines are parsed; the detector is correct plumbing meanwhile.
    ensure_detector(
        deployment,
        "velox-k8s-threats",
        "linux",
        &recipe_pattern("kubernetes"),
        &[],
    )
    .await
    // NOTE (#8): the k8s-audit source (#7, `k8s-audit-logs`) is intentionally NOT
    // given a detector — SA 3.0.0 has no `kubernetes` log type (research §3a), so
    // no pre-packaged Sigma rules target API-server audit events; forcing `linux`
    // would load 188 host-auditd rules that query fields audit events lack. Its
    // fields are already strongly typed by the recipe, so it is ready for a
    // custom-rules detector (or a future SA kubernetes log type) without changes.
}

/// Build the SA field-mapping request body. Always `partial` + best-effort.
/// With aliases it declares them (schema field → `{type: alias, path: <our
/// field>}`); with an empty slice it is auto mode (the server maps what it can,
/// e.g. `timestamp`). Shape verified live on 3.0.0 (research §3c).
fn mappings_body(pattern: &str, log_type: &str, aliases: &[(&str, &str)]) -> serde_json::Value {
    let mut body = serde_json::json!({
        "index_name": pattern,
        "rule_topic": log_type,
        "partial": true,
    });
    if !aliases.is_empty() {
        let mut props = serde_json::Map::new();
        for (alias, path) in aliases {
            props.insert(
                (*alias).to_string(),
                serde_json::json!({ "type": "alias", "path": path }),
            );
        }
        body["alias_mappings"] = serde_json::json!({ "properties": props });
    }
    body
}

/// Upsert one detector (find by name → update by id, else create), first
/// installing its field-alias mappings so the rules match parsed fields.
async fn ensure_detector(
    deployment: &Deployment,
    name: &str,
    log_type: &str,
    pattern: &str,
    aliases: &[(&str, &str)],
) -> Result<()> {
    let base = os_base(deployment);
    let c = http()?;
    let (u, p) = crate::k8s::admin_creds(deployment).await;

    // Every pre-packaged rule of the log type — there is no "all" shortcut,
    // ids must be enumerated. `rule` is a NESTED mapping: without the nested
    // wrapper the search silently returns 0 hits.
    let rules: serde_json::Value = c
        .post(format!(
            "{base}/_plugins/_security_analytics/rules/_search?pre_packaged=true"
        ))
        .basic_auth(&u, Some(&p))
        .json(&serde_json::json!({
            "size": 500,
            "query": { "nested": { "path": "rule", "query": {
                "bool": { "must": [{ "match": { "rule.category": log_type } }] }
            }}}
        }))
        .send()
        .await
        .context("searching pre-packaged Sigma rules")?
        .error_for_status()
        .context("Sigma rule search rejected")?
        .json()
        .await
        .context("parsing Sigma rule search")?;
    let rule_ids: Vec<serde_json::Value> = rules["hits"]["hits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .filter_map(|h| h["_id"].as_str())
                .map(|id| serde_json::json!({ "id": id }))
                .collect()
        })
        .unwrap_or_default();
    if rule_ids.is_empty() {
        bail!("no pre-packaged Sigma rules found for log type {log_type}");
    }

    // Field-alias mappings (ADR-028 caveat 1): alias the parsed fields the #7
    // pipelines produce onto the schema this log type's Sigma rules query, so
    // the rules actually match. Best-effort + `partial`: an alias the log type
    // doesn't recognise is tolerated (200), so this never blocks the detector.
    let _ = c
        .post(format!("{base}/_plugins/_security_analytics/mappings"))
        .basic_auth(&u, Some(&p))
        .json(&mappings_body(pattern, log_type, aliases))
        .send()
        .await;

    let detector = serde_json::json!({
        "name": name,
        "detector_type": log_type,
        "enabled": true,
        "schedule": { "period": { "interval": 5, "unit": "MINUTES" } },
        "inputs": [{ "detector_input": {
            "description": format!("VeloxSearch security profile: {log_type} threat detection over {pattern}"),
            "indices": [pattern],
            "pre_packaged_rules": rule_ids,
            "custom_rules": []
        }}],
        "triggers": []
    });

    // The detector doc lives under a NESTED `detector` field — same story as
    // rules: a flat term query returns 0 hits. Before the first detector ever
    // exists the backing config index is absent and the search errors — treat
    // any failure as "not found" and let create be the source of truth.
    let existing_id = match c
        .post(format!(
            "{base}/_plugins/_security_analytics/detectors/_search"
        ))
        .basic_auth(&u, Some(&p))
        .json(&serde_json::json!({
            "query": { "nested": { "path": "detector", "query": {
                "term": { "detector.name.keyword": name }
            }}}
        }))
        .send()
        .await
    {
        Ok(r) => r
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| v["hits"]["hits"][0]["_id"].as_str().map(str::to_owned)),
        Err(_) => None,
    };

    let resp = match existing_id {
        Some(id) => c
            .put(format!(
                "{base}/_plugins/_security_analytics/detectors/{id}"
            ))
            .basic_auth(&u, Some(&p))
            .json(&detector)
            .send()
            .await
            .context("updating detector")?,
        None => c
            .post(format!("{base}/_plugins/_security_analytics/detectors"))
            .basic_auth(&u, Some(&p))
            .json(&detector)
            .send()
            .await
            .context("creating detector")?,
    };
    resp.error_for_status().context("detector rejected")?;
    Ok(())
}

/// `search` profile: an index template tuning the user's own indices
/// (`app-*`) for serving search — near-real-time refresh and a replica for
/// read throughput. No retention: indices live until the user deletes them.
async fn ensure_search_template(deployment: &Deployment) -> Result<()> {
    let base = os_base(deployment);
    let c = http()?;
    let (u, p) = crate::k8s::admin_creds(deployment).await;
    let template = serde_json::json!({
        "index_patterns": [SEARCH_PATTERN],
        "priority": 10,
        "template": {
            "settings": {
                "number_of_replicas": 1,
                "refresh_interval": "1s"
            }
        }
    });
    c.put(format!("{base}/_index_template/{SEARCH_TEMPLATE}"))
        .basic_auth(&u, Some(&p))
        .json(&template)
        .send()
        .await
        .context("creating search index template")?
        .error_for_status()
        .context("search index template rejected")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retention::policy_stamp;

    /// `velox-retention`'s customized check: the shared rule with this
    /// policy's description.
    fn policy_is_customized(live: &serde_json::Value, stamp: Option<&str>) -> bool {
        crate::retention::is_customized(live, stamp, retention_description)
    }

    /// The retention policy is a `hot → snapshot → delete` lifecycle: rotation
    /// (rollover) in hot, backup (snapshot) in the middle, delete at `age`.
    #[test]
    fn retention_policy_covers_rotate_snapshot_delete() {
        let p = retention_policy("30d");
        let states = p["policy"]["states"].as_array().unwrap();
        assert_eq!(p["policy"]["default_state"], "hot");
        let names: Vec<&str> = states.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["hot", "snapshot", "delete"]);

        // hot rotates, then transitions into snapshot.
        let hot = &states[0];
        assert!(
            hot["actions"][0].get("rollover").is_some(),
            "hot must rollover"
        );
        assert_eq!(hot["transitions"][0]["state_name"], "snapshot");

        // snapshot backs up to the velox repo, then transitions into delete.
        let snap = &states[1];
        assert_eq!(snap["actions"][0]["snapshot"]["repository"], SNAPSHOT_REPO);
        assert_eq!(snap["transitions"][0]["state_name"], "delete");

        // delete is terminal and fires at the requested retention age.
        let del = &states[2];
        assert!(
            del["actions"][0].get("delete").is_some(),
            "delete must delete"
        );
        assert!(del["transitions"].as_array().unwrap().is_empty());
        assert_eq!(snap["transitions"][0]["conditions"]["min_index_age"], "30d");
    }

    /// The age threshold the caller passes is the delete trigger (retention
    /// contract preserved across the new lifecycle).
    #[test]
    fn retention_age_is_the_delete_trigger() {
        let p = retention_policy("90d");
        let states = p["policy"]["states"].as_array().unwrap();
        assert_eq!(
            states[1]["transitions"][0]["conditions"]["min_index_age"],
            "90d"
        );
    }

    /// The installation's knob reaches the policy: any number of days becomes
    /// the delete trigger and is named in the description velox recognizes.
    #[test]
    fn the_policy_builder_takes_the_configured_days() {
        for days in [1, 14, 45, 365] {
            let age = crate::retention::render_age(days);
            let p = retention_policy(&age);
            assert_eq!(delete_age(&p), Some(age.as_str()));
            assert_eq!(p["policy"]["description"], retention_description(&age));
            assert!(p["policy"]["description"]
                .as_str()
                .unwrap()
                .starts_with(DESCRIPTION_PREFIX));
        }
    }

    /// A policy as the GET API returns it: velox's body plus the document
    /// metadata, and fields OpenSearch adds on its own (which must not read as
    /// a user edit).
    fn live(age: &str, seq: i64, term: i64) -> serde_json::Value {
        let mut doc = retention_policy(age);
        doc["_id"] = POLICY_ID.into();
        doc["_seq_no"] = seq.into();
        doc["_primary_term"] = term.into();
        doc["policy"]["policy_id"] = POLICY_ID.into();
        doc["policy"]["schema_version"] = 21.into();
        doc["policy"]["states"][2]["actions"][0]["retry"] =
            serde_json::json!({ "count": 3, "backoff": "exponential", "delay": "1m" });
        doc
    }

    /// With a stamp the check is exact: velox's own write, or anyone else's.
    #[test]
    fn a_stamped_policy_is_customized_exactly_when_someone_else_wrote_it() {
        let doc = live("30d", 7, 1);
        assert_eq!(policy_stamp(&doc).as_deref(), Some("7:1"));
        assert!(
            !policy_is_customized(&doc, Some("7:1")),
            "velox's own write"
        );
        // A user saving it in Dashboards moves `_seq_no` — even with the very
        // same content, it is theirs now.
        assert!(policy_is_customized(&live("30d", 8, 1), Some("7:1")));
        assert!(policy_is_customized(&live("30d", 7, 2), Some("7:1")));
    }

    /// Without a stamp (written before ADR-062) velox recognizes its own
    /// description and the age it names; an edited age or description is the
    /// user's.
    #[test]
    fn an_unstamped_policy_is_recognized_by_its_description() {
        assert!(!policy_is_customized(&live("30d", 3, 1), None));
        assert!(!policy_is_customized(&live("90d", 3, 1), Some("")));

        let mut age_edited = live("30d", 3, 1);
        age_edited["policy"]["states"][1]["transitions"][0]["conditions"]["min_index_age"] =
            "60d".into();
        assert!(policy_is_customized(&age_edited, None), "age edited");

        let mut described = live("30d", 3, 1);
        described["policy"]["description"] = "our compliance policy".into();
        assert!(policy_is_customized(&described, None), "description edited");

        let mut no_delete = live("30d", 3, 1);
        no_delete["policy"]["states"][1]["transitions"] = serde_json::json!([]);
        assert!(policy_is_customized(&no_delete, None), "delete removed");
    }

    /// velox's own policy is rewritten only when the age or the covered
    /// patterns differ — not on every save.
    #[test]
    fn a_current_policy_is_not_rewritten() {
        assert!(policy_is_current(
            &live("30d", 1, 1),
            &retention_policy("30d")
        ));
        assert!(!policy_is_current(
            &live("30d", 1, 1),
            &retention_policy("45d")
        ));
        let mut narrower = live("30d", 1, 1);
        narrower["policy"]["ism_template"][0]["index_patterns"] = serde_json::json!(["x-*"]);
        assert!(
            !policy_is_current(&narrower, &retention_policy("30d")),
            "a new recipe's pattern"
        );
    }

    #[test]
    fn auto_mode_sends_no_alias_mappings() {
        // Empty slice (raw container logs) → auto mode: index/topic/partial only.
        let b = mappings_body("k8s-logs*", "linux", &[]);
        assert_eq!(b["index_name"], "k8s-logs*");
        assert_eq!(b["rule_topic"], "linux");
        assert_eq!(b["partial"], true);
        assert!(b.get("alias_mappings").is_none());
    }

    #[test]
    fn every_alias_is_a_path_alias_onto_a_parsed_field() {
        // Matches the live-verified §3c shape: properties.<schema field> =
        // {type: alias, path: <our parsed field>}.
        let b = mappings_body("nginx-logs*", "others_web", NGINX_ALIASES);
        assert_eq!(b["partial"], true);
        let props = &b["alias_mappings"]["properties"];
        for (alias, path) in NGINX_ALIASES {
            assert_eq!(props[*alias]["type"], "alias", "{alias} must be an alias");
            assert_eq!(props[*alias]["path"], *path, "{alias} must point at {path}");
        }
        // Spot-check the web-rule schema fields land on the COMBINEDAPACHELOG names.
        assert_eq!(props["http.request.method"]["path"], "verb");
        assert_eq!(props["http.response.status_code"]["path"], "response");
        assert_eq!(props["source.ip"]["path"], "clientip");
    }

    #[test]
    fn ssh_aliases_cover_the_auth_fields_linux_rules_query() {
        let b = mappings_body("ssh-logs*", "linux", SSH_ALIASES);
        let props = &b["alias_mappings"]["properties"];
        assert_eq!(props["source.ip"]["path"], "src_ip");
        assert_eq!(props["source.port"]["path"], "src_port");
        assert_eq!(props["user.name"]["path"], "auth_user");
        assert_eq!(props["process.name"]["path"], "program");
        assert_eq!(props["event.outcome"]["path"], "auth_result");
    }

    #[test]
    fn alias_tables_keep_the_one_verified_mapping() {
        // timestamp→@timestamp is the only correspondence verified to map on
        // 3.0.0; every parsed source must retain it so detectors keep a time
        // field regardless of what else the log type accepts.
        for table in [NGINX_ALIASES, SSH_ALIASES] {
            assert!(
                table
                    .iter()
                    .any(|(a, p)| *a == "timestamp" && *p == "@timestamp"),
                "alias table must keep timestamp→@timestamp"
            );
        }
    }

    fn tiered(hot: u32, warm: u32, cold: u32) -> serde_json::Value {
        lc(hot, Some(warm), Some(cold))
    }

    fn lc(hot: u32, warm: Option<u32>, cold: Option<u32>) -> serde_json::Value {
        tiered_policy(&crate::tiers::Lifecycle { hot, warm, cold })
    }

    #[test]
    fn hot_then_cold_merges_on_entering_cold() {
        let p = lc(3, None, Some(14));
        let names: Vec<_> = p["policy"]["states"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["hot", "cold", "delete"]);
        let cold = &p["policy"]["states"][1];
        assert!(cold["actions"].to_string().contains("force_merge"));
        assert!(cold["actions"].to_string().contains("read_only"));
        assert!(cold["actions"].to_string().contains("snapshot"));
        assert_eq!(
            p["policy"]["states"][0]["transitions"][0]["state_name"],
            "cold"
        );
        assert_eq!(
            p["policy"]["states"][0]["transitions"][0]["conditions"]["min_index_age"],
            "3d"
        );
        assert_eq!(cold["transitions"][0]["conditions"]["min_index_age"], "17d");
        assert_eq!(
            p["policy"]["description"],
            "VeloxSearch purpose-profile retention (17d): hot → cold → delete"
        );
    }

    #[test]
    fn hot_then_warm_deletes_after_warm() {
        let p = lc(3, Some(7), None);
        let warm = &p["policy"]["states"][1];
        assert_eq!(warm["name"], "warm");
        assert_eq!(warm["transitions"][0]["state_name"], "delete");
        assert_eq!(warm["transitions"][0]["conditions"]["min_index_age"], "10d");
        assert_eq!(p["policy"]["states"].as_array().unwrap().len(), 3);
    }

    /// The unstamped heuristic must still recognise velox's own policy for
    /// every tier set, or a lost stamp would freeze a two-tier policy as
    /// "customized".
    #[test]
    fn every_tier_set_describes_its_own_policy() {
        for l in [
            crate::tiers::Lifecycle {
                hot: 3,
                warm: None,
                cold: Some(14),
            },
            crate::tiers::Lifecycle {
                hot: 3,
                warm: Some(7),
                cold: None,
            },
            crate::tiers::Lifecycle::DEFAULT,
        ] {
            let t = Lifecycle::Tiered(l);
            assert!(!crate::retention::is_customized(
                &t.policy(),
                None,
                t.describe()
            ));
        }
    }

    /// A tiered deployment's lifecycle (ADR-077 amendment 1): hot (written,
    /// rolled over) → warm (read-only, merged, backed up) → cold → delete,
    /// each tier pinned through the `temp` node attribute.
    #[test]
    fn the_tiered_policy_walks_hot_warm_cold_delete() {
        let p = tiered(3, 7, 14);
        let states = p["policy"]["states"].as_array().unwrap();
        let names: Vec<&str> = states.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["hot", "warm", "cold", "delete"]);
        assert_eq!(p["policy"]["default_state"], "hot");
        assert_eq!(
            transition_ages(&p),
            [
                ("warm".to_string(), "3d".to_string()),
                ("cold".to_string(), "10d".to_string()),
                ("delete".to_string(), "24d".to_string()),
            ]
        );
        assert_eq!(delete_age(&p), Some("24d"));
        let alloc = |i: usize| states[i]["actions"][0]["allocation"]["require"]["temp"].clone();
        assert_eq!(alloc(0), "hot");
        assert_eq!(alloc(1), "warm");
        assert_eq!(alloc(2), "cold");
        assert_eq!(states[0]["actions"][0]["allocation"]["wait_for"], false);
        assert!(states[0]["actions"][1].get("rollover").is_some());
        let warm: Vec<String> = states[1]["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_object().unwrap().keys().next().unwrap().clone())
            .collect();
        assert_eq!(warm, ["allocation", "read_only", "force_merge", "snapshot"]);
        assert_eq!(
            states[1]["actions"][2]["force_merge"]["max_num_segments"],
            1
        );
        assert_eq!(
            states[1]["actions"][3]["snapshot"]["repository"],
            SNAPSHOT_REPO
        );
        assert!(states[3]["actions"][0].get("delete").is_some());
        assert_eq!(
            p["policy"]["description"],
            "VeloxSearch purpose-profile retention (24d): hot → warm → cold → delete"
        );
        assert_eq!(
            p["policy"]["ism_template"][0]["index_patterns"],
            serde_json::json!(log_patterns())
        );
    }

    /// Review focus 5: the same total split differently is a different
    /// policy, so it must be rewritten.
    #[test]
    fn same_total_other_split_is_not_current() {
        let live = tiered(3, 7, 14);
        assert!(!policy_is_current(&live, &tiered(4, 6, 14)));
        assert!(policy_is_current(&live, &tiered(3, 7, 14)));
        assert!(
            !policy_is_current(&live, &retention_policy("24d")),
            "flat ≠ tiered"
        );
    }

    /// Review focus 5: what OpenSearch adds on a GET must not read as drift,
    /// or every pass rewrites the policy.
    #[test]
    fn a_live_policy_with_opensearch_additions_is_current() {
        let mut live = tiered(3, 7, 14);
        live["_id"] = POLICY_ID.into();
        live["_seq_no"] = 4.into();
        live["_primary_term"] = 1.into();
        live["policy"]["policy_id"] = POLICY_ID.into();
        live["policy"]["schema_version"] = 21.into();
        live["policy"]["last_updated_time"] = 1_766_000_000_000_i64.into();
        for state in live["policy"]["states"].as_array_mut().unwrap() {
            for action in state["actions"].as_array_mut().unwrap() {
                action["retry"] =
                    serde_json::json!({ "count": 3, "backoff": "exponential", "delay": "1m" });
            }
        }
        assert!(policy_is_current(&live, &tiered(3, 7, 14)));
    }

    /// A tiered policy written before its stamp landed is still velox's own.
    #[test]
    fn an_unstamped_tiered_policy_is_recognized_by_its_description() {
        let l = Lifecycle::Tiered(crate::tiers::Lifecycle::DEFAULT);
        let live = l.policy();
        assert!(!crate::retention::is_customized(&live, None, l.describe()));
        let flat = Lifecycle::Flat(24);
        assert!(crate::retention::is_customized(
            &live,
            None,
            flat.describe()
        ));
    }

    /// Regression guard: an untiered deployment's policy is byte-for-byte
    /// what it was before tiers existed.
    #[test]
    fn a_flat_policy_is_unchanged() {
        let expected = serde_json::json!({
            "policy": {
                "description": "VeloxSearch purpose-profile retention (30d): rotate → snapshot → delete",
                "default_state": "hot",
                "states": [
                    { "name": "hot", "actions": [
                        { "rollover": { "min_index_age": "1d", "min_primary_shard_size": "25gb" } }
                    ], "transitions": [
                        { "state_name": "snapshot", "conditions": { "min_index_age": "1d" } }
                    ]},
                    { "name": "snapshot", "actions": [
                        { "snapshot": { "repository": "velox-snapshots", "snapshot": "{{ctx.index}}" } }
                    ], "transitions": [
                        { "state_name": "delete", "conditions": { "min_index_age": "30d" } }
                    ]},
                    { "name": "delete", "actions": [{ "delete": {} }], "transitions": [] }
                ],
                "ism_template": [{ "index_patterns": log_patterns(), "priority": 100 }]
            }
        });
        assert_eq!(retention_policy("30d"), expected);
        assert_eq!(Lifecycle::Flat(30).policy(), expected);
    }

    /// Review focus 4: indices with no tier requirement are the ones the
    /// balancer would spread onto warm/cold nodes; system indices are left
    /// to OpenSearch.
    #[test]
    fn untiered_indices_lists_only_indices_without_a_temp() {
        let settings = serde_json::json!({
            "logs-a": { "settings": { "index.uuid": "u1" } },
            "logs-b": { "settings": { "index.uuid": "u2", "index.routing.allocation.require.temp": "warm" } },
            ".kibana_1": { "settings": { "index.uuid": "u3" } },
            "logs-c": { "settings": { "index.uuid": "u4", "index.routing.allocation.require.temp": "hot" } },
            ".ds-logs-nginx.access-default-000001": { "settings": { "index.uuid": "u5" } },
            ".opendistro-job-scheduler-lock": { "settings": { "index.uuid": "u6" } },
            ".plugins-ml-config": { "settings": { "index.uuid": "u7" } }
        });
        // Review finding: a Mesh data stream's backing indices are `.ds-*`;
        // skipping every leading dot left them where the balancer put them.
        assert_eq!(
            untiered_indices(&settings),
            [".ds-logs-nginx.access-default-000001", "logs-a"]
        );
        assert!(untiered_indices(&serde_json::json!({})).is_empty());
    }

    /// The catch-all legacy template: every new index that no composable
    /// template claims starts on the hot tier.
    #[test]
    fn the_hot_template_catches_every_new_index() {
        let t = hot_template();
        assert_eq!(t["index_patterns"], serde_json::json!(["*"]));
        assert_eq!(t["order"], 0);
        assert_eq!(
            t["settings"]["index.routing.allocation.require.temp"],
            "hot"
        );
    }

    #[test]
    fn the_lifecycle_comes_from_the_tiers_annotation() {
        assert_eq!(
            lifecycle_of(Some("hot=3d,warm=7d,cold=14d"), 30),
            Lifecycle::Tiered(crate::tiers::Lifecycle::DEFAULT)
        );
        assert_eq!(lifecycle_of(None, 30), Lifecycle::Flat(30));
        assert_eq!(lifecycle_of(Some("nonsense"), 30), Lifecycle::Flat(30));
    }
}
