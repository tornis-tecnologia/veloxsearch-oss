// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! Host-cluster capacity & health (the "Capacidade" panel).
//!
//! Unlike `metrics.rs` — which reports the health of each *OpenSearch* cluster
//! via its own `_nodes/stats` — this module reports the health of the **K3S
//! cluster underneath**: per-node CPU / memory / disk, node conditions, and a
//! "how many more OpenSearch deployments fit?" estimate. The answer the admin
//! needs before clicking Create.
//!
//! Sources (all read-only, all best-effort — any one being unavailable degrades
//! that section to `None`/`false` rather than failing the whole panel):
//!   * core `Node`            → CPU/mem capacity+allocatable, conditions, roles
//!   * `metrics.k8s.io`       → live CPU/mem *used* (same data as `kubectl top`)
//!   * core `Pod` (all ns)    → summed `requests` per node = scheduling headroom
//!   * kubelet Summary API    → host root-fs disk (via `nodes/proxy`)
//!   * `longhorn.io` `Node`   → persistent storage pool free/total
//!
//! Live trend is NOT stored here — the SPA keeps a small ring-buffer of samples
//! it polls every few seconds (matching the Overview tab), so there is no new
//! server-side time-series to manage.

use anyhow::{Context, Result};
use k8s_openapi::api::core::v1::{Node, Pod};
use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind, ListParams};
use kube::Client;
use std::collections::BTreeMap;

use crate::api::{ClusterCapacity, DeploymentFit, NodeCapacity, ResUse, ServerRoom, StoragePool};

/// A deployment is always 3 nodes (ADR-016) — the multiplier the fit estimator
/// applies to a preset's per-node requests.
const NODES_PER_DEPLOYMENT: u64 = 3;

/// Assemble the whole panel payload. The five sources run sequentially but each
/// is cheap (a couple of list calls + one tiny request per node); the dominant
/// cost is the kubelet summary fan-out over ~3 nodes.
/// Can a pod with no special toleration be scheduled on this node? Not
/// cordoned, and no taint that keeps it out (`NoSchedule`, `NoExecute`;
/// `PreferNoSchedule` only discourages). The opensearch pods carry no
/// tolerations, so this is exactly where they may go.
fn schedulable(node: &Node) -> bool {
    let Some(spec) = node.spec.as_ref() else {
        return true;
    };
    !spec.unschedulable.unwrap_or(false)
        && !spec
            .taints
            .iter()
            .flatten()
            .any(|t| matches!(t.effect.as_str(), "NoSchedule" | "NoExecute"))
}

/// How many servers a deployment's zones may spread over (ADR-077 am. 2): a
/// zone is one server, and a server counts when a pod can start there — Ready,
/// schedulable — and, when Longhorn is the storage, has a Longhorn disk, since
/// a pod scheduled where its volume cannot be placed never starts.
pub fn servers(nodes: &[NodeCapacity], longhorn: bool) -> u32 {
    nodes.iter().filter(|n| is_server(n, longhorn)).count() as u32
}

fn is_server(n: &NodeCapacity, longhorn: bool) -> bool {
    n.ready && n.schedulable && (!longhorn || n.storage.is_some())
}

/// The margin every server keeps for what the scheduler does not see — on
/// k3s allocatable ≈ capacity, and the k3s server, kubelet and containerd are
/// not pods: 10% of the server, at least 500m of CPU and 2Gi of memory
/// (ADR-077 amendment 3, the fit).
pub const RESERVE_PCT: u64 = 10;
pub const RESERVE_MIN_CPU_MILLIS: u64 = 500;
pub const RESERVE_MIN_MEM_BYTES: u64 = 2 << 30;

fn reserve(total: u64, floor: u64) -> u64 {
    (total * RESERVE_PCT / 100).max(floor)
}

/// What every server [`servers`] counts has free for a new pod: allocatable,
/// less what the pods on it already request, less the margin. A pod asking
/// more than every room never schedules, or schedules into the OS's share.
pub fn server_rooms(nodes: &[NodeCapacity], longhorn: bool) -> Vec<ServerRoom> {
    let free = |r: &ResUse, floor| {
        r.total
            .saturating_sub(r.requested.unwrap_or(0))
            .saturating_sub(reserve(r.total, floor))
    };
    nodes
        .iter()
        .filter(|n| is_server(n, longhorn))
        .map(|n| ServerRoom {
            name: n.name.clone(),
            cpu_millis: free(&n.cpu, RESERVE_MIN_CPU_MILLIS),
            mem_bytes: free(&n.mem, RESERVE_MIN_MEM_BYTES),
        })
        .collect()
}

/// `rooms` with what a save's changed pools already hold given back, server
/// by server: the operator deletes a pod before it recreates it, so a pool
/// re-applied a little bigger needs only the difference where it runs. A
/// server not among the rooms (not one a deployment can use) is ignored.
pub fn with_give_back(
    rooms: &[ServerRoom],
    back: &BTreeMap<String, (u64, u64)>,
) -> Vec<ServerRoom> {
    rooms
        .iter()
        .map(|r| {
            let (cpu, mem) = back.get(&r.name).copied().unwrap_or((0, 0));
            ServerRoom {
                name: r.name.clone(),
                cpu_millis: r.cpu_millis + cpu,
                mem_bytes: r.mem_bytes + mem,
            }
        })
        .collect()
}

/// What one pod's containers request, CPU in millicores and memory in bytes.
pub(crate) fn pod_request(spec: &k8s_openapi::api::core::v1::PodSpec) -> (u64, u64) {
    let (mut cpu, mut mem) = (0u64, 0u64);
    for c in &spec.containers {
        if let Some(req) = c.resources.as_ref().and_then(|r| r.requests.as_ref()) {
            if let Some(q) = req.get("cpu") {
                cpu += parse_cpu_millis(&q.0);
            }
            if let Some(q) = req.get("memory") {
                mem += parse_qty_bytes(&q.0);
            }
        }
    }
    (cpu, mem)
}

/// One pod a create or save would start: its pool (`nodes`, `warm`, …,
/// `dashboards`) and what it requests.
#[derive(Clone, Debug, PartialEq)]
pub struct PodDemand {
    pub pool: String,
    pub cpu_millis: u64,
    pub mem_bytes: u64,
    /// The pool spreads its pods over the servers (zones, ADR-077 amendment
    /// 2: a hard hostname spread, maxSkew 1).
    pub spread: bool,
}

/// The first pod with no server to go to: its pool, how many pods that pool
/// asked for, what each requests, and the most any server had left.
#[derive(Clone, Debug, PartialEq)]
pub struct FitError {
    pub pool: String,
    pub pods: u32,
    pub cpu_millis: u64,
    pub mem_bytes: u64,
    pub max_cpu_millis: u64,
    pub max_mem_bytes: u64,
    /// Refused by the spread: a server the pool must also use has no room.
    pub spread: bool,
}

/// `4`, `3.5`, `0.75`, `23.53` — cores, to two decimals, truncated (a free
/// room never reads more than the server has).
pub fn fmt_cpu(millis: u64) -> String {
    let (whole, frac) = (millis / 1000, (millis % 1000) / 10);
    match frac {
        0 => whole.to_string(),
        f if f % 10 == 0 => format!("{whole}.{}", f / 10),
        f => format!("{whole}.{f:02}"),
    }
}

/// `16Gi`, `6.4Gi`, `512Mi`.
pub fn fmt_mem(bytes: u64) -> String {
    let (gi, mi) = (1u64 << 30, 1u64 << 20);
    match bytes {
        b if b % gi == 0 => format!("{}Gi", b / gi),
        b if b >= gi => format!("{:.1}Gi", b as f64 / gi as f64),
        b => format!("{}Mi", b / mi),
    }
}

impl std::fmt::Display for FitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let margin = format!(
            "10% of each server, at least {} vCPU and {}, is kept for the system",
            fmt_cpu(RESERVE_MIN_CPU_MILLIS),
            fmt_mem(RESERVE_MIN_MEM_BYTES),
        );
        if self.spread {
            return write!(
                f,
                "{}: {} × {} vCPU / {} memory must spread one per server (zones), and a server has no room for one ({margin})",
                self.pool,
                self.pods,
                fmt_cpu(self.cpu_millis),
                fmt_mem(self.mem_bytes),
            );
        }
        let short = match (
            self.cpu_millis > self.max_cpu_millis,
            self.mem_bytes > self.max_mem_bytes,
        ) {
            (true, true) => "CPU and memory",
            (true, false) => "CPU",
            (false, true) => "memory",
            (false, false) => "room for all of them",
        };
        write!(
            f,
            "{}: not enough free {short} — {} × {} vCPU / {} memory; the servers have at most {} vCPU and {} free on one ({margin})",
            self.pool,
            self.pods,
            fmt_cpu(self.cpu_millis),
            fmt_mem(self.mem_bytes),
            fmt_cpu(self.max_cpu_millis),
            fmt_mem(self.max_mem_bytes),
        )
    }
}

impl std::error::Error for FitError {}

/// Whether `pods` can all start in `rooms` (ADR-077 amendment 3, the fit).
/// Best fit, largest first: each pod, by CPU then memory, goes to the server
/// with the least CPU left that still has room for its CPU and its memory —
/// packing, so a set that fits is not refused for the order it was tried in.
/// A spread pod (a zoned pool) may only go to a server holding the fewest of
/// its pool so far, as the scheduler's hard hostname spread allows. A refusal
/// reports the largest rooms as listed — what the room line shows.
pub fn fit(rooms: &[ServerRoom], pods: &[PodDemand]) -> Result<(), FitError> {
    let mut left: Vec<(u64, u64)> = rooms.iter().map(|r| (r.cpu_millis, r.mem_bytes)).collect();
    let mut held: BTreeMap<(&str, usize), u32> = BTreeMap::new();
    let mut order: Vec<&PodDemand> = pods.iter().collect();
    order.sort_by_key(|p| std::cmp::Reverse((p.cpu_millis, p.mem_bytes)));
    for p in order {
        let count = |i: usize| held.get(&(p.pool.as_str(), i)).copied().unwrap_or(0);
        let fewest = (0..left.len()).map(count).min().unwrap_or(0);
        let best = (0..left.len())
            .filter(|&i| left[i].0 >= p.cpu_millis && left[i].1 >= p.mem_bytes)
            .filter(|&i| !p.spread || count(i) == fewest)
            .min_by_key(|&i| left[i]);
        let Some(i) = best else {
            let fits_somewhere = left
                .iter()
                .any(|(c, m)| *c >= p.cpu_millis && *m >= p.mem_bytes);
            return Err(FitError {
                pool: p.pool.clone(),
                pods: pods.iter().filter(|q| q.pool == p.pool).count() as u32,
                cpu_millis: p.cpu_millis,
                mem_bytes: p.mem_bytes,
                max_cpu_millis: rooms.iter().map(|r| r.cpu_millis).max().unwrap_or(0),
                max_mem_bytes: rooms.iter().map(|r| r.mem_bytes).max().unwrap_or(0),
                spread: p.spread && fits_somewhere,
            });
        };
        left[i].0 -= p.cpu_millis;
        left[i].1 -= p.mem_bytes;
        *held.entry((p.pool.as_str(), i)).or_default() += 1;
    }
    Ok(())
}

/// The server count alone, for the create handler's zones check.
pub async fn cluster_servers() -> Result<u32> {
    Ok(cluster_capacity().await?.servers)
}

/// The rooms, only when what the pods request was read: without it every
/// server would look empty and the fit would pass anything (final review).
pub fn rooms_of(
    nodes: &[NodeCapacity],
    longhorn: bool,
    requests_read: bool,
) -> Option<Vec<ServerRoom>> {
    requests_read.then(|| server_rooms(nodes, longhorn))
}

/// What every server has free, for the fit of a create or save — the lean
/// read: nodes, every pod's requests and the Longhorn disks; no metrics and
/// no per-node kubelet call, so a save is not held up by a slow kubelet. A
/// pod listing that fails is an error (the caller skips the fit), never
/// empty servers.
pub async fn cluster_rooms() -> Result<Vec<ServerRoom>> {
    let client = crate::k8s::client().await?;
    let node_list = Api::<Node>::all(client.clone())
        .list(&ListParams::default())
        .await
        .context("listing nodes")?;
    let requested = pod_requests(&client)
        .await
        .context("listing what the pods request")?;
    let longhorn = longhorn_disks(&client).await.unwrap_or_default();
    let nodes: Vec<NodeCapacity> = node_list
        .items
        .iter()
        .map(|node| {
            let name = node.metadata.name.clone().unwrap_or_default();
            let (cpu, mem) = allocatable(node);
            let (cpu_req, mem_req) = requested.get(&name).copied().unwrap_or((0, 0));
            NodeCapacity {
                ready: conditions(node).0,
                schedulable: schedulable(node),
                cpu: ResUse {
                    total: cpu,
                    used: None,
                    requested: Some(cpu_req),
                },
                mem: ResUse {
                    total: mem,
                    used: None,
                    requested: Some(mem_req),
                },
                storage: longhorn.get(&name).map(|&(max, avail)| ResUse {
                    total: max,
                    used: Some(max.saturating_sub(avail)),
                    requested: None,
                }),
                name,
                ..Default::default()
            }
        })
        .collect();
    Ok(server_rooms(&nodes, !longhorn.is_empty()))
}

/// A node's allocatable CPU (millicores) and memory (bytes): what the
/// scheduler can hand out.
fn allocatable(node: &Node) -> (u64, u64) {
    let alloc = node.status.as_ref().and_then(|s| s.allocatable.as_ref());
    let get = |k: &str| alloc.and_then(|a| a.get(k)).map(|q| q.0.clone());
    (
        get("cpu").map(|q| parse_cpu_millis(&q)).unwrap_or(0),
        get("memory").map(|q| parse_qty_bytes(&q)).unwrap_or(0),
    )
}

/// Whether a node is Ready, and its active pressures.
fn conditions(node: &Node) -> (bool, Vec<String>) {
    let mut ready = false;
    let mut pressures = Vec::new();
    for c in node
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
    {
        let active = c.status == "True";
        match c.type_.as_str() {
            "Ready" => ready = active,
            "MemoryPressure" | "DiskPressure" | "PIDPressure" if active => {
                pressures.push(c.type_.clone())
            }
            _ => {}
        }
    }
    (ready, pressures)
}

pub async fn cluster_capacity() -> Result<ClusterCapacity> {
    let client = crate::k8s::client().await?;

    let nodes_api: Api<Node> = Api::all(client.clone());
    let node_list = nodes_api
        .list(&ListParams::default())
        .await
        .context("listing nodes")?;

    // Best-effort enrichers — an empty map just means that column reads "n/d".
    let used = node_metrics(&client).await.unwrap_or_default();
    let metrics_available = !used.is_empty();
    let (requested, requests_read) = match pod_requests(&client).await {
        Ok(r) => (r, true),
        Err(e) => {
            tracing::warn!("capacity: could not list what the pods request: {e:#}");
            (BTreeMap::new(), false)
        }
    };
    let longhorn = longhorn_disks(&client).await.unwrap_or_default();

    let mut nodes = Vec::with_capacity(node_list.items.len());
    let (mut cpu_total, mut cpu_used, mut cpu_req) = (0u64, 0u64, 0u64);
    let (mut mem_total, mut mem_used, mut mem_req) = (0u64, 0u64, 0u64);

    for node in &node_list.items {
        let name = node.metadata.name.clone().unwrap_or_default();
        let status = node.status.as_ref();

        // Allocatable is what the scheduler can actually hand out — the honest
        // denominator for "room for another deployment". Capacity ≈ allocatable
        // on K3S (tiny system reservation), so we use allocatable throughout.
        let (cpu_cap, mem_cap) = allocatable(node);

        let (n_cpu_used, n_mem_used) = used.get(&name).copied().unwrap_or((0, 0));
        let (n_cpu_req, n_mem_req) = requested.get(&name).copied().unwrap_or((0, 0));

        cpu_total += cpu_cap;
        cpu_used += n_cpu_used;
        cpu_req += n_cpu_req;
        mem_total += mem_cap;
        mem_used += n_mem_used;
        mem_req += n_mem_req;

        // Node conditions: Ready + any active *Pressure* the admin should see.
        let (ready, pressures) = conditions(node);

        let host_disk = host_disk(&client, &name)
            .await
            .map(|(total, used, _avail)| ResUse {
                total,
                used: Some(used),
                requested: None,
            });

        let storage = longhorn.get(&name).map(|&(max, avail)| ResUse {
            total: max,
            used: Some(max.saturating_sub(avail)),
            requested: None,
        });

        nodes.push(NodeCapacity {
            name,
            roles: node_roles(node),
            ready,
            pressures,
            kernel_version: status
                .and_then(|s| s.node_info.as_ref())
                .map(|i| i.kernel_version.clone())
                .unwrap_or_default(),
            cpu: ResUse {
                total: cpu_cap,
                used: metrics_available.then_some(n_cpu_used),
                requested: Some(n_cpu_req),
            },
            mem: ResUse {
                total: mem_cap,
                used: metrics_available.then_some(n_mem_used),
                requested: Some(n_mem_req),
            },
            host_disk,
            storage,
            schedulable: schedulable(node),
        });
    }

    // Cluster-wide persistent pool = sum of every node's Longhorn disks.
    let storage = if longhorn.is_empty() {
        None
    } else {
        let (mut total, mut avail) = (0u64, 0u64);
        for &(max, a) in longhorn.values() {
            total += max;
            avail += a;
        }
        Some(StoragePool {
            total,
            used: total.saturating_sub(avail),
            available: avail,
        })
    };

    let cpu_headroom = cpu_total.saturating_sub(cpu_req);
    let mem_headroom = mem_total.saturating_sub(mem_req);
    let storage_free = storage.as_ref().map(|s| s.available);
    let fit = crate::k8s::PRESET_SIZES
        .iter()
        .map(|size| deployment_fit(size, cpu_headroom, mem_headroom, storage_free))
        .collect();

    let servers = servers(&nodes, storage.is_some());
    let rooms = rooms_of(&nodes, storage.is_some(), requests_read);
    Ok(ClusterCapacity {
        servers,
        rooms,
        nodes,
        cpu: ResUse {
            total: cpu_total,
            used: metrics_available.then_some(cpu_used),
            requested: Some(cpu_req),
        },
        mem: ResUse {
            total: mem_total,
            used: metrics_available.then_some(mem_used),
            requested: Some(mem_req),
        },
        storage,
        fit,
        metrics_available,
    })
}

/// How many additional deployments of `size` fit, and which resource runs out
/// first. Uses scheduling headroom (allocatable − requested) for CPU/mem and
/// the free persistent pool for disk; each deployment costs 3× the per-node
/// preset request plus its Dashboards pod (ADR-077 amendment 4: a new
/// deployment's 250m / 1Gi, no disk). Disk is only a limiter when a
/// persistent pool is known.
fn deployment_fit(
    size: &str,
    cpu_headroom: u64,
    mem_headroom: u64,
    storage_free: Option<u64>,
) -> DeploymentFit {
    let (cpu_s, mem_s, disk_s) = crate::k8s::preset_requests(size);
    let cpu_per = parse_cpu_millis(&cpu_s).max(1) * NODES_PER_DEPLOYMENT
        + parse_cpu_millis(crate::tiers::DASHBOARDS_CPU);
    let mem_per = parse_qty_bytes(&mem_s).max(1) * NODES_PER_DEPLOYMENT
        + parse_qty_bytes(crate::tiers::DASHBOARDS_MEMORY);
    let disk_per = parse_qty_bytes(&disk_s).max(1) * NODES_PER_DEPLOYMENT;

    let by_cpu = cpu_headroom / cpu_per;
    let by_mem = mem_headroom / mem_per;
    let by_disk = storage_free.map(|f| f / disk_per);

    // Pick the binding constraint (smallest count); disk only counts if known.
    let mut count = by_cpu.min(by_mem);
    let mut limited_by = if by_cpu <= by_mem { "cpu" } else { "mem" };
    if let Some(d) = by_disk {
        if d < count {
            count = d;
            limited_by = "disk";
        }
    }

    DeploymentFit {
        size: size.to_string(),
        count,
        limited_by: limited_by.to_string(),
    }
}

/// Standard `node-role.kubernetes.io/<role>` labels → role names (control-plane,
/// etcd, master, …). Skips the rest of the (noisy) node label set.
fn node_roles(node: &Node) -> Vec<String> {
    node.metadata
        .labels
        .as_ref()
        .map(|labels| {
            labels
                .keys()
                .filter_map(|k| k.strip_prefix("node-role.kubernetes.io/"))
                .filter(|r| !r.is_empty())
                .map(|r| r.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Live CPU(millicores)/mem(bytes) used per node from metrics-server. Returns
/// an empty map (→ `metrics_available=false`) if the API is absent or denied.
async fn node_metrics(client: &Client) -> Result<BTreeMap<String, (u64, u64)>> {
    let gvk = GroupVersionKind::gvk("metrics.k8s.io", "v1beta1", "NodeMetrics");
    let api: Api<DynamicObject> = Api::all_with(client.clone(), &ApiResource::from_gvk(&gvk));
    let list = api.list(&ListParams::default()).await?;
    let mut out = BTreeMap::new();
    for item in list {
        let Some(name) = item.metadata.name.clone() else {
            continue;
        };
        let usage = item.data.get("usage");
        let cpu = usage
            .and_then(|u| u.get("cpu"))
            .and_then(|v| v.as_str())
            .map(parse_cpu_millis)
            .unwrap_or(0);
        let mem = usage
            .and_then(|u| u.get("memory"))
            .and_then(|v| v.as_str())
            .map(parse_qty_bytes)
            .unwrap_or(0);
        out.insert(name, (cpu, mem));
    }
    Ok(out)
}

/// Sum of pod `requests` (cpu millicores, mem bytes) per scheduled node — what
/// the scheduler has already committed, i.e. `kubectl describe node`'s
/// "Allocated resources". Terminated pods are excluded.
async fn pod_requests(client: &Client) -> Result<BTreeMap<String, (u64, u64)>> {
    let api: Api<Pod> = Api::all(client.clone());
    let list = api.list(&ListParams::default()).await?;
    let mut out: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for pod in list {
        let Some(spec) = pod.spec else { continue };
        let Some(node) = spec.node_name.clone() else {
            continue;
        };
        if let Some(phase) = pod.status.as_ref().and_then(|s| s.phase.as_ref()) {
            if phase == "Succeeded" || phase == "Failed" {
                continue;
            }
        }
        let (cpu, mem) = pod_request(&spec);
        let e = out.entry(node).or_default();
        e.0 += cpu;
        e.1 += mem;
    }
    Ok(out)
}

/// Host root-filesystem `(capacity, used, available)` bytes via the kubelet
/// Summary API (`/api/v1/nodes/<n>/proxy/stats/summary` → `node.fs`). `None`
/// when `nodes/proxy` is denied or the kubelet is unreachable.
async fn host_disk(client: &Client, node: &str) -> Option<(u64, u64, u64)> {
    let path = format!("/api/v1/nodes/{node}/proxy/stats/summary");
    let req = http::Request::get(path).body(Vec::new()).ok()?;
    let v: serde_json::Value = client.request(req).await.ok()?;
    let fs = v.get("node")?.get("fs")?;
    let cap = fs.get("capacityBytes")?.as_u64()?;
    let used = fs.get("usedBytes").and_then(|x| x.as_u64()).unwrap_or(0);
    let avail = fs
        .get("availableBytes")
        .and_then(|x| x.as_u64())
        .unwrap_or_else(|| cap.saturating_sub(used));
    Some((cap, used, avail))
}

/// Persistent storage pool per node `(storageMaximum, storageAvailable)` bytes,
/// summed across each Longhorn node's disks. Empty when Longhorn is not the
/// storage layer (then the panel hides the storage section). Tries the current
/// CRD version, then the older one.
async fn longhorn_disks(client: &Client) -> Result<BTreeMap<String, (u64, u64)>> {
    for version in ["v1beta2", "v1beta1"] {
        let gvk = GroupVersionKind::gvk("longhorn.io", version, "Node");
        let api: Api<DynamicObject> = Api::all_with(client.clone(), &ApiResource::from_gvk(&gvk));
        let Ok(list) = api.list(&ListParams::default()).await else {
            continue;
        };
        let mut out = BTreeMap::new();
        for item in list {
            let Some(name) = item.metadata.name.clone() else {
                continue;
            };
            let (mut max, mut avail) = (0u64, 0u64);
            if let Some(disks) = item
                .data
                .get("status")
                .and_then(|s| s.get("diskStatus"))
                .and_then(|d| d.as_object())
            {
                for disk in disks.values() {
                    max += disk
                        .get("storageMaximum")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    avail += disk
                        .get("storageAvailable")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                }
            }
            if max > 0 {
                out.insert(name, (max, avail));
            }
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }
    Ok(BTreeMap::new())
}

/// Parse a K8s CPU quantity to **millicores**: `"500m"`, `"2"`, nanocores
/// `"123456789n"` (metrics-server) and the rarer `u`/`k` suffixes.
pub(crate) fn parse_cpu_millis(s: &str) -> u64 {
    let s = s.trim();
    let num = |n: &str| n.trim().parse::<f64>().unwrap_or(0.0);
    if let Some(n) = s.strip_suffix('n') {
        (num(n) / 1_000_000.0) as u64
    } else if let Some(n) = s.strip_suffix('u') {
        (num(n) / 1_000.0) as u64
    } else if let Some(n) = s.strip_suffix('m') {
        num(n) as u64
    } else if let Some(n) = s.strip_suffix('k') {
        (num(n) * 1_000_000.0) as u64
    } else {
        (num(s) * 1000.0) as u64
    }
}

/// Parse a K8s memory/storage quantity to **bytes**: binary (`Ki`/`Mi`/`Gi`/
/// `Ti`/`Pi`/`Ei`) and decimal (`k`/`M`/`G`/`T`/`P`/`E`) suffixes, else plain.
pub(crate) fn parse_qty_bytes(s: &str) -> u64 {
    let s = s.trim();
    if s.is_empty() {
        return 0;
    }
    let num = |n: &str| n.trim().parse::<f64>().unwrap_or(0.0);
    const KI: f64 = 1024.0;
    // Binary suffixes first so "Ki" isn't mis-read as the decimal "K".
    for (suf, mult) in [
        ("Ki", KI),
        ("Mi", KI * KI),
        ("Gi", KI * KI * KI),
        ("Ti", KI * KI * KI * KI),
        ("Pi", KI.powi(5)),
        ("Ei", KI.powi(6)),
    ] {
        if let Some(n) = s.strip_suffix(suf) {
            return (num(n) * mult) as u64;
        }
    }
    for (suf, mult) in [
        ("E", 1e18),
        ("P", 1e15),
        ("T", 1e12),
        ("G", 1e9),
        ("M", 1e6),
        ("k", 1e3),
        ("K", 1e3),
    ] {
        if let Some(n) = s.strip_suffix(suf) {
            return (num(n) * mult) as u64;
        }
    }
    num(s) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_counts_ready_schedulable_storage_nodes() {
        let n = |ready, schedulable, storage: bool| NodeCapacity {
            ready,
            schedulable,
            storage: storage.then(ResUse::default),
            ..Default::default()
        };
        let nodes = [
            n(true, true, true),
            n(true, true, true),
            n(false, true, true),
            n(true, false, true),
            n(true, true, false),
        ];
        assert_eq!(servers(&nodes, true), 2);
        assert_eq!(servers(&nodes, false), 3); // no Longhorn: storage is not a criterion
    }

    const GI: u64 = 1 << 30;

    fn node(name: &str, cpu: (u64, u64), mem: (u64, u64), schedulable: bool) -> NodeCapacity {
        NodeCapacity {
            name: name.into(),
            ready: true,
            schedulable,
            cpu: ResUse {
                total: cpu.0,
                used: None,
                requested: Some(cpu.1),
            },
            mem: ResUse {
                total: mem.0,
                used: None,
                requested: Some(mem.1),
            },
            storage: Some(ResUse::default()),
            ..Default::default()
        }
    }

    fn room(name: &str, cpu_millis: u64, mem_bytes: u64) -> ServerRoom {
        ServerRoom {
            name: name.into(),
            cpu_millis,
            mem_bytes,
        }
    }

    fn pod(pool: &str, cpu_millis: u64, mem_bytes: u64) -> PodDemand {
        PodDemand {
            pool: pool.into(),
            cpu_millis,
            mem_bytes,
            spread: false,
        }
    }

    /// Room = allocatable − requested − max(10%, 500m CPU / 2Gi memory),
    /// never below 0, and only on a server a pod may use.
    #[test]
    fn server_rooms_keep_the_margin() {
        let nodes = [
            node("big", (8000, 3000), (64 * GI, 10 * GI), true),
            node("small", (4000, 1000), (8 * GI, GI), true),
            node("full", (4000, 4000), (8 * GI, 9 * GI), true),
            node("cordoned", (16000, 0), (64 * GI, 0), false),
        ];
        let rooms = server_rooms(&nodes, false);
        assert_eq!(
            rooms,
            vec![
                // 10% of 8 cores is 800m, above the 500m floor; 10% of 64Gi.
                room("big", 4200, 64 * GI - 10 * GI - 64 * GI / 10),
                // 10% of 4 cores is 400m: the 500m floor; 10% of 8Gi < 2Gi.
                room("small", 2500, 8 * GI - GI - 2 * GI),
                room("full", 0, 0),
            ]
        );
        assert!(server_rooms(&[], false).is_empty());
    }

    #[test]
    fn fit_packs_largest_first() {
        let rooms = [room("a", 4000, 64 * GI), room("b", 3000, 64 * GI)];
        let fits = [
            pod("nodes", 2000, GI),
            pod("nodes", 2000, GI),
            pod("warm", 3000, GI),
        ];
        assert_eq!(fit(&rooms, &fits), Ok(()));
        let e = fit(&rooms, &vec![pod("nodes", 3000, GI); 3]).unwrap_err();
        assert_eq!(
            (e.pool.as_str(), e.pods, e.cpu_millis, e.max_cpu_millis),
            ("nodes", 3, 3000, 4000)
        );
        assert!(e.to_string().contains("nodes"), "{e}");
    }

    /// A zoned pool spreads one per server (the hard hostname spread,
    /// maxSkew 1, ADR-077 amendment 2): a pod must go to a server holding the
    /// fewest of its pool, so a small server refuses the pool even when two
    /// big ones could take all three by packing (final review).
    #[test]
    fn fit_spreads_a_zoned_pool() {
        let rooms = [
            room("a", 1500, 64 * GI),
            room("b", 4000, 64 * GI),
            room("c", 4000, 64 * GI),
        ];
        let packed = vec![pod("nodes", 2000, GI); 3];
        assert_eq!(fit(&rooms, &packed), Ok(()));
        let spread: Vec<_> = packed
            .into_iter()
            .map(|p| PodDemand { spread: true, ..p })
            .collect();
        let e = fit(&rooms, &spread).unwrap_err();
        assert_eq!((e.pool.as_str(), e.spread), ("nodes", true));
        assert!(e.to_string().contains("one per server"), "{e}");
        let roomy = [
            room("a", 2000, 64 * GI),
            room("b", 4000, 64 * GI),
            room("c", 4000, 64 * GI),
        ];
        assert_eq!(fit(&roomy, &spread), Ok(()));
    }

    /// Without what the pods on them request, servers would look empty and
    /// the fit would pass anything: no requests read, no rooms (final review).
    #[test]
    fn rooms_need_the_pods_requests() {
        let nodes = [node("a", (8000, 0), (64 * GI, 0), true)];
        assert_eq!(rooms_of(&nodes, false, false), None);
        assert_eq!(rooms_of(&nodes, false, true).map(|r| r.len()), Some(1));
    }

    #[test]
    fn fit_refuses_on_memory() {
        let rooms = [room("a", 32000, 4 * GI)];
        let e = fit(&rooms, &[pod("warm", 500, 8 * GI)]).unwrap_err();
        assert_eq!(
            (e.pool.as_str(), e.mem_bytes, e.max_mem_bytes),
            ("warm", 8 * GI, 4 * GI)
        );
        assert!(e.to_string().contains("memory"), "{e}");
    }

    #[test]
    fn fit_with_no_server_names_the_pool() {
        let e = fit(
            &[],
            &[pod("nodes", 500, GI), pod("dashboards", 250, GI / 2)],
        )
        .unwrap_err();
        assert_eq!(
            (e.pool.as_str(), e.max_cpu_millis, e.max_mem_bytes),
            ("nodes", 0, 0)
        );
        assert_eq!(fit(&[], &[]), Ok(()));
    }

    /// A save's changed pool gives back what its own pods request on the
    /// servers they run on: re-applying it a little bigger fits when the
    /// server has that much more, though it looks full.
    #[test]
    fn a_changed_pool_gets_its_own_requests_back() {
        let rooms = [room("a", 200, 64 * GI)];
        let back = BTreeMap::from([
            ("a".to_string(), (1000, 2 * GI)),
            ("gone".to_string(), (500, GI)),
        ]);
        let pod = [pod("warm", 1100, 2 * GI)];
        assert!(fit(&rooms, &pod).is_err());
        let given = with_give_back(&rooms, &back);
        assert_eq!(given, vec![room("a", 1200, 66 * GI)]);
        assert_eq!(fit(&given, &pod), Ok(()));
    }

    /// The fit's text writes cores, never millicores beside "vCPU"; a free
    /// room is truncated, so it never reads more than the server has.
    #[test]
    fn fmt_cpu_writes_cores() {
        assert_eq!(fmt_cpu(4000), "4");
        assert_eq!(fmt_cpu(3500), "3.5");
        assert_eq!(fmt_cpu(750), "0.75");
        assert_eq!(fmt_cpu(23535), "23.53");
        assert_eq!(fmt_cpu(0), "0");
    }

    #[test]
    fn a_cordoned_or_hard_tainted_node_is_not_schedulable() {
        let node = |spec: serde_json::Value| -> Node {
            serde_json::from_value(serde_json::json!({ "metadata": { "name": "n" }, "spec": spec }))
                .unwrap()
        };
        assert!(schedulable(&node(serde_json::json!({}))));
        assert!(!schedulable(&node(
            serde_json::json!({ "unschedulable": true })
        )));
        for effect in ["NoSchedule", "NoExecute"] {
            assert!(!schedulable(&node(
                serde_json::json!({ "taints": [{ "key": "k", "effect": effect }] })
            )));
        }
        assert!(schedulable(&node(
            serde_json::json!({ "taints": [{ "key": "k", "effect": "PreferNoSchedule" }] })
        )));
    }

    #[test]
    fn cpu_millicores() {
        assert_eq!(parse_cpu_millis("500m"), 500);
        assert_eq!(parse_cpu_millis("2"), 2000);
        assert_eq!(parse_cpu_millis("4"), 4000);
        // metrics-server reports nanocores: 250m worth = 250_000_000n.
        assert_eq!(parse_cpu_millis("250000000n"), 250);
        assert_eq!(parse_cpu_millis("1500u"), 1); // microcores → ~1.5m → 1
        assert_eq!(parse_cpu_millis(""), 0);
    }

    #[test]
    fn quantity_bytes() {
        assert_eq!(parse_qty_bytes("4Gi"), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_qty_bytes("512Mi"), 512 * 1024 * 1024);
        // Node/metrics-server memory comes as Ki — must not be read as decimal K.
        assert_eq!(parse_qty_bytes("8000000Ki"), 8_000_000 * 1024);
        assert_eq!(parse_qty_bytes("1G"), 1_000_000_000);
        assert_eq!(parse_qty_bytes("1048576"), 1_048_576); // plain bytes
        assert_eq!(parse_qty_bytes(""), 0);
    }

    /// Each deployment the estimate counts carries its Dashboards pod (ADR-077
    /// amendment 4: 250m CPU, 1Gi memory) beside the 3 nodes of the preset.
    #[test]
    fn the_estimate_counts_a_dashboards_pod_per_deployment() {
        let big = 1u64 << 40;
        // small = 500m per node: 3 nodes 1500m + Dashboards 250m = 1750m
        assert_eq!(deployment_fit("small", 1749, big, None).count, 0);
        assert_eq!(deployment_fit("small", 1750, big, None).count, 1);
        // memory: 3 x 2Gi + 1Gi = 7Gi
        let gi = 1u64 << 30;
        assert_eq!(deployment_fit("small", 100_000, 7 * gi - 1, None).count, 0);
        assert_eq!(deployment_fit("small", 100_000, 7 * gi, None).count, 1);
    }

    #[test]
    fn fit_picks_binding_constraint() {
        // 4 vCPU / 4Gi free, 100Gi pool. small = 500m/2Gi/5Gi per node ×3.
        // cpu: 4000/(500*3)=2; mem: 4Gi/(2Gi*3)=0; disk: 100Gi/(5Gi*3)=6 → mem-bound, 0.
        let f = deployment_fit(
            "small",
            4000,
            4 * 1024 * 1024 * 1024,
            Some(100 * 1024 * 1024 * 1024),
        );
        assert_eq!(f.count, 0);
        assert_eq!(f.limited_by, "mem");

        // Plenty of cpu+mem, tiny disk pool → disk-bound.
        let f = deployment_fit(
            "small",
            100_000,
            200u64 * 1024 * 1024 * 1024,
            Some(20 * 1024 * 1024 * 1024),
        );
        assert_eq!(f.limited_by, "disk");
        assert_eq!(f.count, 1); // 20Gi / (5Gi*3) = 1
    }
}
