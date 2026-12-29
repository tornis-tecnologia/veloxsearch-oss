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

use crate::tiers;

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

/// The `additionalConfig` key a tier pool advertises its tier under: the
/// operator writes it into `opensearch.yml`, so the node carries the custom
/// attribute `temp` that allocation filters and ISM `allocation` match.
pub const TEMP_ATTR: &str = "node.attr.temp";

/// The node attribute a zoned deployment's nodes advertise: the name of the
/// server (Kubernetes node) the pod runs on, from the downward API
/// `spec.nodeName` (ADR-077 amendment 2). An env var, not
/// `general.nodeAttributes`: the image's entrypoint turns a dotted env var
/// into `-Enode.attr.zone=…`, so no pod needs to read Node objects (the
/// operator's `nodeAttributes` needs a cluster-wide `get nodes` grant).
pub const ZONE_ATTR: &str = "node.attr.zone";
/// The cluster setting that makes OpenSearch place a shard's copies on
/// different `zone` values: a primary and its replica never share a server.
pub const AWARENESS: &str = "cluster.routing.allocation.awareness.attributes";
/// The most zones a deployment spreads over: one replica needs two, three
/// keeps a quorum of dedicated masters on three servers; more adds nothing
/// the one-replica layout can use.
pub const MAX_ZONES: u32 = 3;
const HOSTNAME: &str = "kubernetes.io/hostname";

/// One tier's size in a create: nodes, memory (request = limit), disk, and
/// the CPU `(request, limit)` — `None` derives it from the memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierSize {
    pub nodes: u32,
    pub memory: String,
    pub disk: String,
    pub cpu: Option<(String, String)>,
}

/// A new tiered deployment's tiers: hot always, warm and cold each optional
/// (a tiered deployment has at least one of them — `api::parse_tiers` checks
/// that before a set is built).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierSet {
    pub hot: TierSize,
    pub warm: Option<TierSize>,
    pub cold: Option<TierSize>,
}

impl TierSet {
    /// Every OpenSearch node of the set (the masters rule counts these).
    pub fn nodes(&self) -> u32 {
        [Some(&self.hot), self.warm.as_ref(), self.cold.as_ref()]
            .into_iter()
            .flatten()
            .map(|t| t.nodes)
            .sum()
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
    /// The data tier its nodes advertise (`additionalConfig.node.attr.temp`,
    /// ADR-077 amendment 1): what ISM allocation and the hot-placement
    /// template require. `None` for an untiered pool, which then renders no
    /// `additionalConfig` at all — the pre-tier bytes.
    pub temp: Option<String>,
    /// The pool as read off the CR, and the model's reading of it — `None`
    /// for a pool this console is creating. What lets a save put back
    /// everything the model does not name (scheduling, extra resources, a
    /// request below the limit, `additionalConfig`, its own annotations and
    /// volume claim): the model only overwrites what was edited.
    read: Option<Box<(Map<String, Value>, Pool)>>,
    /// Zones (> 1) and the deployment's name, for a pool this console is
    /// creating: rendered as the zone env var and a hard spread over servers.
    /// Not part of the model's equality, and never set on a pool read off a
    /// CR — that one keeps its spread exactly as read.
    zones: Option<(u32, String)>,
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
            &self.temp,
        ) == (
            o.kind,
            o.replicas,
            &o.disk,
            &o.memory,
            &o.cpu_request,
            &o.cpu_limit,
            &o.roles,
            &o.temp,
        )
    }
}

impl Eq for Pool {}

impl Pool {
    /// A pool this console is creating: nothing read off a CR to carry.
    // One argument per field the model names; a builder would only rename them.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        kind: PoolKind,
        replicas: u32,
        disk: &str,
        memory: &str,
        cpu_request: &str,
        cpu_limit: &str,
        roles: Vec<String>,
        temp: Option<&str>,
    ) -> Pool {
        Pool {
            kind,
            replicas,
            disk: disk.to_string(),
            memory: memory.to_string(),
            cpu_request: cpu_request.to_string(),
            cpu_limit: cpu_limit.to_string(),
            roles,
            temp: temp.map(String::from),
            read: None,
            zones: None,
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
                if let Some(t) = &self.temp {
                    set(&mut out, &["additionalConfig", TEMP_ATTR], json!(t));
                }
                for (side, cpu) in [("requests", &self.cpu_request), ("limits", &self.cpu_limit)] {
                    set(&mut out, &["resources", side, "memory"], json!(self.memory));
                    set(&mut out, &["resources", side, "cpu"], json!(cpu));
                }
                out.insert("persistence".into(), persistence.clone());
                if let Some((zones, deployment)) =
                    self.zones.as_ref().filter(|_| self.read.is_none())
                {
                    self.render_zones(&mut out, *zones, deployment);
                }
                Value::Object(out)
            }
        }
    }

    /// The zone env var (appended to any `env` the pool has, never twice) and
    /// the spread: at most one pod of this pool more on one server than on
    /// another (`maxSkew` 1), at least `zones` servers used (`minDomains`),
    /// and a pod that cannot keep that stays Pending rather than doubling up
    /// (`DoNotSchedule`). `nodeTaintsPolicy: Honor` leaves tainted servers out
    /// of the count, as the server count does.
    fn render_zones(&self, out: &mut Map<String, Value>, zones: u32, deployment: &str) {
        let env = out.entry("env").or_insert_with(|| json!([]));
        if let Value::Array(vars) = env {
            if !vars.iter().any(|v| v["name"] == ZONE_ATTR) {
                vars.push(json!({ "name": ZONE_ATTR, "valueFrom": { "fieldRef": { "fieldPath": "spec.nodeName" } } }));
            }
        }
        out.insert(
            "topologySpreadConstraints".into(),
            json!([{
                "maxSkew": 1,
                "topologyKey": HOSTNAME,
                "whenUnsatisfiable": "DoNotSchedule",
                "minDomains": zones,
                "nodeTaintsPolicy": "Honor",
                "labelSelector": { "matchLabels": {
                    "opensearch.org/opensearch-cluster": deployment,
                    "opensearch.org/opensearch-nodepool": self.kind.component(),
                } }
            }]),
        );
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
        if self.temp != was.temp {
            match &self.temp {
                Some(t) => set(&mut out, &["additionalConfig", TEMP_ATTR], json!(t)),
                None => {
                    if let Some(Value::Object(ac)) = out.get_mut("additionalConfig") {
                        ac.remove(TEMP_ATTR);
                    }
                }
            }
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
            temp: v
                .pointer("/additionalConfig")
                .and_then(|ac| ac.get(TEMP_ATTR))
                .and_then(Value::as_str)
                .map(String::from),
            read: None,
            zones: None,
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

/// How many zones a deployment's CR spreads over: the `minDomains` of the hot
/// pool's spread over servers, else 1. Read off the pods' own constraint
/// rather than an annotation, so it cannot disagree with what is scheduled.
pub fn zones_of(data: &Value) -> u32 {
    data.pointer("/spec/nodePools")
        .and_then(Value::as_array)
        .and_then(|pools| {
            pools
                .iter()
                .find(|p| p["component"] == PoolKind::Hot.component())
        })
        .and_then(|hot| hot["topologySpreadConstraints"].as_array())
        .and_then(|cs| cs.iter().find(|c| c["topologyKey"] == HOSTNAME))
        .and_then(|c| c["minDomains"].as_u64())
        .and_then(|z| u32::try_from(z).ok())
        .filter(|z| *z > 1)
        .unwrap_or(1)
}

/// The roles of a coordinating-only pool (ADR-077 amendment 4): none. The
/// CRD wants `roles` present, not non-empty, and operator 3.0.0 boots such a
/// node as coordinating-only — checked live before this shipped (plan
/// 2026-12-29 Task 1). It reads back as `[]` ([`Pool::from_value`]), so a
/// save never turns it into a data node.
pub const COORD_ROLES: [&str; 0] = [];

/// A pool edit a save cannot make (ADR-077 amendment 4): adding or removing
/// a pool other than ML or coordinating, or removing one the deployment does
/// not have. The request's fault, so a 400 (`api::apply_error`), never a 500.
#[derive(Debug)]
pub struct PoolEditError(pub String);

impl std::fmt::Display for PoolEditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PoolEditError {}

/// Only ML and coordinating are added, resized or removed through a save;
/// warm, cold and masters move data or the cluster manager (#294).
fn dedicated_only(kind: PoolKind) -> Result<()> {
    match kind {
        PoolKind::Ml | PoolKind::Coord => Ok(()),
        other => Err(PoolEditError(format!(
            "the {:?} pool is not one a save adds or removes (only ml and coord)",
            other.component()
        ))
        .into()),
    }
}

/// A new dedicated pool: ML runs models (`ml`), coordinating holds no role
/// ([`COORD_ROLES`]); the CPU is the size's, else it follows the memory.
fn dedicated_pool(kind: PoolKind, size: &TierSize) -> Pool {
    let roles = match kind {
        PoolKind::Ml => vec!["ml".to_string()],
        _ => COORD_ROLES.map(String::from).to_vec(),
    };
    let (req, lim) = size
        .cpu
        .clone()
        .or_else(|| tiers::cpu_for(kind, &size.memory))
        .unwrap_or_default();
    Pool::new(
        kind,
        size.nodes,
        &size.disk,
        &size.memory,
        &req,
        &lim,
        roles,
        None,
    )
}

/// The 3 dedicated cluster managers of ADR-077 decision 6, fixed at create
/// until PR4 makes them editable.
fn masters_pool() -> Pool {
    let (req, lim) = tiers::cpu_for(PoolKind::Masters, tiers::MASTER_MEMORY).unwrap_or_default();
    Pool::new(
        PoolKind::Masters,
        tiers::DEDICATED_MASTERS,
        tiers::MASTER_DISK,
        tiers::MASTER_MEMORY,
        &req,
        &lim,
        vec!["cluster_manager".to_string()],
        None,
    )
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
                None,
            )],
        }
    }

    /// A new hot-only deployment. Up to [`tiers::MASTERS_ABOVE`] nodes it is
    /// exactly [`Topology::legacy`] — the pre-tier bytes. Above that, the
    /// masters rule (ADR-077 decision 6) holds here too: the `nodes` pool
    /// keeps `data` and `ingest`, 3 dedicated `masters` take the cluster
    /// manager role, and no pool advertises a tier.
    pub fn untiered(
        replicas: u32,
        disk: &str,
        memory: &str,
        cpu_request: &str,
        cpu_limit: &str,
    ) -> Topology {
        if !tiers::needs_dedicated_masters(replicas) {
            return Topology::legacy(replicas, disk, memory, cpu_request, cpu_limit);
        }
        Topology {
            pools: vec![
                Pool::new(
                    PoolKind::Hot,
                    replicas,
                    disk,
                    memory,
                    cpu_request,
                    cpu_limit,
                    vec!["data".to_string(), "ingest".to_string()],
                    None,
                ),
                masters_pool(),
            ],
        }
    }

    /// A new tiered deployment (ADR-077 amendment 1): `nodes` is the hot tier,
    /// `warm` and/or `cold` its colder pools, each advertising its tier as
    /// `node.attr.temp`. Above [`tiers::MASTERS_ABOVE`] OpenSearch nodes the
    /// cluster managers move to 3 dedicated `masters` (decision 6) and the
    /// data pools stop being master-eligible; at 5 or fewer they stay on
    /// `nodes`. A tier's CPU, when not given, follows its memory
    /// ([`tiers::cpu_for`]).
    pub fn tiered(set: &TierSet) -> Topology {
        let masters = tiers::needs_dedicated_masters(set.nodes());
        let roles = |r: &[&str]| r.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let hot_roles = if masters {
            roles(&["data", "ingest"])
        } else {
            roles(&["cluster_manager", "data", "ingest"])
        };
        let tier_pool = |t: tiers::Tier, size: &TierSize, r: Vec<String>| {
            let (req, lim) = size
                .cpu
                .clone()
                .or_else(|| tiers::cpu_for(t.kind(), &size.memory))
                .unwrap_or_default();
            Pool::new(
                t.kind(),
                size.nodes,
                &size.disk,
                &size.memory,
                &req,
                &lim,
                r,
                Some(t.name()),
            )
        };
        let mut pools = vec![tier_pool(tiers::Tier::Hot, &set.hot, hot_roles)];
        if let Some(warm) = &set.warm {
            pools.push(tier_pool(tiers::Tier::Warm, warm, roles(&["data"])));
        }
        if let Some(cold) = &set.cold {
            pools.push(tier_pool(tiers::Tier::Cold, cold, roles(&["data"])));
        }
        if masters {
            pools.push(masters_pool());
        }
        Topology { pools }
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
    /// roles and tier stay as read (a day-2 master change moves them, not a
    /// save), and every other pool is carried untouched. `cpu: None` keeps the
    /// CPU as read too: a tiered hot pool's CPU came from its memory at create,
    /// and the form's size preset (all it knows) would otherwise rewrite it —
    /// a rolling restart nobody asked for.
    pub fn with_hot(
        mut self,
        replicas: u32,
        disk: &str,
        memory: &str,
        cpu: Option<(&str, &str)>,
    ) -> Topology {
        let hot = self.hot_mut();
        hot.replicas = replicas;
        hot.disk = disk.to_string();
        hot.memory = memory.to_string();
        if let Some((request, limit)) = cpu {
            hot.cpu_request = request.to_string();
            hot.cpu_limit = limit.to_string();
        }
        self
    }

    /// Set the CPU of every pool `cpu` names (ADR-077 amendment 3) — already
    /// checked by [`tiers::parse_cpu`]; Dashboards is not a node pool and is
    /// left to its own spec. A pool read off a CR renders the change through
    /// [`Pool::render`]'s field-wise carry, so nothing else on it moves. A
    /// named pool the deployment does not have is refused: a save never adds
    /// a pool by naming its CPU.
    pub fn with_cpu(mut self, cpu: &tiers::CpuMap) -> Result<Topology> {
        for (pool, (request, limit)) in cpu {
            let tiers::CpuPool::Pool(kind) = *pool else {
                continue;
            };
            let Some(p) = self.pools.iter_mut().find(|p| p.kind == kind) else {
                return Err(PoolEditError(format!(
                    "cpu: the deployment has no {:?} pool",
                    kind.component()
                ))
                .into());
            };
            p.cpu_request = request.clone();
            p.cpu_limit = limit.clone();
        }
        Ok(self)
    }

    /// Spread a NEW deployment's pools over `zones` servers (ADR-077
    /// amendment 2). One zone is today's manifest, untouched; a pool read off
    /// a CR is not changed (a save restates its spread as read).
    pub fn with_zones(mut self, zones: u32, deployment: &str) -> Topology {
        if zones > 1 {
            for p in self.pools.iter_mut().filter(|p| p.read.is_none()) {
                p.zones = Some((zones, deployment.to_string()));
            }
        }
        self
    }

    /// A NEW deployment's dedicated ML and coordinating pools (ADR-077
    /// amendment 4), then the masters rule over every OpenSearch node —
    /// these count too (#292): above [`tiers::MASTERS_ABOVE`] without
    /// dedicated masters, the hot pool gives up `cluster_manager` to 3 of
    /// them, as [`Topology::untiered`] and [`Topology::tiered`] do.
    pub fn with_new_dedicated(
        mut self,
        ml: Option<&TierSize>,
        coord: Option<&TierSize>,
    ) -> Topology {
        for (kind, size) in [(PoolKind::Ml, ml), (PoolKind::Coord, coord)] {
            if let Some(size) = size {
                self.pools.retain(|p| p.kind != kind);
                self.pools.push(dedicated_pool(kind, size));
            }
        }
        let nodes: u32 = self
            .pools
            .iter()
            .filter(|p| p.kind != PoolKind::Masters)
            .map(|p| p.replicas)
            .sum();
        if tiers::needs_dedicated_masters(nodes)
            && !self.pools.iter().any(|p| p.kind == PoolKind::Masters)
        {
            self.hot_mut().roles.retain(|r| r != "cluster_manager");
            self.pools.push(masters_pool());
        }
        self.pools.sort_by_key(|p| p.kind);
        self
    }

    /// A save's ML or coordinating pool (amendment 4): resized when the
    /// deployment has it — count, memory, disk, and the CPU only when given
    /// (amendment 3) — else added, spread over the deployment's `zones` like
    /// every new pool. Never moves the cluster manager: that is #294's
    /// migration, whatever the node count becomes.
    pub fn with_dedicated(
        mut self,
        kind: PoolKind,
        size: &TierSize,
        zones: u32,
        deployment: &str,
    ) -> Result<Topology> {
        dedicated_only(kind)?;
        if let Some(p) = self.pools.iter_mut().find(|p| p.kind == kind) {
            p.replicas = size.nodes;
            p.memory = size.memory.clone();
            p.disk = size.disk.clone();
            if let Some((request, limit)) = &size.cpu {
                p.cpu_request = request.clone();
                p.cpu_limit = limit.clone();
            }
            return Ok(self);
        }
        let mut pool = dedicated_pool(kind, size);
        if zones > 1 {
            pool.zones = Some((zones, deployment.to_string()));
        }
        self.pools.push(pool);
        self.pools.sort_by_key(|p| p.kind);
        Ok(self)
    }

    /// A save that removes the ML or coordinating pool (amendment 4): the
    /// operator drains it — they hold no shards — and its PVCs stay behind.
    pub fn without(mut self, kind: PoolKind) -> Result<Topology> {
        dedicated_only(kind)?;
        if !self.pools.iter().any(|p| p.kind == kind) {
            return Err(PoolEditError(format!(
                "the deployment has no {:?} pool to remove",
                kind.component()
            ))
            .into());
        }
        self.pools.retain(|p| p.kind != kind);
        Ok(self)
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

    /// The pods this topology starts, for the fit (ADR-077 amendment 3): one
    /// per replica, at its CPU request and memory, spread one per server when
    /// the deployment has zones (`spread`). Against `before` (a save)
    /// only the pools whose CPU, memory or replica count changed, and those
    /// the operator rolls give their current pods back (the second list): a
    /// pool that did not change starts nothing.
    pub fn demand(
        &self,
        before: Option<&Topology>,
        spread: bool,
    ) -> (Vec<crate::capacity::PodDemand>, Vec<PoolKind>) {
        let res = |p: &Pool| {
            (
                p.replicas,
                tiers::parse_cpu_millis(&p.cpu_request).unwrap_or(0),
                crate::capacity::parse_qty_bytes(&p.memory),
            )
        };
        let (mut pods, mut back) = (Vec::new(), Vec::new());
        for p in &self.pools {
            if let Some(was) = before.and_then(|b| b.pools.iter().find(|q| q.kind == p.kind)) {
                if res(was) == res(p) {
                    continue;
                }
                back.push(p.kind);
            }
            let (replicas, cpu_millis, mem_bytes) = res(p);
            pods.extend((0..replicas).map(|_| crate::capacity::PodDemand {
                pool: p.kind.component().to_string(),
                cpu_millis,
                mem_bytes,
                spread,
            }));
        }
        (pods, back)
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
            None,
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
            .with_hot(5, "20Gi", "4Gi", Some(("1", "2")))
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
            .with_hot(3, "10Gi", "4Gi", Some(("500m", "1")))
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
        let saved = read.with_hot(5, "40Gi", "4Gi", Some(("1", "2")));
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

    fn tier(nodes: u32, memory: &str, disk: &str) -> TierSize {
        TierSize {
            nodes,
            memory: memory.into(),
            disk: disk.into(),
            cpu: None,
        }
    }

    fn size(nodes: u32) -> TierSize {
        tier(nodes, "2Gi", "32Gi")
    }

    fn default_tiers() -> Topology {
        Topology::tiered(&TierSet {
            hot: tier(3, "2Gi", "32Gi"),
            warm: Some(tier(2, "2Gi", "256Gi")),
            cold: Some(tier(2, "2Gi", "1024Gi")),
        })
    }

    #[test]
    fn zones_put_the_server_and_a_hard_spread_on_every_pool() {
        let set = TierSet {
            hot: size(3),
            warm: Some(size(3)),
            cold: None,
        };
        let pools = Topology::tiered(&set)
            .with_zones(3, "logs")
            .render(&json!({}));
        assert_eq!(pools.len(), 3, "hot, warm and the masters (6 nodes)");
        for p in &pools {
            let c = p["component"].as_str().unwrap();
            assert_eq!(
                p["env"],
                json!([{ "name": "node.attr.zone", "valueFrom": { "fieldRef": { "fieldPath": "spec.nodeName" } } }])
            );
            assert_eq!(
                p["topologySpreadConstraints"],
                json!([{
                    "maxSkew": 1, "topologyKey": "kubernetes.io/hostname", "whenUnsatisfiable": "DoNotSchedule",
                    "minDomains": 3, "nodeTaintsPolicy": "Honor",
                    "labelSelector": { "matchLabels": {
                        "opensearch.org/opensearch-cluster": "logs", "opensearch.org/opensearch-nodepool": c
                    } }
                }])
            );
        }
    }

    #[test]
    fn one_zone_renders_as_before() {
        let t = Topology::untiered(3, "5Gi", "2Gi", "500m", "1");
        assert_eq!(
            t.clone().with_zones(1, "logs").render(&json!({})),
            t.render(&json!({}))
        );
    }

    #[test]
    fn the_zone_count_reads_back_from_the_hot_pool() {
        let pools = Topology::untiered(3, "5Gi", "2Gi", "500m", "1")
            .with_zones(2, "logs")
            .render(&json!({}));
        assert_eq!(zones_of(&json!({ "spec": { "nodePools": pools } })), 2);
        assert_eq!(zones_of(&json!({ "spec": { "nodePools": [] } })), 1);
        let plain = Topology::untiered(3, "5Gi", "2Gi", "500m", "1").render(&json!({}));
        assert_eq!(zones_of(&json!({ "spec": { "nodePools": plain } })), 1);
    }

    /// A save restates a zoned pool as read: env and spread survive, and a
    /// zones call on a read topology adds nothing.
    #[test]
    fn a_save_keeps_a_zoned_pools_spread() {
        let rendered = Topology::untiered(3, "5Gi", "2Gi", "500m", "1")
            .with_zones(3, "logs")
            .render(&longhorn());
        let saved = Topology::from_cr(&cr(json!(rendered)))
            .unwrap()
            .unwrap()
            .with_zones(3, "logs")
            .with_hot(3, "5Gi", "2Gi", None)
            .render(&longhorn());
        assert_eq!(saved, rendered);
    }

    #[test]
    fn hot_and_cold_at_five_nodes_keep_cluster_manager_on_hot() {
        let t = Topology::tiered(&TierSet {
            hot: size(3),
            warm: None,
            cold: Some(size(2)),
        });
        let kinds: Vec<_> = t.pools().iter().map(|p| p.kind).collect();
        assert_eq!(kinds, [PoolKind::Hot, PoolKind::Cold]);
        assert!(t.hot().roles.contains(&"cluster_manager".to_string()));
        assert_eq!(t.hot().temp.as_deref(), Some("hot"));
        assert_eq!(t.pools()[1].temp.as_deref(), Some("cold"));
    }

    #[test]
    fn hot_and_cold_above_five_get_masters() {
        let t = Topology::tiered(&TierSet {
            hot: size(4),
            warm: None,
            cold: Some(size(2)),
        });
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
        assert_eq!(t.hot().replicas, 6);
        assert_eq!(t.pools()[1].kind, PoolKind::Masters);
        let pools = t.render(&longhorn());
        assert!(pools[0].get("additionalConfig").is_none());
        assert_eq!(pools[1]["roles"], json!(["cluster_manager"]));
    }

    #[test]
    fn tiered_default_has_three_tiers_and_dedicated_masters() {
        let pools = default_tiers().render(&longhorn());
        let comps: Vec<&str> = pools
            .iter()
            .map(|p| p["component"].as_str().unwrap())
            .collect();
        assert_eq!(comps, ["nodes", "warm", "cold", "masters"]);
        let (hot, warm, cold, masters) = (&pools[0], &pools[1], &pools[2], &pools[3]);
        assert_eq!(hot["roles"], json!(["data", "ingest"]));
        assert_eq!(hot["additionalConfig"]["node.attr.temp"], "hot");
        assert_eq!(hot["resources"]["requests"]["cpu"], "500m");
        assert_eq!(hot["resources"]["limits"]["cpu"], "1");
        assert_eq!(hot["replicas"], 3);
        assert_eq!(warm["roles"], json!(["data"]));
        assert_eq!(warm["additionalConfig"]["node.attr.temp"], "warm");
        assert_eq!(warm["diskSize"], "256Gi");
        assert_eq!(cold["roles"], json!(["data"]));
        assert_eq!(cold["additionalConfig"]["node.attr.temp"], "cold");
        assert_eq!(masters["replicas"], 3);
        assert_eq!(masters["roles"], json!(["cluster_manager"]));
        assert_eq!(masters["resources"]["requests"]["memory"], "2Gi");
        assert_eq!(masters["resources"]["limits"]["memory"], "2Gi");
        assert_eq!(masters["diskSize"], "5Gi");
        assert!(masters.get("additionalConfig").is_none());
        for p in &pools {
            assert!(p.get("jvm").is_none(), "{p}");
        }
    }

    #[test]
    fn a_tier_cpu_given_at_create_is_used_and_its_limit_doubled_by_the_caller() {
        let mut hot = tier(3, "8Gi", "128Gi");
        hot.cpu = Some(("3".into(), "6".into()));
        let pools = Topology::tiered(&TierSet {
            hot,
            warm: Some(tier(2, "2Gi", "64Gi")),
            cold: Some(tier(2, "2Gi", "64Gi")),
        })
        .render(&longhorn());
        assert_eq!(pools[0]["resources"]["requests"]["cpu"], "3");
        assert_eq!(pools[0]["resources"]["limits"]["cpu"], "6");
        // Derived from memory when not given: warm 2Gi / 8 → floor 500m.
        assert_eq!(pools[1]["resources"]["requests"]["cpu"], "500m");
    }

    #[test]
    fn five_nodes_keep_cluster_manager_on_hot() {
        let pools = Topology::tiered(&TierSet {
            hot: tier(3, "2Gi", "32Gi"),
            warm: Some(tier(1, "2Gi", "64Gi")),
            cold: Some(tier(1, "2Gi", "64Gi")),
        })
        .render(&longhorn());
        let comps: Vec<&str> = pools
            .iter()
            .map(|p| p["component"].as_str().unwrap())
            .collect();
        assert_eq!(comps, ["nodes", "warm", "cold"]);
        assert_eq!(
            pools[0]["roles"],
            json!(["cluster_manager", "data", "ingest"])
        );
    }

    #[test]
    fn a_tiered_cr_reads_back_equal() {
        let t = default_tiers();
        let read = Topology::from_cr(&cr(json!(t.render(&longhorn()))))
            .unwrap()
            .unwrap();
        assert_eq!(read, t);
        assert_eq!(read.pools()[1].temp.as_deref(), Some("warm"));
    }

    #[test]
    fn a_save_keeps_a_tiered_hot_pools_cpu_and_temp() {
        let rendered = default_tiers().render(&longhorn());
        let saved = Topology::from_cr(&cr(json!(rendered)))
            .unwrap()
            .unwrap()
            .with_hot(3, "32Gi", "2Gi", None)
            .render(&longhorn());
        assert_eq!(saved, rendered);
    }

    #[test]
    fn an_untiered_pool_never_gets_an_additional_config() {
        let pools = Topology::legacy(3, "10Gi", "2Gi", "500m", "1").render(&longhorn());
        assert!(pools[0].get("additionalConfig").is_none());
    }

    fn cpu_map(entries: &[(tiers::CpuPool, &str, &str)]) -> tiers::CpuMap {
        entries
            .iter()
            .map(|(p, r, l)| (*p, (r.to_string(), l.to_string())))
            .collect()
    }

    fn six_nodes() -> Topology {
        Topology::tiered(&TierSet {
            hot: size(3),
            warm: Some(size(3)),
            cold: None,
        })
    }

    #[test]
    fn a_new_topology_demands_every_pod() {
        let t = six_nodes();
        let (pods, back) = t.demand(None, false);
        assert!(back.is_empty());
        let count = |pool: &str| pods.iter().filter(|p| p.pool == pool).count();
        assert_eq!((count("nodes"), count("warm"), count("masters")), (3, 3, 3));
        let hot = t.pools().iter().find(|p| p.kind == PoolKind::Hot).unwrap();
        let first = pods.iter().find(|p| p.pool == "nodes").unwrap();
        assert_eq!(
            (first.cpu_millis, first.mem_bytes),
            (tiers::parse_cpu_millis(&hot.cpu_request).unwrap(), 2 << 30)
        );
    }

    #[test]
    fn a_save_with_no_resource_change_demands_nothing() {
        let t = six_nodes();
        let (pods, back) = t.clone().demand(Some(&t), false);
        assert!(pods.is_empty() && back.is_empty(), "{pods:?} {back:?}");
    }

    #[test]
    fn a_changed_pool_demands_all_its_pods_and_gives_back() {
        let before = six_nodes();
        let after = before
            .clone()
            .with_cpu(&cpu_map(&[(
                tiers::CpuPool::Pool(PoolKind::Warm),
                "1",
                "2",
            )]))
            .unwrap();
        let (pods, back) = after.demand(Some(&before), true);
        assert_eq!(back, vec![PoolKind::Warm]);
        assert_eq!(pods.len(), 3);
        assert!(pods
            .iter()
            .all(|p| p.pool == "warm" && p.cpu_millis == 1000));
    }

    #[test]
    fn a_cpu_map_changes_only_the_named_pools() {
        use tiers::CpuPool::Pool as P;
        let set = TierSet {
            hot: size(3),
            warm: Some(size(3)),
            cold: None,
        };
        let warm_before = Topology::tiered(&set).pools()[1].clone();
        let t = Topology::tiered(&set)
            .with_cpu(&cpu_map(&[
                (P(PoolKind::Hot), "2", "4"),
                (P(PoolKind::Masters), "1", "2"),
            ]))
            .unwrap();
        let by = |k: PoolKind| t.pools().iter().find(|p| p.kind == k).unwrap().clone();
        assert_eq!(
            (
                by(PoolKind::Hot).cpu_request.as_str(),
                by(PoolKind::Hot).cpu_limit.as_str()
            ),
            ("2", "4")
        );
        assert_eq!(
            (
                by(PoolKind::Masters).cpu_request.as_str(),
                by(PoolKind::Masters).cpu_limit.as_str()
            ),
            ("1", "2")
        );
        assert_eq!(by(PoolKind::Warm), warm_before);
    }

    #[test]
    fn a_cpu_map_naming_a_missing_pool_is_refused() {
        let e = Topology::legacy(3, "10Gi", "2Gi", "500m", "1")
            .with_cpu(&cpu_map(&[(
                tiers::CpuPool::Pool(PoolKind::Cold),
                "1",
                "2",
            )]))
            .unwrap_err();
        assert!(format!("{e:#}").contains("cold"), "{e:#}");
    }

    #[test]
    fn a_cpu_map_ignores_dashboards() {
        let t = Topology::legacy(3, "10Gi", "2Gi", "500m", "1");
        let same = t
            .clone()
            .with_cpu(&cpu_map(&[(tiers::CpuPool::Dashboards, "300m", "600m")]))
            .unwrap();
        assert_eq!(same, t);
    }

    #[test]
    fn a_read_pool_takes_only_its_new_cpu() {
        let data = cr(json!([
            { "component": "nodes", "replicas": 3, "diskSize": "10Gi", "roles": ["data", "ingest"],
              "resources": { "requests": { "memory": "2Gi", "cpu": "500m" }, "limits": { "memory": "2Gi", "cpu": "1" } } },
            { "component": "warm", "replicas": 2, "diskSize": "256Gi", "roles": ["data"],
              "nodeSelector": { "disk": "hdd" },
              "resources": { "requests": { "memory": "2Gi", "cpu": "500m" }, "limits": { "memory": "2Gi", "cpu": "2" } } }
        ]));
        let pools = Topology::from_cr(&data)
            .unwrap()
            .unwrap()
            .with_cpu(&cpu_map(&[(
                tiers::CpuPool::Pool(PoolKind::Warm),
                "1",
                "2",
            )]))
            .unwrap()
            .render(&longhorn());
        let warm = &pools[1];
        assert_eq!(warm["nodeSelector"], json!({ "disk": "hdd" }));
        assert_eq!(warm["resources"]["requests"]["cpu"], "1");
        assert_eq!(warm["resources"]["limits"]["cpu"], "2");
        assert_eq!(warm["resources"]["requests"]["memory"], "2Gi");
        assert_eq!(warm["resources"]["limits"]["memory"], "2Gi");
    }

    fn kinds(t: &Topology) -> Vec<PoolKind> {
        t.pools().iter().map(|p| p.kind).collect()
    }

    fn of(t: &Topology, kind: PoolKind) -> &Pool {
        t.pools().iter().find(|p| p.kind == kind).unwrap()
    }

    fn cpu_of(p: &Pool) -> (&str, &str) {
        (p.cpu_request.as_str(), p.cpu_limit.as_str())
    }

    fn legacy_cr() -> serde_json::Value {
        let hot = Topology::legacy(3, "30Gi", "4Gi", "1", "2").render(&longhorn());
        cr(json!([hot[0]]))
    }

    /// ADR-077 amendment 4: ML is `["ml"]`, coordinating [`COORD_ROLES`];
    /// their CPU follows their memory (2 GB and 4 GB per vCPU). Five
    /// OpenSearch nodes in all keep the cluster manager on hot.
    #[test]
    fn dedicated_pools_render_with_their_roles() {
        let t = Topology::untiered(3, "30Gi", "4Gi", "1", "2")
            .with_new_dedicated(Some(&tier(1, "4Gi", "20Gi")), Some(&tier(1, "4Gi", "10Gi")));
        assert_eq!(kinds(&t), [PoolKind::Hot, PoolKind::Ml, PoolKind::Coord]);
        let ml = of(&t, PoolKind::Ml);
        assert_eq!(ml.roles, ["ml"]);
        assert_eq!(cpu_of(ml), ("2", "4"));
        assert_eq!((ml.replicas, ml.disk.as_str()), (1, "20Gi"));
        let co = of(&t, PoolKind::Coord);
        assert_eq!(co.roles, COORD_ROLES.map(String::from).to_vec());
        assert_eq!(cpu_of(co), ("1", "2"));
        assert_eq!(t.hot().roles, LEGACY_ROLES.map(String::from).to_vec());
    }

    /// The masters rule counts every OpenSearch node (#292): 3 hot + 1 ML +
    /// 2 coordinating = 6 > 5, so 3 dedicated masters take the role.
    #[test]
    fn dedicated_nodes_count_for_the_masters_rule() {
        let t = Topology::untiered(3, "30Gi", "4Gi", "1", "2")
            .with_new_dedicated(Some(&tier(1, "4Gi", "20Gi")), Some(&tier(2, "4Gi", "10Gi")));
        assert_eq!(
            kinds(&t),
            [
                PoolKind::Hot,
                PoolKind::Masters,
                PoolKind::Ml,
                PoolKind::Coord
            ]
        );
        assert_eq!(t.hot().roles, ["data", "ingest"]);
    }

    #[test]
    fn a_save_adds_a_dedicated_pool_with_the_zones_spread() {
        let read = legacy_cr();
        let t = Topology::from_cr(&read)
            .unwrap()
            .unwrap()
            .with_dedicated(PoolKind::Ml, &tier(1, "4Gi", "20Gi"), 3, "abc")
            .unwrap();
        let out = t.render(&longhorn());
        assert_eq!(out[0], read["spec"]["nodePools"][0]);
        assert_eq!(out[1]["component"], "ml");
        assert_eq!(out[1]["topologySpreadConstraints"][0]["minDomains"], 3);
    }

    /// A resize keeps the CPU as read unless one is given (amendment 3: a
    /// save never rewrites a CPU it was not given).
    #[test]
    fn a_save_resizes_a_dedicated_pool_and_keeps_its_cpu() {
        let hot = Topology::legacy(3, "30Gi", "4Gi", "1", "2").render(&longhorn());
        let ml = json!({ "component": "ml", "replicas": 1, "diskSize": "20Gi", "roles": ["ml"],
            "resources": { "requests": { "memory": "4Gi", "cpu": "2" }, "limits": { "memory": "4Gi", "cpu": "4" } } });
        let t = Topology::from_cr(&cr(json!([hot[0], ml])))
            .unwrap()
            .unwrap()
            .with_dedicated(PoolKind::Ml, &tier(2, "8Gi", "30Gi"), 1, "abc")
            .unwrap();
        let ml = of(&t, PoolKind::Ml);
        assert_eq!(
            (ml.replicas, ml.memory.as_str(), ml.disk.as_str()),
            (2, "8Gi", "30Gi")
        );
        assert_eq!(cpu_of(ml), ("2", "4"));
    }

    /// Moving the cluster manager is #294's migration, never a save's.
    #[test]
    fn a_save_never_adds_masters_for_dedicated_pools() {
        let t = Topology::from_cr(&legacy_cr())
            .unwrap()
            .unwrap()
            .with_dedicated(PoolKind::Coord, &tier(3, "4Gi", "10Gi"), 1, "abc")
            .unwrap();
        assert_eq!(kinds(&t), [PoolKind::Hot, PoolKind::Coord]);
        assert_eq!(t.hot().roles, LEGACY_ROLES.map(String::from).to_vec());
        assert!(Topology::from_cr(&legacy_cr())
            .unwrap()
            .unwrap()
            .with_dedicated(PoolKind::Warm, &tier(2, "4Gi", "10Gi"), 1, "abc")
            .is_err());
    }

    #[test]
    fn without_drops_only_ml_or_coord() {
        let t = Topology::untiered(3, "30Gi", "4Gi", "1", "2")
            .with_new_dedicated(Some(&tier(1, "4Gi", "20Gi")), None);
        assert_eq!(
            kinds(&t.clone().without(PoolKind::Ml).unwrap()),
            [PoolKind::Hot]
        );
        assert!(t.clone().without(PoolKind::Hot).is_err());
        assert!(t.without(PoolKind::Warm).is_err());
    }

    #[test]
    fn without_an_absent_pool_is_refused() {
        let e = Topology::from_cr(&legacy_cr())
            .unwrap()
            .unwrap()
            .without(PoolKind::Ml)
            .unwrap_err();
        assert!(e.to_string().contains("\"ml\""), "{e}");
        assert!(e.downcast_ref::<PoolEditError>().is_some());
    }

    /// A coordinating pool read back with `roles: []` stays coordinating:
    /// reading it as the legacy roles would roll it into a data node.
    #[test]
    fn an_empty_roles_list_reads_back_empty() {
        let hot = Topology::legacy(3, "30Gi", "4Gi", "1", "2").render(&longhorn());
        let coord = json!({ "component": "coord", "replicas": 1, "diskSize": "10Gi", "roles": [] });
        let t = Topology::from_cr(&cr(json!([hot[0], coord])))
            .unwrap()
            .unwrap();
        assert!(of(&t, PoolKind::Coord).roles.is_empty());
        assert_eq!(t.render(&longhorn())[1]["roles"], json!([]));
    }
}
