// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! A deployment's OpenSearch node pools (ADR-077).
//!
//! Until this module a deployment had exactly one pool, rendered as a literal
//! in `k8s.rs` and read back as `spec.nodePools[0]` in a dozen places. Tiers
//! (hot/warm/cold) and dedicated masters / ML / coordinating nodes need more,
//! so the pool set is a type here: parsed off the CR, rendered back, and
//! asked which pool a pod belongs to. Pure, like `provisioning` and `upgrade`:
//! `k8s.rs` performs every cluster call.
//!
//! Three rules carry the design:
//!
//!  1. **`nodes` is the hot / default data pool, forever.** Every deployment
//!     created before ADR-077 has exactly that pool. Renaming it would make the
//!     operator create a new StatefulSet and drain the old one — a full data
//!     move for a cosmetic change. New pools get new names (`warm`, `cold`,
//!     `masters`, `ml`, `coord`), each its own StatefulSet `<name>-<component>`.
//!  2. **A save carries every pool it does not edit.** `create_cluster` is
//!     also the save path, and it server-side applies the manifest whole:
//!     `nodePools` is an atomic list in the CRD, so a pool the manifest does
//!     not restate is deleted — and the operator drains and removes its nodes.
//!     The form edits the hot pool; [`Topology::with_hot`] changes that one and
//!     keeps the rest exactly as read.
//!  3. **An unknown pool refuses the save.** A hand-written component this
//!     code cannot model would otherwise be pruned by that same apply. Refusing
//!     with its name is recoverable; deleting someone's nodes is not.
//!
//! What the operator (3.0.0, vendored) does with pool changes is what the
//! later topology PRs lean on: a new pool is a StatefulSet that joins through
//! `<name>-discovery`; a removed pool is drained one node at a time (allocation
//! exclusion, zero shards, voting exclusion for masters) once every remaining
//! pool is ready, with `confMgmt.smartScaler` on — and its PVCs stay behind;
//! a change of roles or resources is a rolling restart that keeps the
//! cluster-manager quorum. Never two dedicated masters: the restart guard
//! (`ready > (total+1)/2`) lets the second one drop quorum.

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

/// The pools a deployment can have. The variant order is the render order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PoolKind {
    /// `nodes`: the hot / default data pool. Every deployment has it.
    Hot,
    Warm,
    Cold,
    /// Dedicated cluster managers. Three or none (ADR-077).
    Masters,
    /// Dedicated machine-learning nodes.
    Ml,
    /// Coordinating-only nodes (no roles).
    Coord,
}

impl PoolKind {
    pub const ALL: [PoolKind; 6] = [
        PoolKind::Hot,
        PoolKind::Warm,
        PoolKind::Cold,
        PoolKind::Masters,
        PoolKind::Ml,
        PoolKind::Coord,
    ];

    /// The CR's `component`, which is also the StatefulSet suffix and the pod
    /// name segment (`<deployment>-<component>-<ordinal>`).
    pub fn component(self) -> &'static str {
        match self {
            PoolKind::Hot => "nodes",
            PoolKind::Warm => "warm",
            PoolKind::Cold => "cold",
            PoolKind::Masters => "masters",
            PoolKind::Ml => "ml",
            PoolKind::Coord => "coord",
        }
    }

    pub fn from_component(c: &str) -> Option<PoolKind> {
        PoolKind::ALL.into_iter().find(|k| k.component() == c)
    }
}

/// The roles of the one pool every deployment before ADR-077 has, in the order
/// it has always rendered them.
pub const LEGACY_ROLES: [&str; 3] = ["cluster_manager", "data", "ingest"];

/// One node pool, as far as this console models it. Equality is the model's:
/// a pool read off a CR equals the same pool built here, wherever it came from.
#[derive(Clone, Debug)]
pub struct Pool {
    pub kind: PoolKind,
    pub replicas: u32,
    pub disk: String,
    /// Request = limit (Guaranteed QoS, ADR-035).
    pub memory: String,
    pub cpu_request: String,
    pub cpu_limit: String,
    pub roles: Vec<String>,
    /// The pool as read off the CR, and the model's reading of it — `None`
    /// for a pool this console is creating. What lets a save put back
    /// everything the model does not name (scheduling, extra resources, a
    /// request below the limit, `additionalConfig`, its own annotations and
    /// volume claim): the model only overwrites what was edited.
    read: Option<Box<(Map<String, Value>, Pool)>>,
}

impl PartialEq for Pool {
    fn eq(&self, o: &Pool) -> bool {
        (
            self.kind,
            self.replicas,
            &self.disk,
            &self.memory,
            &self.cpu_request,
            &self.cpu_limit,
            &self.roles,
        ) == (
            o.kind,
            o.replicas,
            &o.disk,
            &o.memory,
            &o.cpu_request,
            &o.cpu_limit,
            &o.roles,
        )
    }
}

impl Eq for Pool {}

impl Pool {
    /// A pool this console is creating: nothing read off a CR to carry.
    pub fn new(
        kind: PoolKind,
        replicas: u32,
        disk: &str,
        memory: &str,
        cpu_request: &str,
        cpu_limit: &str,
        roles: Vec<String>,
    ) -> Pool {
        Pool {
            kind,
            replicas,
            disk: disk.to_string(),
            memory: memory.to_string(),
            cpu_request: cpu_request.to_string(),
            cpu_limit: cpu_limit.to_string(),
            roles,
            read: None,
        }
    }

    /// The pool as the OpenSearchCluster CR carries it — the memory
    /// integration surface (#55, ADR-035). Two deliberate properties:
    ///
    ///  1. **No `jvm` field.** Omitting it is what hands JVM/heap management to
    ///     the operator's built-in memory tuning: when a pool spec carries no
    ///     explicit `-Xms/-Xmx`, the operator computes them as **half the
    ///     memory request** and injects `OPENSEARCH_JAVA_OPTS` itself
    ///     (`CalculateJvmHeapSizeSettings` + `AppendJvmHeapSizeSettings`,
    ///     verified in the vendored operator — image v3.0.0, chart 3.0.14). An
    ///     explicit `jvm` would OVERRIDE that capability, which is exactly what
    ///     the previous hand-rendered `-Xms/-Xmx` string did.
    ///  2. **Memory request = limit** (Guaranteed QoS). One user-facing number:
    ///     what you set is what is scheduled, what bounds the pod, and what the
    ///     operator halves for the heap — so a day-2 memory up/down is a plain
    ///     resources patch and the heap follows automatically.
    ///
    /// `persistence` is `k8s::node_persistence`'s PVC block (ADR-031/061): the
    /// volume is sized by `diskSize` and pinned to `longhorn` only when that
    /// class exists.
    ///
    /// Those two rules are the hot pool's, the one the form sizes: it is
    /// always rendered that way, and keeps whatever else it carries (any
    /// `jvm` excepted). Every other pool read off a CR goes back **exactly as
    /// read**, with only the fields that were edited overwritten — a save that
    /// rewrote what it did not edit would change the pool's pod template and
    /// restart it into something else (ADR-077). A new pool is rendered whole.
    pub fn render(&self, persistence: &Value) -> Value {
        match (&self.read, self.kind) {
            (Some(read), kind) if kind != PoolKind::Hot => {
                let (raw, was) = read.as_ref();
                Value::Object(self.carried(raw, was))
            }
            (read, _) => {
                let mut out = read.as_ref().map(|r| r.0.clone()).unwrap_or_default();
                out.remove("jvm");
                out.insert("component".into(), json!(self.kind.component()));
                out.insert("replicas".into(), json!(self.replicas));
                out.insert("diskSize".into(), json!(self.disk));
                out.insert("roles".into(), json!(self.roles));
                for (side, cpu) in [("requests", &self.cpu_request), ("limits", &self.cpu_limit)] {
                    set(&mut out, &["resources", side, "memory"], json!(self.memory));
                    set(&mut out, &["resources", side, "cpu"], json!(cpu));
                }
                out.insert("persistence".into(), persistence.clone());
                Value::Object(out)
            }
        }
    }

    /// A pool read off the CR, put back with only what was edited changed.
    fn carried(&self, raw: &Map<String, Value>, was: &Pool) -> Map<String, Value> {
        let mut out = raw.clone();
        if self.replicas != was.replicas {
            out.insert("replicas".into(), json!(self.replicas));
        }
        if self.disk != was.disk {
            out.insert("diskSize".into(), json!(self.disk));
        }
        if self.roles != was.roles {
            out.insert("roles".into(), json!(self.roles));
        }
        if self.memory != was.memory {
            // An edited memory is one number again (ADR-035).
            for side in ["requests", "limits"] {
                set(&mut out, &["resources", side, "memory"], json!(self.memory));
            }
        }
        if self.cpu_request != was.cpu_request {
            set(
                &mut out,
                &["resources", "requests", "cpu"],
                json!(self.cpu_request),
            );
        }
        if self.cpu_limit != was.cpu_limit {
            set(
                &mut out,
                &["resources", "limits", "cpu"],
                json!(self.cpu_limit),
            );
        }
        out
    }

    /// Read one pool off the CR. Missing numbers and strings read as `0` /
    /// `""` (what the status readers always did), missing roles as the legacy
    /// ones — every pool written before ADR-077 has them.
    fn from_value(kind: PoolKind, v: &Value) -> Pool {
        let s = |ptr: &str| {
            v.pointer(ptr)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let memory = Some(s("/resources/limits/memory"))
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| s("/resources/requests/memory"));
        let roles = v
            .get("roles")
            .and_then(Value::as_array)
            .map(|r| {
                r.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_else(|| LEGACY_ROLES.map(String::from).to_vec());
        Pool {
            kind,
            replicas: v
                .get("replicas")
                .and_then(Value::as_u64)
                .and_then(|r| u32::try_from(r).ok())
                .unwrap_or(0),
            disk: s("/diskSize"),
            memory,
            cpu_request: s("/resources/requests/cpu"),
            cpu_limit: s("/resources/limits/cpu"),
            roles,
            read: None,
        }
        .remembering(v)
    }

    /// Keep `v` and this reading of it, so [`Pool::render`] can put back what
    /// the model does not name.
    fn remembering(mut self, v: &Value) -> Pool {
        let raw = v.as_object().cloned().unwrap_or_default();
        let was = self.clone();
        self.read = Some(Box::new((raw, was)));
        self
    }
}

/// Set `value` at `path` inside `obj`, creating (or replacing non-object)
/// intermediate objects.
fn set(obj: &mut Map<String, Value>, path: &[&str], value: Value) {
    let (last, parents) = path.split_last().expect("a non-empty path");
    let mut cur = obj;
    for key in parents {
        let slot = cur
            .entry(key.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !slot.is_object() {
            *slot = Value::Object(Map::new());
        }
        cur = slot.as_object_mut().expect("just made an object");
    }
    cur.insert(last.to_string(), value);
}

/// Every pool of one deployment. Invariant: exactly one [`PoolKind::Hot`],
/// no component twice, kept in [`PoolKind::ALL`] order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Topology {
    pools: Vec<Pool>,
}

impl Topology {
    /// The one-pool topology every deployment had before ADR-077, and what a
    /// new deployment still gets until the wizard offers more.
    pub fn legacy(
        replicas: u32,
        disk: &str,
        memory: &str,
        cpu_request: &str,
        cpu_limit: &str,
    ) -> Topology {
        Topology {
            pools: vec![Pool::new(
                PoolKind::Hot,
                replicas,
                disk,
                memory,
                cpu_request,
                cpu_limit,
                LEGACY_ROLES.map(String::from).to_vec(),
            )],
        }
    }

    /// The topology a CR carries. `Ok(None)` when it has no pools at all (a
    /// CR not finished being written: the caller treats it as new). An error
    /// for anything a save could not restate faithfully — an unknown or
    /// repeated component, or pools without `nodes` — because restating less
    /// than the CR holds would delete the rest.
    pub fn from_cr(data: &Value) -> Result<Option<Topology>> {
        let Some(raw) = data
            .pointer("/spec/nodePools")
            .and_then(Value::as_array)
            .filter(|p| !p.is_empty())
        else {
            return Ok(None);
        };
        let mut pools: Vec<Pool> = Vec::with_capacity(raw.len());
        for v in raw {
            let component = v
                .get("component")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(kind) = PoolKind::from_component(component) else {
                bail!(
                    "node pool {component:?} is not one this console manages \
                     (nodes, warm, cold, masters, ml, coord); a save would delete it, \
                     so it was refused"
                );
            };
            if pools.iter().any(|p| p.kind == kind) {
                bail!("node pool {component:?} appears twice in the deployment");
            }
            pools.push(Pool::from_value(kind, v));
        }
        if !pools.iter().any(|p| p.kind == PoolKind::Hot) {
            bail!("the deployment has no \"nodes\" pool, which every deployment needs");
        }
        pools.sort_by_key(|p| p.kind);
        Ok(Some(Topology { pools }))
    }

    /// The save path: the form edits the hot pool's size, nothing else. Its
    /// roles stay as read (a day-2 master change moves them, not a save), and
    /// every other pool is carried untouched.
    pub fn with_hot(
        mut self,
        replicas: u32,
        disk: &str,
        memory: &str,
        cpu_request: &str,
        cpu_limit: &str,
    ) -> Topology {
        let hot = self.hot_mut();
        hot.replicas = replicas;
        hot.disk = disk.to_string();
        hot.memory = memory.to_string();
        hot.cpu_request = cpu_request.to_string();
        hot.cpu_limit = cpu_limit.to_string();
        self
    }

    pub fn hot(&self) -> &Pool {
        self.pools
            .iter()
            .find(|p| p.kind == PoolKind::Hot)
            .expect("a Topology always has its hot pool")
    }

    fn hot_mut(&mut self) -> &mut Pool {
        self.pools
            .iter_mut()
            .find(|p| p.kind == PoolKind::Hot)
            .expect("a Topology always has its hot pool")
    }

    pub fn pools(&self) -> &[Pool] {
        &self.pools
    }

    /// `spec.nodePools`, hot first, then [`PoolKind::ALL`] order.
    pub fn render(&self, persistence: &Value) -> Vec<Value> {
        self.pools.iter().map(|p| p.render(persistence)).collect()
    }

    /// How many OpenSearch nodes the deployment is supposed to have.
    pub fn desired_nodes(&self) -> u32 {
        self.pools.iter().map(|p| p.replicas).sum()
    }
}

/// The hot pool as written on the CR — the one with component `nodes`, else
/// the first. For status readers, which must show something for any CR and
/// never fail.
pub fn hot_pool(data: &Value) -> Option<&Value> {
    let pools = data.pointer("/spec/nodePools")?.as_array()?;
    pools
        .iter()
        .find(|p| p.get("component").and_then(Value::as_str) == Some(PoolKind::Hot.component()))
        .or_else(|| pools.first())
}

/// `(component, replicas)` of every pool as written, unknown components
/// included: a status count must include nodes this console did not create.
pub fn spec_pools(data: &Value) -> Vec<(String, u32)> {
    data.pointer("/spec/nodePools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|p| {
            (
                p.get("component")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                p.get("replicas")
                    .and_then(Value::as_u64)
                    .and_then(|r| u32::try_from(r).ok())
                    .unwrap_or(0),
            )
        })
        .collect()
}

/// Which pool of `deployment` a pod belongs to. The operator names pods
/// `<deployment>-<component>-<ordinal>`; anything else is not a node of this
/// deployment. Matching the whole shape, not a prefix, is what keeps a
/// neighbour deployment's pods out: `abc-ml-nodes-0` belongs to `abc-ml`, not
/// to `abc`'s `ml` pool.
pub fn pool_of_pod(deployment: &str, pod: &str) -> Option<PoolKind> {
    let rest = pod.strip_prefix(deployment)?.strip_prefix('-')?;
    let (component, ordinal) = rest.rsplit_once('-')?;
    if ordinal.is_empty() || !ordinal.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    PoolKind::from_component(component)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn longhorn() -> serde_json::Value {
        json!({ "pvc": { "accessModes": ["ReadWriteOnce"], "storageClass": "longhorn" } })
    }

    fn cr(pools: serde_json::Value) -> serde_json::Value {
        json!({ "spec": { "nodePools": pools } })
    }

    fn pool(kind: PoolKind, replicas: u32, disk: &str, mem: &str, roles: &[&str]) -> Pool {
        Pool::new(
            kind,
            replicas,
            disk,
            mem,
            "500m",
            "1",
            roles.iter().map(|r| r.to_string()).collect(),
        )
    }

    /// Review finding (PR 2): a save re-rendered a carried pool from the
    /// model and lost everything the model does not name — scheduling,
    /// extra resources, a request below the limit, its own volume claim,
    /// `additionalConfig` (where tiers keep `node.attr.temp`). Every one of
    /// those is a new pod template, i.e. an unasked restart that comes back
    /// different. A pool the save does not edit goes back exactly as read.
    #[test]
    fn a_carried_pool_goes_back_exactly_as_read() {
        let ml = json!({
            "component": "ml", "replicas": 2, "diskSize": "20Gi", "roles": ["ml"],
            "nodeSelector": { "gpu": "true" },
            "tolerations": [{ "key": "gpu", "operator": "Exists", "effect": "NoSchedule" }],
            "additionalConfig": { "node.attr.temp": "warm" },
            "annotations": { "example.com/owner": "data-team" },
            "resources": {
                "requests": { "memory": "8Gi", "cpu": "2" },
                "limits": { "memory": "16Gi", "cpu": "4", "nvidia.com/gpu": 1 }
            },
            "persistence": { "pvc": { "accessModes": ["ReadWriteOnce"], "storageClass": "fast" } }
        });
        let hot = Topology::legacy(3, "10Gi", "2Gi", "500m", "1").render(&longhorn());
        let saved = Topology::from_cr(&cr(json!([hot[0], ml])))
            .unwrap()
            .unwrap()
            .with_hot(5, "20Gi", "4Gi", "1", "2")
            .render(&longhorn());
        assert_eq!(saved[1], ml);
    }

    /// The hot pool is the one the form edits: its sizing is rendered the
    /// ADR-035 way (request = limit, no `jvm`, persistence from the storage
    /// classification), and whatever else it carries stays.
    #[test]
    fn the_hot_pool_keeps_its_extras_but_never_a_jvm() {
        let hot = json!({
            "component": "nodes", "replicas": 3, "diskSize": "10Gi",
            "roles": ["cluster_manager", "data", "ingest"],
            "jvm": "-Xms1g -Xmx1g",
            "nodeSelector": { "disk": "ssd" },
            "additionalConfig": { "node.attr.temp": "hot" },
            "resources": {
                "requests": { "memory": "1Gi", "cpu": "500m" },
                "limits": { "memory": "2Gi", "cpu": "1", "ephemeral-storage": "1Gi" }
            },
            "persistence": { "pvc": { "accessModes": ["ReadWriteOnce"] } }
        });
        let saved = Topology::from_cr(&cr(json!([hot])))
            .unwrap()
            .unwrap()
            .with_hot(3, "10Gi", "4Gi", "500m", "1")
            .render(&longhorn());
        let p = &saved[0];
        assert!(p.get("jvm").is_none(), "{p}");
        assert_eq!(p["nodeSelector"], json!({ "disk": "ssd" }));
        assert_eq!(p["additionalConfig"], json!({ "node.attr.temp": "hot" }));
        assert_eq!(p["resources"]["requests"]["memory"], "4Gi");
        assert_eq!(p["resources"]["limits"]["memory"], "4Gi");
        assert_eq!(p["resources"]["limits"]["ephemeral-storage"], "1Gi");
        assert_eq!(p["persistence"], longhorn());
    }

    /// The no-behaviour-change claim, checked against real CRs: every
    /// deployment on a cluster must render back the `spec.nodePools` it
    /// already has, minus what the save path handles itself (the restart
    /// stamp in `annotations`, carried; a pre-ADR-035 `jvm`, dropped on save
    /// since long before ADR-077). Read-only — produce the input with
    ///
    /// ```text
    /// KUBECONFIG=~/.kube/k3s.yaml kubectl get opensearchclusters -A -o json > crs.json
    /// VELOX_TOPOLOGY_CRS=crs.json cargo test live_crs_render_back_identically -- --ignored
    /// ```
    ///
    /// Unset, it skips with a banner instead of failing: CI's `--ignored`
    /// lane runs it (for the Postgres tests) and has no cluster to dump.
    #[test]
    #[ignore = "needs VELOX_TOPOLOGY_CRS, a `kubectl get opensearchclusters -A -o json` dump"]
    fn live_crs_render_back_identically() {
        let Ok(path) = std::env::var("VELOX_TOPOLOGY_CRS") else {
            eprintln!("SKIP live_crs_render_back_identically: VELOX_TOPOLOGY_CRS is unset");
            return;
        };
        let list: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let items = list["items"].as_array().expect("a List");
        assert!(!items.is_empty(), "the dump holds no OpenSearchCluster");
        for item in items {
            let id = format!(
                "{}/{}",
                item["metadata"]["namespace"].as_str().unwrap_or_default(),
                item["metadata"]["name"].as_str().unwrap_or_default()
            );
            let written: Vec<Value> = item["spec"]["nodePools"]
                .as_array()
                .unwrap_or_else(|| panic!("{id}: no nodePools"))
                .iter()
                .map(|p| {
                    let mut p = p.clone();
                    let o = p.as_object_mut().unwrap();
                    o.remove("annotations");
                    o.remove("jvm");
                    p
                })
                .collect();
            let persistence = written[0]["persistence"].clone();
            let rendered = Topology::from_cr(item)
                .unwrap_or_else(|e| panic!("{id}: {e:#}"))
                .unwrap_or_else(|| panic!("{id}: no topology"))
                .render(&persistence);
            assert_eq!(rendered, written, "{id}");
            eprintln!("{id}: {} pool(s) render back unchanged", written.len());
        }
    }

    #[test]
    fn legacy_topology_renders_the_pre_topology_pool() {
        let persistence = longhorn();
        let pools = Topology::legacy(3, "10Gi", "2Gi", "500m", "1").render(&persistence);
        assert_eq!(
            pools,
            vec![json!({
                "component": "nodes", "replicas": 3, "diskSize": "10Gi",
                "roles": ["cluster_manager", "data", "ingest"],
                "resources": { "requests": { "memory": "2Gi", "cpu": "500m" },
                               "limits":   { "memory": "2Gi", "cpu": "1" } },
                "persistence": persistence,
            })]
        );
        assert!(pools[0].get("jvm").is_none());
    }

    #[test]
    fn a_rendered_topology_reads_back_equal() {
        let p = longhorn();
        let legacy = Topology::legacy(3, "10Gi", "2Gi", "500m", "1");
        assert_eq!(
            Topology::from_cr(&cr(json!(legacy.render(&p)))).unwrap(),
            Some(legacy)
        );
        let multi = Topology::from_cr(&cr(json!([
            pool(PoolKind::Hot, 3, "30Gi", "4Gi", &["data", "ingest"]).render(&p),
            pool(PoolKind::Warm, 2, "500Gi", "4Gi", &["data"]).render(&p),
            pool(PoolKind::Ml, 1, "10Gi", "8Gi", &["ml"]).render(&p),
        ])))
        .unwrap()
        .unwrap();
        assert_eq!(multi.pools().len(), 3);
        assert_eq!(
            Topology::from_cr(&cr(json!(multi.render(&p)))).unwrap(),
            Some(multi)
        );
    }

    #[test]
    fn a_save_edits_the_hot_pool_and_carries_the_others() {
        let p = longhorn();
        let ml = pool(PoolKind::Ml, 2, "10Gi", "8Gi", &["ml"]);
        let read = Topology::from_cr(&cr(json!([
            pool(PoolKind::Hot, 3, "30Gi", "4Gi", &["data", "ingest"]).render(&p),
            ml.render(&p),
        ])))
        .unwrap()
        .unwrap();
        let saved = read.with_hot(5, "40Gi", "4Gi", "1", "2");
        let hot = saved.hot();
        assert_eq!(
            (hot.replicas, hot.disk.as_str(), hot.memory.as_str()),
            (5, "40Gi", "4Gi")
        );
        assert_eq!(
            (hot.cpu_request.as_str(), hot.cpu_limit.as_str()),
            ("1", "2")
        );
        assert_eq!(hot.roles, vec!["data".to_string(), "ingest".to_string()]);
        assert_eq!(saved.pools()[1], ml);
    }

    #[test]
    fn unknown_or_duplicate_components_or_no_hot_pool_are_refused() {
        let unknown = Topology::from_cr(&cr(json!([
            { "component": "nodes", "replicas": 3 },
            { "component": "data", "replicas": 2 },
        ])))
        .unwrap_err();
        assert!(format!("{unknown:#}").contains("data"), "{unknown:#}");
        assert!(Topology::from_cr(&cr(json!([
            { "component": "nodes", "replicas": 3 },
            { "component": "nodes", "replicas": 2 },
        ])))
        .is_err());
        let no_hot =
            Topology::from_cr(&cr(json!([{ "component": "ml", "replicas": 1 }]))).unwrap_err();
        assert!(format!("{no_hot:#}").contains("nodes"), "{no_hot:#}");
    }

    #[test]
    fn no_pools_is_none_not_an_error() {
        assert_eq!(Topology::from_cr(&json!({ "spec": {} })).unwrap(), None);
        assert_eq!(Topology::from_cr(&cr(json!([]))).unwrap(), None);
    }

    #[test]
    fn missing_roles_read_as_the_legacy_roles() {
        let t = Topology::from_cr(&cr(json!([{ "component": "nodes", "replicas": 3 }])))
            .unwrap()
            .unwrap();
        assert_eq!(t.hot().roles, LEGACY_ROLES.map(String::from).to_vec());
    }

    #[test]
    fn pools_render_in_a_fixed_order() {
        let t = Topology::from_cr(&cr(json!([
            { "component": "coord", "replicas": 2 },
            { "component": "nodes", "replicas": 3 },
            { "component": "warm", "replicas": 2 },
        ])))
        .unwrap()
        .unwrap();
        let order: Vec<_> = t
            .render(&longhorn())
            .iter()
            .map(|p| p["component"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(order, ["nodes", "warm", "coord"]);
    }

    #[test]
    fn desired_nodes_sums_every_pool() {
        let t = Topology::from_cr(&cr(json!([
            { "component": "nodes", "replicas": 3 },
            { "component": "masters", "replicas": 3 },
            { "component": "ml", "replicas": 2 },
        ])))
        .unwrap()
        .unwrap();
        assert_eq!(t.desired_nodes(), 8);
    }

    #[test]
    fn pod_names_map_to_their_pool_and_never_to_a_neighbour_deployment() {
        assert_eq!(pool_of_pod("abc", "abc-nodes-0"), Some(PoolKind::Hot));
        assert_eq!(pool_of_pod("abc", "abc-ml-12"), Some(PoolKind::Ml));
        assert_eq!(pool_of_pod("abc", "abc-ml-nodes-0"), None); // deployment abc-ml
        assert_eq!(pool_of_pod("abc", "abc-nodes-nodes-0"), None); // deployment abc-nodes
        assert_eq!(pool_of_pod("abc", "abc-dashboards-7f9c-x2"), None);
        assert_eq!(pool_of_pod("abc", "abc-nodes-"), None);
        assert_eq!(pool_of_pod("abc", "abcd-nodes-0"), None);
    }

    #[test]
    fn lenient_readers_never_fail() {
        let data = cr(json!([
            { "component": "ml", "replicas": 1 },
            { "component": "nodes", "replicas": 3, "diskSize": "30Gi" },
            { "component": "data", "replicas": 2 },
        ]));
        assert_eq!(hot_pool(&data).unwrap()["diskSize"], "30Gi");
        let no_hot = cr(json!([{ "component": "ml", "replicas": 1 }]));
        assert_eq!(hot_pool(&no_hot).unwrap()["component"], "ml");
        assert!(hot_pool(&json!({ "spec": {} })).is_none());
        assert_eq!(
            spec_pools(&data),
            vec![
                ("ml".to_string(), 1),
                ("nodes".to_string(), 3),
                ("data".to_string(), 2)
            ]
        );
        assert!(spec_pools(&json!({})).is_empty());
    }
}
