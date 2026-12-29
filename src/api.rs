// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! JSON HTTP API for the React SPA (epic: react-rewrite).
//!
//! One handler per former Leptos `#[server]` fn (see git history of `app.rs`).
//! The path under `/api` is the old `endpoint=` string verbatim, so the
//! frontend contract is unchanged at the URL level — only the transport moves
//! from Leptos server-fn POSTs to plain JSON.
//!
//! Conventions for the React side (Lane B):
//!   * No-argument reads are `GET`; everything else is `POST` with a JSON body
//!     whose field names match the old server-fn parameters.
//!   * Success returns the DTO as JSON (200), or an empty 200 for unit results.
//!   * Errors return `{ "error": "<message>" }` with a 4xx/5xx status —
//!     400 validation, 401 bad credentials, 500 from the K8s/OS layer.
//!   * `login`/`logout`/`setup_admin` set the session cookie directly on the
//!     response (no Leptos `ResponseOptions` context anymore).
//!   * SSE deployment stream stays at `GET /api/events`.

use serde::{Deserialize, Serialize};

// ─────────────────────────────── shared DTOs ───────────────────────────────
// Moved here from `app.rs` so they outlive the Leptos frontend.

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterStatus {
    pub name: String,
    pub phase: String,
    pub health: String,
    pub nodes_ready: i32,
    pub nodes_desired: i32,
    pub size: String,
    pub purpose: String,
    pub monitors: Vec<String>,
    /// Non-empty (the stack version) when the OTel observability stack is
    /// installed on this deployment — ADR-053. Rides the SSE stream, so the
    /// Integrations tab needs no extra request to pick which panel to render.
    /// Deliberately not folded into `monitors`: see `k8s::set_otel_stack`.
    #[serde(default)]
    pub otel_stack: String,
    /// The next-generation UI (workspaces + new navigation) is on. A
    /// deployment-level choice; the observability stack requires it but does
    /// not own it.
    #[serde(default)]
    pub next_ui: bool,
    /// The user asked for the new UI rather than the stack having required it.
    /// The UI uses this to say whether uninstalling the stack would revert it.
    #[serde(default)]
    pub next_ui_chosen: bool,
    /// CIDRs allowed on the public routes. Empty = open (the default).
    #[serde(default)]
    pub ip_allow_list: Vec<String>,
    pub replicas: i64,
    pub heap: String,
    /// Node memory (request = limit, e.g. "4Gi"); the operator derives the
    /// JVM heap as half of this (ADR-035).
    pub memory: String,
    pub disk: String,
    pub extra_config: String,
    pub dashboard_url: Option<String>,
    /// Public address of the OpenSearch API (ingress mode, cluster up).
    #[serde(default)]
    pub opensearch_url: Option<String>,
    /// Portforward-mode alternative to `dashboard_url` (ADR-027).
    pub dashboard_portforward: Option<String>,
    /// Identity provider in effect for this deployment's OpenSearch users
    /// (`internal` when none is configured) — ADR-045.
    #[serde(default)]
    pub auth_kind: String,
    /// OpenSearch version running now (ADR-048).
    #[serde(default)]
    pub version: String,
    /// Version the spec asks for while it differs from `version`; empty when
    /// nothing is in flight.
    #[serde(default)]
    pub target_version: String,
    /// Dashboards version — phase 2 of an upgrade lags the nodes.
    #[serde(default)]
    pub dashboards_version: String,
    /// Live upgrade state, reduced from the CR (never in-memory state, so it
    /// survives a reload and a backend restart).
    #[serde(default)]
    pub upgrade: UpgradeStatus,
    /// Newest upstream version found by the hourly check, when it is a legal
    /// upgrade for this deployment — the "Upgrade v3.8.0" tag (ADR-048 rev. 2).
    #[serde(default)]
    pub suggested_version: String,
    /// CR creation timestamp (RFC 3339); the list renders it as an age.
    #[serde(default)]
    pub created_at: String,
    /// Snapshot repository + scheduled policy (ADR-049). `configured: false`
    /// is the default and a valid state.
    #[serde(default)]
    pub snapshot: SnapshotStatus,
    /// What this deployment is doing and whether it has settled (ADR-050).
    /// The UI hides the provisioning panel and locks controls on this — it
    /// never re-derives the rule from `health`.
    #[serde(default)]
    pub activity: ActivityStatus,
    /// Whether the purpose profile and the selected monitors were actually
    /// applied (ADR-052). Defaults to `complete`, so an older client and a
    /// deployment that never deferred anything both read as fine.
    #[serde(default)]
    pub provisioning: ProvisioningStatus,
    /// Every node pool the CR has, with its size and CPU (ADR-077 amendment
    /// 3): what the Config tab's resources table lists and edits.
    #[serde(default)]
    pub pools: Vec<PoolStatus>,
    /// `spec.dashboards`' CPU request and limit, "" when the CR has none.
    #[serde(default)]
    pub dashboards_cpu: String,
    #[serde(default)]
    pub dashboards_cpu_limit: String,
    /// `spec.dashboards`' memory limit, "" when the CR has none, and the
    /// replicas asked for (ADR-077 amendment 4).
    #[serde(default)]
    pub dashboards_memory: String,
    #[serde(default)]
    pub dashboards_replicas: u32,
}

/// One node pool as the CR carries it (ADR-077 amendment 3).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PoolStatus {
    /// The pool's component: `nodes` (hot), `warm`, `cold`, `masters`, …
    pub name: String,
    pub replicas: u32,
    pub memory: String,
    pub disk: String,
    pub cpu: String,
    pub cpu_limit: String,
}

/// The deferred half of a create/save — did it happen? (ADR-052)
///
/// This exists because it used to be answerable only from the server log. A
/// deployment whose profile and monitors were never applied looked, in the API
/// and therefore in the UI, exactly like one that was fully configured: the CR
/// still carried the `monitors` annotation and the `purpose` label the wizard
/// wrote, `health` was green and `activity` was idle. Two production
/// deployments shipped that way in two days.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProvisioningStatus {
    /// `complete` — nothing outstanding; `pending` — work is still owed and a
    /// retry is scheduled; `failed` — the schedule is spent and nothing further
    /// happens without the user. The UI renders the words; it does not derive
    /// the state.
    pub state: String,
    /// The purpose profile has not been applied.
    pub profile_pending: bool,
    /// Selected monitor ids that are not installed. Ids, so the UI can name
    /// them the same way the wizard did.
    pub monitors_pending: Vec<String>,
    /// Attempts consumed so far.
    pub attempts: u32,
    /// Why the last attempt did not finish — the cluster's own words, rendered
    /// verbatim like `snapshot.last_error` and `upgrade.reason`.
    pub last_error: String,
    /// RFC 3339 timestamp of the last attempt.
    pub updated_at: String,
}

impl Default for ProvisioningStatus {
    /// A deployment we know nothing about is complete, never pending: the
    /// absent-record case is every deployment created before ADR-052, and a
    /// missing field must not flag a healthy estate as broken.
    fn default() -> Self {
        Self {
            state: "complete".into(),
            profile_pending: false,
            monitors_pending: Vec::new(),
            attempts: 0,
            last_error: String::new(),
            updated_at: String::new(),
        }
    }
}

/// Live activity of one deployment (ADR-050). Replaces `health == "green"` as
/// the readiness answer: a rolling restart reports every pod ready and the
/// cluster green while nodes are still being replaced, so "ready" is a
/// composed predicate the server owns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityStatus {
    /// `idle` | `creating` | `upgrading` | `restarting`.
    pub kind: String,
    /// Ladder rung: `storage`|`accepted`|`volumes`|`nodes`|`security`|
    /// `dashboards`|`settling`, or `ready` when idle. The UI translates it —
    /// never prose from the server.
    pub stage: String,
    /// Overall progress, monotonic, and never 100 while `settled` is false.
    pub percent: u8,
    /// Sub-progress in words ("2/3"); empty when the stage has none.
    pub detail: String,
    /// The predicate. Everything else here is presentation.
    pub settled: bool,
    /// Whether this deployment's mutating controls must refuse.
    pub locks_edits: bool,
    /// The ONE node pair every counter on the screen divides (issue #131):
    /// ready, clamped, over what the CR asks for.
    #[serde(default)]
    pub nodes_ready: i32,
    #[serde(default)]
    pub nodes_total: i32,
    /// Seconds since the node pool last moved, measured from the cluster. The
    /// panel's clock renders this instead of counting from its own mount, which
    /// is why switching tabs no longer resets it to zero.
    #[serde(default)]
    pub since_secs: i64,
    /// Nothing has advanced for `activity::STALL_AFTER_SECS`. The server owns
    /// the threshold so the SPA keeps rendering verdicts rather than deriving
    /// them (ADR-050 invariant 3).
    #[serde(default)]
    pub stalled: bool,
    /// Primaries up and the cluster answering — true independently of
    /// `settled`, because "it works" and "it finished" are different claims and
    /// the 16-hour stall was both.
    #[serde(default = "default_true")]
    pub serving: bool,
    /// Structured facts about the block, for the SPA to word in the user's
    /// language. Meaningful only while `stalled`.
    #[serde(default)]
    pub blocked: BlockedStatus,
}

/// Why a stalled deployment is stuck (ADR-050, issue #131). Facts, never a
/// sentence: the only prose here is the cluster's own vocabulary — a health
/// colour, an operator component, a recovery stage, an index name — reproduced
/// verbatim the way `upgrade.reason` is (ADR-045 UI rule 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedStatus {
    pub health: String,
    /// `-1` when we could not ask or got no answer. Never conflated with `0`.
    pub unassigned_shards: i32,
    /// The operator's own pending work ("RollingRestart" / "Running").
    pub component: String,
    pub component_status: String,
    /// The oldest active shard recovery, when the cluster reported one.
    pub recovery_index: String,
    pub recovery_stage: String,
    pub recovery_secs: i64,
    /// The pod the stall remediation bounced (#27) — `None` until it happened.
    #[serde(default)]
    pub remediated_node: Option<String>,
}

impl Default for BlockedStatus {
    fn default() -> Self {
        blocked_status_of(&crate::activity::Blocked::default())
    }
}

fn blocked_status_of(b: &crate::activity::Blocked) -> BlockedStatus {
    BlockedStatus {
        health: b.health.clone(),
        unassigned_shards: b.unassigned_shards,
        component: b.component.clone(),
        component_status: b.component_status.clone(),
        recovery_index: b.recovery_index.clone(),
        recovery_stage: b.recovery_stage.clone(),
        recovery_secs: b.recovery_secs,
        remediated_node: b.remediated_node.clone(),
    }
}

/// `serde(default)` for a bool is `false`, and a missing `serving` must not
/// make a working deployment look broken — same defensive direction as
/// `ActivityStatus::default`.
fn default_true() -> bool {
    true
}

impl Default for ActivityStatus {
    /// A deployment we know nothing about reads as settled, so a missing field
    /// can never lock the UI shut — the same defensive default as
    /// `upgrade: { state: "idle" }`.
    fn default() -> Self {
        Self {
            kind: "idle".into(),
            stage: "ready".into(),
            percent: 100,
            detail: String::new(),
            settled: true,
            locks_edits: false,
            nodes_ready: 0,
            nodes_total: 0,
            since_secs: 0,
            stalled: false,
            serving: true,
            blocked: BlockedStatus::default(),
        }
    }
}

/// One line of the activity accordion (ADR-050): a Kubernetes Event, a pod's
/// container state, or a row of the operator's `componentsStatus`. Deliberately
/// NOT container logs — see the ADR.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityLine {
    /// RFC 3339, empty when the source carries no timestamp.
    pub at: String,
    /// `info` | `warn` | `error`.
    pub severity: String,
    /// Where it came from: `event` | `pod` | `operator`.
    pub source: String,
    /// The object it is about (`teste-uu9d-nodes-0`, `Upgrader`, …).
    pub object: String,
    /// Short reason (`Pulling`, `ImagePullBackOff`, `Finished`).
    pub title: String,
    /// The upstream message, verbatim.
    pub detail: String,
}

/// Live snapshot state for the deployment chip (ADR-049). Read-only: the
/// editable configuration travels as `crate::snapshot::SnapshotConfig`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SnapshotStatus {
    pub configured: bool,
    /// Destination bucket, so the chip can name where backups land.
    pub repo: String,
    /// Human-readable schedule ("02:00"), empty when nothing is scheduled.
    pub schedule: String,
    /// The operator's own vocabulary: `PENDING | CREATED | ERROR | IGNORED`.
    pub policy_state: String,
    /// The operator's `reason`, verbatim, when the state is `ERROR`.
    pub last_error: String,
}

/// Where a version upgrade is (ADR-048). `state` is one of `idle`, `pending`,
/// `upgrading`, `finished`, `failed`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UpgradeStatus {
    pub state: String,
    /// Node pool being rolled, when one is.
    pub pool: String,
    pub from: String,
    pub to: String,
    /// The operator's own refusal, verbatim (ADR-045 UI rule 5).
    pub reason: String,
    /// Nodes already rolled onto the new revision, and how many there are —
    /// the "nó N de 3" of the progress line.
    pub nodes_updated: i32,
    pub nodes_total: i32,
}

/// What the UI needs to offer (or refuse) an upgrade of one deployment.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UpgradeOptions {
    pub version: String,
    pub dashboards_version: String,
    /// Tested targets that are a legal upgrade from `version`, newest first.
    pub targets: Vec<UpgradeTarget>,
    /// Why an upgrade cannot start right now (cluster not green, one already
    /// running, nothing ahead). Empty = ready.
    pub blocked_reason: String,
    /// The nodes are already on a version the Dashboards have not reached —
    /// the retry-phase-2 case.
    pub dashboards_behind: bool,
    pub upgrade: UpgradeStatus,
    /// The hourly check's find for this deployment (ADR-048 rev. 2), "" when
    /// there is none. Always also present in `targets`.
    #[serde(default)]
    pub suggested_version: String,
}

/// Versions offered by the create wizard (ADR-048 rev. 2).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AvailableVersions {
    /// Newest first. Every entry has both images published.
    pub versions: Vec<String>,
    /// Preselected entry (the newest offered).
    pub default: String,
    /// True when this list came from the upstream check, false when it is the
    /// in-binary catalog fallback (offline install).
    pub discovered: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UpgradeTarget {
    pub version: String,
    /// Stable id (`current`, `lts`) the UI translates — never prose.
    pub note: String,
}

/// Access configuration + what the cluster offers (Settings tab, ADR-027).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccessSettings {
    pub mode: String,
    pub base_domain: String,
    pub ingress_class: String,
    /// Client-provided TLS secret terminating the dashboards Ingresses
    /// (issue #54); empty = controller/edge default TLS (historical behavior).
    pub tls_secret: String,
    /// IngressClasses detected on the cluster (empty = ingress mode unavailable).
    pub available_classes: Vec<String>,
    /// What an empty `base_domain` will resolve to — `<ingress-ip>.sslip.io`.
    /// Empty when no ingress address could be detected, in which case the
    /// screen has to insist on a real domain.
    #[serde(default)]
    pub default_base_domain: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeploymentInfo {
    pub name: String,
    pub namespace: String,
    pub health: String,
    pub phase: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Detected {
    pub kind: String,
    pub namespace: String,
    pub workload: String,
    pub image: String,
    pub recipe: Option<String>,
}

// ─── #65: telemetry a cluster already emits ────────────────────────────────
/// One telemetry endpoint found in the host cluster — a Prometheus, a Hubble
/// relay, an OTEL collector. Produced by `crate::telemetry`, either from the
/// sidecar provisioning manifest (`origin: "sidecar-manifest"`, which also
/// carries `component`/`version`) or from a generic Service scan
/// (`origin: "cluster-scan"`), so a cluster VeloxSearch did not provision
/// still lights up.
///
/// `recipe` is the pre-baked ingest recipe id, and is `None` when the runtime
/// catalog does not currently carry that package — a discovered source is
/// still reported, just not yet offerable.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySource {
    /// `prometheus` | `hubble` | `otel`.
    pub kind: String,
    pub namespace: String,
    pub service: String,
    pub port: i32,
    /// `<service>.<namespace>.svc:<port>` — no scheme, because we do not know
    /// one for gRPC endpoints and will not guess.
    pub address: String,
    pub recipe: Option<String>,
    pub origin: String,
    /// The component serving it, when the sidecar manifest names one.
    pub component: Option<String>,
    pub version: Option<String>,
}
// ─── end #65 ───────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Discovery {
    pub deployments: Vec<DeploymentInfo>,
    pub detected: Vec<Detected>,
    /// Telemetry the cluster already emits (#65). Additive: absent/empty means
    /// exactly what it meant before this field existed.
    #[serde(default)]
    pub telemetry: Vec<TelemetrySource>,
}

/// An integration's ingestion state (#165). `doc_count` is the lifetime count
/// of its index, kept for compatibility; `receiving` means documents arrived
/// within `recipes::RECENT_WINDOW`, so a dead collector stops reading healthy.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MonitoringStatus {
    pub doc_count: u64,
    pub receiving: bool,
    /// Newest `@timestamp` in the index (ISO-8601), or null when none has one.
    #[serde(default)]
    pub last_doc_at: Option<String>,
    /// A code (ADR-019): `waiting` (no documents yet), `receiving`, `stale`
    /// (documents, none recent) or `untimed` (documents, none carrying
    /// `@timestamp`, so recency is unknown rather than false).
    #[serde(default)]
    pub state: String,
}

impl MonitoringStatus {
    pub fn from_counts(doc_count: u64, r: crate::recipes::Recency) -> Self {
        let state = if r.recent > 0 {
            "receiving"
        } else if doc_count == 0 {
            "waiting"
        } else if r.timed == 0 {
            "untimed"
        } else {
            "stale"
        };
        Self {
            doc_count,
            receiving: r.recent > 0,
            last_doc_at: r.newest,
            state: state.into(),
        }
    }
}

/// What the OTel stack costs and what it is made of — read once by the panel so
/// the UI never hardcodes an image tag or a resource number (ADR-053). Same
/// reason `sizing_presets` is a GET rather than a table in the SPA.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OtelStackInfo {
    pub version: String,
    pub components: Vec<OtelComponentInfo>,
    pub cpu_millis: u64,
    pub mem_mib: u64,
    pub disk_gib: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OtelComponentInfo {
    /// Stable key the SPA maps to an i18n string (`otel_comp_<key>`).
    pub key: String,
    pub image: String,
}

/// Which build is serving (#55). `version`/`commit` are compiled into the
/// binary; the image and operator fields are read back from the cluster and
/// say `"unavailable"` (with a `*_note`) when they cannot be.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildInfo {
    /// The crate version — the string `min_core_version` refusals quote.
    pub version: String,
    /// Git commit baked in at build time, or `"unknown"`.
    pub commit: String,
    /// `sha256:…` of the image the kubelet is running for this Pod.
    pub image_digest: String,
    /// The raw `imageID` the digest was taken from (empty when unavailable).
    pub image_id: String,
    pub image_note: String,
    pub operator_image: String,
    /// `namespace/name` of the operator Deployment the image came from.
    pub operator_deployment: String,
    pub operator_note: String,
    /// Where integration packages are fetched from (credentials redacted).
    pub catalog_source: String,
}

/// One OpenSearch node's live stats (`_nodes/stats`) for the Overview blocks.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeStat {
    pub name: String,
    pub roles: Vec<String>,
    pub cpu_percent: i64,
    pub heap_percent: i64,
    pub heap_used_bytes: u64,
    pub heap_max_bytes: u64,
    pub disk_total_bytes: u64,
    pub disk_available_bytes: u64,
    /// Binding phase of this node's data-volume PVC ("Bound"/"Pending"), or ""
    /// when no PVC info is available (ADR-031). An unbound volume reads as
    /// "Pending" so the meter never shows a misleading zeroed/node-sized bar.
    #[serde(default)]
    pub pvc_phase: String,
    /// PVC capacity in bytes (status.capacity, else the requested size). 0 when
    /// unknown — the data-path `fs.data` total is then used for the meter.
    #[serde(default)]
    pub pvc_capacity_bytes: u64,
    pub docs: u64,
    /// The pool the node belongs to (`topology::pool_of_pod`: `nodes`, `warm`,
    /// `cold`, `masters`, `ml`, `coord`), "" when its name is not one of this
    /// deployment's pods. The Overview labels the row with it (ADR-077).
    #[serde(default)]
    pub pool: String,
}

/// One Dashboards pod for the Overview's node table (ADR-077 amendment 4):
/// not an OpenSearch node, so `_nodes/stats` never lists it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DashboardsPodStat {
    pub name: String,
    pub ready: bool,
    pub phase: String,
    /// What it uses now (`metrics.k8s.io`, summed over its containers);
    /// `None` when metrics are off or the pod has no sample yet.
    pub cpu_used_millis: Option<u64>,
    pub mem_used_bytes: Option<u64>,
    /// Its limits, summed over its containers; 0 = none set.
    pub cpu_limit_millis: u64,
    pub mem_limit_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterMetrics {
    pub nodes: Vec<NodeStat>,
    /// The deployment's Dashboards pods, listed beside its nodes.
    #[serde(default)]
    pub dashboards: Vec<DashboardsPodStat>,
    pub total_docs: u64,
    pub store_size_bytes: u64,
    /// Actual OpenSearch data footprint — the sum of per-node
    /// `indices.store.size_in_bytes`. This, not the `fs.data` figure, is the
    /// honest "used" under a non-enforcing provisioner (#95).
    #[serde(default)]
    pub data_used_bytes: u64,
    /// Whether the provisioner backing the data PVCs enforces the requested
    /// capacity. Longhorn and foreign CSI defaults do; node-local ones
    /// (local-path, hostpath, no-provisioner) never do — the request is
    /// advisory. Unknown degrades to `true`, the long-standing reading, so
    /// the UI hint never fires spuriously (#95).
    #[serde(default = "default_true")]
    pub capacity_enforced: bool,
}

/// One downsampled time-bucket of cluster-aggregate health (#9, the "second
/// moment" the Overview's instantaneous bars can't show). Produced by
/// `metrics::downsample` from the samples recorded into `velox-metrics-*`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricPoint {
    /// Bucket start, epoch milliseconds (UTC).
    pub ts: i64,
    /// Mean CPU utilization across nodes in the bucket, percent (0–100).
    pub cpu_percent: f64,
    /// Mean JVM heap utilization across nodes in the bucket, percent (0–100).
    pub heap_percent: f64,
    /// Cluster disk used at the bucket's last sample, bytes.
    pub disk_used_bytes: u64,
    /// Total document count at the bucket's last sample.
    pub docs: u64,
    /// Indexing throughput, documents/sec, derived from the monotonic
    /// `index_total` delta between this bucket and the previous one (0 for the
    /// first bucket, and clamped to 0 across a counter reset / node restart).
    pub indexing_rate: f64,
}

/// A deployment's recent cluster-health time-series (#9). Empty until the
/// sampler has written at least one point — the SPA treats that as "still
/// collecting" rather than an error.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricSeries {
    pub deployment: String,
    pub points: Vec<MetricPoint>,
    /// #47: total docs across the deployment's monitor indices. `None` when
    /// the deployment has no monitors — the overview's "receiving" claim is
    /// derived from THIS number, never from the self-telemetry indexing rate
    /// that the points carry (a cluster with zero monitor data flows
    /// self-telemetry happily, and saying "receiving" about it was a lie).
    pub monitor_docs: Option<u64>,
}

// ───────────────── host-cluster capacity & health (Capacidade panel) ────────
// The K3S cluster *underneath* the deployments: per-node CPU/mem/disk and how
// much room is left for more OpenSearch clusters. Built by `capacity.rs`.

/// One resource axis. CPU is in **millicores**, memory/disk in **bytes**.
/// `used` is the live figure (None when metrics-server is unavailable);
/// `requested` is what the scheduler has already committed (None where N/A,
/// e.g. host disk). `total` is the allocatable/capacity denominator.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ResUse {
    pub total: u64,
    pub used: Option<u64>,
    pub requested: Option<u64>,
}

/// What one server has free for a new pod: allocatable less what its pods
/// request less the system's margin ([`crate::capacity::server_rooms`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerRoom {
    pub name: String,
    pub cpu_millis: u64,
    pub mem_bytes: u64,
}

/// One K3S node's capacity & health. `host_disk`/`storage` are `None` when the
/// kubelet Summary API / Longhorn are unavailable (panel shows "n/d").
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeCapacity {
    pub name: String,
    pub roles: Vec<String>,
    pub ready: bool,
    /// Active node pressures (MemoryPressure / DiskPressure / PIDPressure).
    pub pressures: Vec<String>,
    /// Host kernel as the kubelet reports it (`6.1.0-52-cloud-amd64`) — feeds
    /// the known-incompatibility warning in the wizard (#32: OpenSearch 3.8.0's
    /// bundled JDK dies on Debian kernel 6.1.0-52).
    #[serde(default)]
    pub kernel_version: String,
    pub cpu: ResUse,
    pub mem: ResUse,
    pub host_disk: Option<ResUse>,
    pub storage: Option<ResUse>,
    /// Not cordoned and no `NoSchedule`/`NoExecute` taint: a pod without a
    /// matching toleration can land here (availability zones, ADR-077 am. 2).
    #[serde(default)]
    pub schedulable: bool,
}

/// Cluster-wide persistent storage pool (Longhorn), bytes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StoragePool {
    pub total: u64,
    pub used: u64,
    pub available: u64,
}

/// "How many more deployments of this preset fit, and what runs out first."
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeploymentFit {
    pub size: String,
    pub count: u64,
    /// The binding constraint: "cpu" | "mem" | "disk".
    pub limited_by: String,
}

/// The whole Capacidade payload. `metrics_available=false` means live CPU/mem
/// could not be read — the SPA then shows requests-only bars + a notice.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterCapacity {
    pub nodes: Vec<NodeCapacity>,
    /// Cluster-aggregate CPU (millicores) and memory (bytes).
    pub cpu: ResUse,
    pub mem: ResUse,
    pub storage: Option<StoragePool>,
    pub fit: Vec<DeploymentFit>,
    pub metrics_available: bool,
    /// The servers a deployment can spread its zones over
    /// ([`crate::capacity::servers`]); the wizard offers zones only from 2.
    #[serde(default)]
    pub servers: u32,
    /// What each of those servers has free for a new pod, after the margin
    /// kept for the system ([`crate::capacity::server_rooms`]): what the
    /// wizard and Config tab fit a request into (ADR-077 amendment 3).
    /// `None` when what the pods request could not be read: the servers
    /// would look empty, so the forms show no room and run no fit.
    #[serde(default)]
    pub rooms: Option<Vec<ServerRoom>>,
}

/// Cluster conformity per ADR-014: which prerequisites are present/serving.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BootstrapStatus {
    pub cert_manager_installed: bool,
    pub cert_manager_ready: bool,
    pub operator_installed: bool,
    pub operator_ready: bool,
    pub ready: bool,
    pub installing: Option<String>,
    pub error: Option<String>,
    /// REQUIREMENTS.md R1–R8 evaluated live (probe v2, ADR-026).
    pub requirements: Vec<ReqCheck>,
    /// Any hard failure — the installer refuses to run on this cluster.
    pub unsupported: bool,
    /// Image of the operator VeloxSearch installed, as it runs (ADR-057).
    #[serde(default)]
    pub operator_image_running: Option<String>,
    /// Image this release's vendored operator bundle would install.
    #[serde(default)]
    pub operator_image_vendored: Option<String>,
    /// Both images are known and differ — the R9 warning the UI renders.
    #[serde(default)]
    pub operator_drift: bool,
    /// Slugs of tenants whose isolation (namespace quota, limits, default-deny
    /// NetworkPolicy) is not in place (#122). Empty unless multi-tenancy is on.
    #[serde(default)]
    pub unisolated_tenants: Vec<String>,
}

/// Read-only storage classification for the create flow (ADR-031/043, flexible
/// per ADR-061). The create flow polls this to learn whether creating a cluster
/// will auto-install Longhorn (`needs_longhorn` — only when the cluster has no
/// default StorageClass at all) and, while one runs, to show progress
/// (`installing`) / a completion notice. Reading it installs nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StorageStatus {
    /// Storage data survives a reschedule: Longhorn present, or a foreign CSI
    /// default (ADR-061). False for a node-local default (usable, warned).
    pub durable: bool,
    /// Only when there is no default StorageClass at all — creation
    /// auto-installs Longhorn.
    pub needs_longhorn: bool,
    pub default_class: Option<String>,
    pub detail: String,
    pub installing: Option<String>,
    pub error: Option<String>,
    /// Node packages Longhorn reports missing (`#15`) — only probed where the
    /// install is actually owed (no default SC to ride). The create flow
    /// renders one panel per entry (package + per-distro commands) and blocks
    /// creation while any remain.
    pub missing_packages: Vec<MissingPackage>,
}

/// One node package Longhorn needs but the node lacks. `package`/`install` are
/// `None` when the condition message wasn't recognised — the frontend then
/// shows `node` + `reason` verbatim.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MissingPackage {
    pub node: String,
    pub package: Option<String>,
    pub reason: String,
    pub install: Option<InstallCommands>,
}

/// Copy-pasteable one-line install commands per distro.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InstallCommands {
    pub debian: String,
    pub ubuntu: String,
    pub arch: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReqCheck {
    pub id: String,
    /// "pass" | "warn" | "fail"
    pub status: String,
    pub detail: String,
}

// ─────────────────────────────── server side ───────────────────────────────
// Everything below talks to Axum / the K8s + OpenSearch layer and only compiles
// for the server target.

#[cfg(feature = "ssr")]
mod server {
    use super::*;
    use axum::{
        extract::Json,
        http::{header, HeaderMap, HeaderValue, StatusCode},
        response::{IntoResponse, Response},
        routing::{get, post},
        Router,
    };

    use crate::scope::{Scope, ScopeError};

    // ───────────────────────── error envelope ──────────────────────────

    /// Uniform error response: `{ "error": "<message>" }` + a status code.
    pub struct ApiError {
        status: StatusCode,
        message: String,
    }

    impl ApiError {
        fn new(status: StatusCode, message: impl Into<String>) -> Self {
            Self {
                status,
                message: message.into(),
            }
        }
        /// Anything bubbling up from the K8s / OpenSearch layer → 500.
        ///
        /// `{e:#}` — the ALTERNATE form — so an `anyhow` error arrives with its
        /// full context chain ("applying OpenSearchCluster CR: <what the API
        /// server actually said>") instead of only the outermost sentence,
        /// which is unactionable in a 500 body.
        fn internal(e: impl std::fmt::Display) -> Self {
            Self::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
        }
        fn bad_request(message: impl Into<String>) -> Self {
            Self::new(StatusCode::BAD_REQUEST, message)
        }
        fn unauthorized(message: impl Into<String>) -> Self {
            Self::new(StatusCode::UNAUTHORIZED, message)
        }
        fn conflict(message: impl Into<String>) -> Self {
            Self::new(StatusCode::CONFLICT, message)
        }
    }

    /// A refusal from the ownership layer is an API error verbatim — same
    /// status, same message — so a scoped handler can `?` it without inventing
    /// a second vocabulary for "not yours".
    impl From<ScopeError> for ApiError {
        fn from(e: ScopeError) -> Self {
            Self::new(e.status(), e.message())
        }
    }

    impl IntoResponse for ApiError {
        fn into_response(self) -> Response {
            (
                self.status,
                Json(serde_json::json!({ "error": self.message })),
            )
                .into_response()
        }
    }

    // ───────────────────────── request / response shapes ───────────────

    /// Reported to the SPA so it can decide which screen to mount without
    /// relying on server-side redirects.
    #[derive(Serialize)]
    pub struct AuthStateDto {
        /// No admin account exists yet → the SPA must show /setup.
        pub first_run: bool,
        pub authenticated: bool,
        pub username: Option<String>,
        /// `tenants.id` when the session is a multi-tenant one (#79); `None`
        /// for the installation admin, who is not a member of any org.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub tenant: Option<String>,
    }

    #[derive(Deserialize)]
    pub struct LoginReq {
        pub username: String,
        pub password: String,
    }

    #[derive(Deserialize)]
    pub struct SetupReq {
        pub username: String,
        pub password: String,
        pub confirm: String,
    }

    /// Shared by `create_cluster` and `save_cluster` (same params as the old
    /// server fns; `nodes`/`memory`/`disk`/`config` are free-form strings the
    /// backend parses, `monitors` is a comma-separated list or null).
    #[derive(Deserialize)]
    pub struct ClusterReq {
        pub name: String,
        pub size: String,
        pub purpose: String,
        pub nodes: String,
        pub memory: String,
        pub disk: String,
        pub config: String,
        pub monitors: Option<String>,
        /// OpenSearch version to create the deployment with (wizard, ADR-048
        /// rev. 2). Honored by `create_cluster` only — `save_cluster` ignores
        /// it, so an edit can never move a live deployment's version.
        #[serde(default)]
        pub version: Option<String>,
        /// Optional snapshot repository chosen in the wizard (ADR-049).
        /// `create_cluster` only, for the same reason as `version`: the slice
        /// has its own write path, and a save must never touch it.
        #[serde(default)]
        pub snapshot: Option<crate::snapshot::SnapshotConfig>,
        /// Retention days chosen in the wizard (ADR-062); `None` = the
        /// installation default for the purpose. `create_cluster` only — a
        /// save never moves it (the reset action does, explicitly).
        #[serde(default)]
        pub retention_days: Option<u32>,
        /// Data tiers chosen in the wizard (ADR-077 amendment 1);
        /// `create_cluster` only, like `version`: tiers change day-2 through
        /// their own path (PR6), never through a save.
        #[serde(default)]
        pub tiers: Option<TiersReq>,
        /// Availability zones chosen in the wizard (ADR-077 amendment 2): the
        /// deployment is spread over at least this many servers. `None` = one
        /// zone, as before. `create_cluster` only — the count is read back off
        /// the CR's hot pool on every save, so a save cannot move it.
        #[serde(default)]
        pub zones: Option<u32>,
        /// A CPU request per pool (ADR-077 amendment 3), keyed by component
        /// (`nodes`, `warm`, `cold`, `masters`, …) or `dashboards`; the limit
        /// is twice it. Create and save alike: a save changes the CPU of the
        /// pools named here and nothing else. `None` = every pool keeps its
        /// suggested (create) or current (save) CPU.
        #[serde(default)]
        pub cpu: Option<std::collections::BTreeMap<String, String>>,
        /// Dedicated pools (ADR-077 amendment 4), keyed `ml` / `coord`: an
        /// object adds or resizes the pool, `null` removes it (a save only),
        /// an absent key leaves it as it is. Its CPU is in `cpu`.
        #[serde(default)]
        pub dedicated: Option<std::collections::BTreeMap<String, Option<DedicatedReq>>>,
        /// Dashboards' memory and replicas (amendment 4); an absent field
        /// keeps what the deployment has. Its CPU is in `cpu`.
        #[serde(default)]
        pub dashboards: Option<DashboardsReq>,
    }

    /// One dedicated pool's size: its node count, memory (request = limit)
    /// and disk.
    #[derive(Deserialize)]
    pub struct DedicatedReq {
        pub nodes: u32,
        pub memory: String,
        pub disk: String,
    }

    /// Dashboards' memory (one number, request = limit) and replicas.
    #[derive(Deserialize)]
    pub struct DashboardsReq {
        #[serde(default)]
        pub memory: Option<String>,
        #[serde(default)]
        pub replicas: Option<u32>,
    }

    /// The wizard's data tiers: hot, the warm and/or cold it adds, and the
    /// lifecycle days — a day count for exactly the tiers present.
    #[derive(Deserialize)]
    pub struct TiersReq {
        pub hot: TierReq,
        #[serde(default)]
        pub warm: Option<TierReq>,
        #[serde(default)]
        pub cold: Option<TierReq>,
        pub days: crate::tiers::Lifecycle,
    }

    /// One tier: nodes, memory (request = limit), disk, and an optional CPU
    /// request (the limit is twice it); no CPU = derived from the memory.
    #[derive(Deserialize)]
    pub struct TierReq {
        pub nodes: u32,
        pub memory: String,
        pub disk: String,
        #[serde(default)]
        pub cpu: Option<String>,
    }

    /// One deployment's retention, for the edit tab (ADR-062).
    #[derive(Serialize)]
    pub struct RetentionStatus {
        pub purpose: String,
        /// Days velox applies to this deployment; `None` for `search`.
        pub days: Option<u32>,
        /// What "reset to default" would set; `None` for `search`.
        pub default_days: Option<u32>,
        /// `default` (inherits the installation default, follows the admin's
        /// apply) | `override` (chosen for this deployment) | empty for search.
        pub source: String,
        /// `absent` | `managed` | `customized` | `none` (search) |
        /// `unreachable` (OpenSearch did not answer; see `detail`).
        pub state: String,
        pub detail: String,
        /// The OTel stack's own policies, one row each, when the stack is
        /// installed; empty otherwise. They follow `days` too.
        pub otel: Vec<OtelRetention>,
        /// A tiered deployment's lifecycle (ADR-077 amendment 1); `days` is
        /// then its total, and there is no default to reset to.
        pub tiers: Option<crate::tiers::Lifecycle>,
    }

    /// One of the OTel stack's ISM policies (ADR-062 §6). In a status,
    /// `state` is `absent` / `managed` / `customized` / `unreachable` and
    /// `days` is what the live policy deletes at; in an apply report, `state`
    /// is the outcome (`installed` / `updated` / `unchanged` / `customized` /
    /// `error`).
    #[derive(Serialize)]
    pub struct OtelRetention {
        pub policy_id: String,
        pub state: String,
        pub days: Option<u32>,
        pub detail: String,
    }

    impl OtelRetention {
        fn applied(
            r: crate::otel_stack::PolicyResult<crate::retention::RetentionOutcome>,
            days: u32,
        ) -> Self {
            let (state, days, detail) = match r.outcome {
                Ok(o) if o == crate::retention::RetentionOutcome::Customized => {
                    (o.as_str().to_string(), None, String::new())
                }
                Ok(o) => (o.as_str().to_string(), Some(days), r.detail),
                Err(e) => ("error".to_string(), None, e),
            };
            Self {
                policy_id: r.policy_id.to_string(),
                state,
                days,
                detail,
            }
        }
    }

    /// What the admin's "apply default to existing deployments" did, per
    /// deployment (ADR-062). Never silent: a skip says why.
    #[derive(Serialize)]
    pub struct RetentionApplyResult {
        pub name: String,
        pub namespace: String,
        /// `installed` | `updated` | `unchanged` | `customized` (skipped) |
        /// `override` (skipped — chosen for this deployment) |
        /// `search` (skipped — no retention) | `unsettled` (skipped — the
        /// deployment is still changing, #140) | `error`.
        pub outcome: String,
        pub days: Option<u32>,
        pub detail: String,
        /// The OTel stack's policies, when it is installed and the deployment
        /// was not skipped.
        pub otel: Vec<OtelRetention>,
    }

    #[derive(Deserialize)]
    pub struct NameReq {
        pub name: String,
    }

    /// Recent cluster-health series request (#9). `window_minutes` is the look-back
    /// and `buckets` the target resolution; both optional with sane defaults so the
    /// frontend can poll with a bare `{ name }`.
    #[derive(Deserialize)]
    pub struct MetricSeriesReq {
        pub name: String,
        #[serde(default)]
        pub window_minutes: Option<i64>,
        #[serde(default)]
        pub buckets: Option<usize>,
    }

    /// Custom-size inputs (ADR-016): the wizard's Advanced path posts a node
    /// memory and/or disk; the backend resolves the rest (3 nodes, heap = half
    /// the memory). Blank fields fall back to the smallest preset.
    #[derive(Deserialize)]
    pub struct CustomSizingReq {
        #[serde(default)]
        pub memory: String,
        #[serde(default)]
        pub disk: String,
    }

    #[derive(Deserialize)]
    pub struct RecipeReq {
        pub deployment: String,
        pub recipe: String,
    }

    /// Install/uninstall/status of the OTel observability stack (ADR-053).
    /// The two scrape targets are optional overrides: absent means the
    /// corresponding Prometheus job is omitted rather than pointed at a guess.
    #[derive(Deserialize)]
    pub struct OtelStackReq {
        pub deployment: String,
        #[serde(default)]
        pub kube_state_metrics: Option<String>,
        #[serde(default)]
        pub node_exporter: Option<String>,
        /// Uninstall only: also drop the telemetry indices. Defaults to false —
        /// removing the machinery must never remove the data by accident.
        #[serde(default)]
        pub delete_indices: bool,
    }

    #[derive(Deserialize)]
    pub struct ResetPasswordReq {
        pub name: String,
        pub new_password: String,
    }

    #[derive(Deserialize)]
    pub struct AccessSettingsReq {
        pub mode: String,
        pub base_domain: String,
        pub ingress_class: String,
        /// Name of a `kubernetes.io/tls` Secret for the dashboards Ingresses
        /// (issue #54). Empty/absent = no `spec.tls` (historical behavior).
        #[serde(default)]
        pub tls_secret: String,
        /// Optional PEM pair — when both are set the app creates/updates the
        /// Secret itself (defaults to `veloxsearch-dashboards-tls` when no
        /// name is given). Clients with an issuer (cert-manager, external PKI)
        /// leave these empty and just name the Secret the issuer maintains.
        #[serde(default)]
        pub tls_cert: String,
        #[serde(default)]
        pub tls_key: String,
    }

    /// Body of `set_next_ui`.
    #[derive(Deserialize)]
    pub struct NextUiReq {
        pub deployment: String,
        pub enabled: bool,
    }

    /// Body of `set_ip_allow_list`.
    #[derive(Deserialize)]
    pub struct IpAllowReq {
        pub deployment: String,
        #[serde(default)]
        pub cidrs: Vec<String>,
    }

    /// `dashboard_credentials` returned a `(String, String)` tuple; the JSON API
    /// names the fields so the frontend doesn't index a positional array.
    #[derive(Serialize)]
    pub struct DashCreds {
        pub username: String,
        pub password: String,
    }

    // ── auth provider (ADR-045, #56) ───────────────────────────────────

    /// What the Authentication screen needs to render itself: the saved spec
    /// with credentials redacted, plus the constraints it must respect.
    #[derive(Serialize)]
    pub struct AuthProviderDto {
        pub spec: crate::auth_provider::AuthProviderSpec,
        /// The deployment's public origin, or null in port-forward mode.
        pub public_url: Option<String>,
        /// Kinds this deployment can currently use. `oidc`/`saml` drop out
        /// without a public HTTPS origin — the screen disables those cards and
        /// shows `redirect_blocked_reason` on them instead of failing on save.
        pub kinds_available: Vec<&'static str>,
        pub redirect_blocked_reason: Option<String>,
        /// Roles the group→role table offers (static roles of the plugin).
        pub builtin_roles: Vec<&'static str>,
        /// The account that keeps working if the identity provider is down.
        pub break_glass_user: String,
        /// Sentinel meaning "keep the stored credential" on the way back in.
        pub secret_kept: &'static str,
    }

    /// Start a version upgrade (ADR-048). `allow_untested` is the advanced
    /// free-text override; `confirm_unverified` is the user accepting that the
    /// image registry could not be reached.
    #[derive(Deserialize)]
    pub struct UpgradeReq {
        pub name: String,
        pub version: String,
        #[serde(default)]
        pub allow_untested: bool,
        #[serde(default)]
        pub confirm_unverified: bool,
    }

    #[derive(Deserialize)]
    pub struct AuthProviderReq {
        pub name: String,
        pub spec: crate::auth_provider::AuthProviderSpec,
    }

    /// Configure a deployment's snapshot repository + scheduled policy
    /// (ADR-049). Credentials arrive either as new key material or as the
    /// `secret_kept` sentinel meaning "keep what is stored".
    #[derive(Deserialize)]
    pub struct SnapshotReq {
        pub name: String,
        pub config: crate::snapshot::SnapshotConfig,
    }

    /// What the Backup tab renders: the saved configuration, its live state,
    /// and whether saving THIS configuration would restart the nodes — decided
    /// server-side (ADR-049 invariant 4).
    #[derive(Serialize)]
    pub struct SnapshotConfigDto {
        pub config: crate::snapshot::SnapshotConfig,
        pub state: SnapshotStatus,
        /// True once a credentials Secret exists — the UI then stops demanding
        /// the keys on every save.
        pub has_credentials: bool,
        /// Default `base_path` for a fresh configuration.
        pub deployment: String,
    }

    #[derive(Serialize)]
    pub struct ProbeDto {
        pub ok: bool,
        pub checks: Vec<String>,
        pub error: Option<String>,
    }

    // ───────────────────────── domain mappers ──────────────────────────

    pub fn to_dto(s: crate::k8s::Status) -> ClusterStatus {
        ClusterStatus {
            name: s.name,
            phase: s.phase,
            health: s.health,
            nodes_ready: s.nodes_ready,
            nodes_desired: s.nodes_desired,
            size: s.size,
            purpose: s.purpose,
            monitors: s.monitors,
            otel_stack: s.otel_stack,
            next_ui: s.next_ui,
            next_ui_chosen: s.next_ui_chosen,
            ip_allow_list: s.ip_allow_list,
            replicas: s.replicas,
            heap: s.heap,
            memory: s.memory,
            disk: s.disk,
            extra_config: s.extra_config,
            dashboard_url: s.dashboard_url,
            opensearch_url: s.opensearch_url,
            dashboard_portforward: s.dashboard_portforward,
            auth_kind: s.auth_kind,
            version: s.version,
            target_version: s.target_version,
            dashboards_version: s.dashboards_version,
            upgrade: upgrade_dto(&s.upgrade, s.nodes_updated, s.nodes_desired),
            suggested_version: s.suggested_version,
            created_at: s.created_at,
            snapshot: snapshot_dto(&s.snapshot),
            activity: activity_dto(&s.activity),
            provisioning: provisioning_dto(&s.provisioning),
            pools: s.pools,
            dashboards_cpu: s.dashboards_cpu,
            dashboards_cpu_limit: s.dashboards_cpu_limit,
            dashboards_memory: s.dashboards_memory,
            dashboards_replicas: s.dashboards_replicas,
        }
    }

    /// Flatten the deferred-provisioning state into the DTO the SPA reads
    /// (ADR-052).
    pub fn provisioning_dto(p: &crate::provisioning::ProvisioningState) -> ProvisioningStatus {
        ProvisioningStatus {
            state: p.state.to_string(),
            profile_pending: p.profile_pending,
            monitors_pending: p.monitors_pending.clone(),
            attempts: p.attempts,
            last_error: p.last_error.clone(),
            updated_at: p.updated_at.clone(),
        }
    }

    /// Flatten the activity verdict into the DTO the SPA reads (ADR-050).
    pub fn activity_dto(a: &crate::activity::Activity) -> ActivityStatus {
        ActivityStatus {
            kind: a.kind.to_string(),
            stage: a.stage.to_string(),
            percent: a.percent,
            detail: a.detail.clone(),
            settled: a.settled,
            locks_edits: a.locks_edits,
            nodes_ready: a.nodes_ready,
            nodes_total: a.nodes_total,
            since_secs: a.since_secs,
            stalled: a.stalled,
            serving: a.serving,
            blocked: blocked_status_of(&a.blocked),
        }
    }

    /// Flatten the snapshot state into the DTO the SPA reads (ADR-049).
    pub fn snapshot_dto(s: &crate::snapshot::SnapshotState) -> SnapshotStatus {
        SnapshotStatus {
            configured: s.configured,
            repo: s.repo.clone(),
            schedule: s.schedule.clone(),
            policy_state: s.policy_state.clone(),
            last_error: s.last_error.clone(),
        }
    }

    /// Flatten the upgrade state into the DTO the SPA reads (ADR-048).
    pub fn upgrade_dto(
        u: &crate::upgrade::UpgradeState,
        nodes_updated: i32,
        nodes_total: i32,
    ) -> UpgradeStatus {
        use crate::upgrade::UpgradeState as U;
        let mut d = UpgradeStatus {
            state: u.kind().to_string(),
            nodes_updated,
            nodes_total,
            ..Default::default()
        };
        match u {
            U::Idle => {}
            U::Pending { from, to } => {
                d.from = from.clone();
                d.to = to.clone();
            }
            U::Upgrading { pool, from, to } => {
                d.pool = pool.clone();
                d.from = from.clone();
                d.to = to.clone();
            }
            U::Finished { version } => d.to = version.clone(),
            U::Failed { reason } => d.reason = reason.clone(),
        }
        d
    }

    pub fn storage_dto(s: crate::bootstrap::StorageState) -> StorageStatus {
        StorageStatus {
            durable: s.durable,
            needs_longhorn: s.needs_longhorn,
            default_class: s.default_class,
            detail: s.detail,
            installing: s.installing,
            error: s.error,
            missing_packages: s
                .missing_packages
                .into_iter()
                .map(missing_package_dto)
                .collect(),
        }
    }

    fn missing_package_dto(m: crate::bootstrap::MissingPackage) -> MissingPackage {
        MissingPackage {
            node: m.node,
            package: m.package.map(str::to_string),
            reason: m.reason,
            install: m.install.map(|i| InstallCommands {
                debian: i.debian.to_string(),
                ubuntu: i.ubuntu.to_string(),
                arch: i.arch.to_string(),
            }),
        }
    }

    pub fn bootstrap_dto(s: crate::bootstrap::State) -> BootstrapStatus {
        BootstrapStatus {
            cert_manager_installed: s.cert_manager_installed,
            cert_manager_ready: s.cert_manager_ready,
            operator_installed: s.operator_installed,
            operator_ready: s.operator_ready,
            ready: s.ready,
            installing: s.installing,
            error: s.error,
            requirements: s
                .requirements
                .into_iter()
                .map(|r| ReqCheck {
                    id: r.id.to_string(),
                    status: r.status.to_string(),
                    detail: r.detail,
                })
                .collect(),
            unsupported: s.unsupported,
            operator_image_running: s.operator_images.running,
            operator_image_vendored: s.operator_images.vendored.map(str::to_string),
            operator_drift: s.operator_images.drift,
            unisolated_tenants: Vec::new(),
        }
    }

    /// The zone count a create may ask for (ADR-077 amendment 2). One zone is
    /// what every deployment had before, so anyone may ask for it; more is an
    /// administrator's call (it claims servers the whole installation shares),
    /// capped at [`crate::topology::MAX_ZONES`], and needs as many servers that
    /// can hold data — a hard spread over fewer servers never schedules.
    pub fn zones_check(zones: Option<u32>, servers: u32, admin: bool) -> Result<u32, String> {
        zones_need_servers(zones, admin)?;
        match zones {
            None | Some(1) => Ok(1),
            Some(z) if z > servers => Err(format!(
                "{z} zones need at least {z} servers that can hold data; the cluster has \
                 {servers} server{}",
                if servers == 1 { "" } else { "s" }
            )),
            Some(z) => Ok(z),
        }
    }

    /// The request's `cpu` map, checked (floors, unknown keys → 400).
    fn cpu_of_request(
        cpu: Option<std::collections::BTreeMap<String, String>>,
    ) -> Result<crate::tiers::CpuMap, ApiError> {
        crate::tiers::parse_cpu(&cpu.unwrap_or_default()).map_err(ApiError::bad_request)
    }

    /// The part of [`zones_check`] that needs no cluster call: `Ok(true)` =
    /// an admin asks for 2 or 3 zones, so the servers must be counted. A
    /// tenant is refused here, before the cluster-wide node listing — a
    /// request it is not allowed to make must cost nothing, and a failing
    /// listing must not turn its 400 into a 500.
    pub fn zones_need_servers(zones: Option<u32>, admin: bool) -> Result<bool, String> {
        let max = crate::topology::MAX_ZONES;
        match zones {
            None | Some(1) => Ok(false),
            Some(0) => Err("zones: at least 1".into()),
            Some(_) if !admin => {
                Err("spreading a deployment over zones is for an administrator".into())
            }
            Some(z) if z > max => Err(format!("zones: at most {max}")),
            Some(_) => Ok(true),
        }
    }

    /// The request's dedicated pools, checked (ADR-077 amendment 4): `ml` and
    /// `coord` only, 1 to [`crate::tiers::DEDICATED_MAX_NODES`] nodes, the node
    /// memory bounds, a disk of at least [`crate::tiers::DEDICATED_MIN_DISK`].
    /// `null` removes a pool, which a new deployment has nothing to remove
    /// from. Every message names the pool, as the forms show it.
    pub fn parse_dedicated(
        req: Option<std::collections::BTreeMap<String, Option<DedicatedReq>>>,
        create: bool,
    ) -> Result<
        std::collections::BTreeMap<crate::topology::PoolKind, Option<crate::topology::TierSize>>,
        String,
    > {
        use crate::topology::PoolKind;
        let mut out = std::collections::BTreeMap::new();
        for (key, value) in req.unwrap_or_default() {
            let (kind, label) = match key.as_str() {
                "ml" => (PoolKind::Ml, "machine learning"),
                "coord" => (PoolKind::Coord, "coordinating"),
                _ => {
                    return Err(format!(
                        "dedicated: {key:?} is not a dedicated pool (ml or coord)"
                    ))
                }
            };
            let Some(r) = value else {
                if create {
                    return Err(format!("{label}: a new deployment has no pool to remove"));
                }
                out.insert(kind, None);
                continue;
            };
            let max = crate::tiers::DEDICATED_MAX_NODES;
            if r.nodes == 0 || r.nodes > max {
                return Err(format!("{label}: between 1 and {max} nodes"));
            }
            crate::k8s::memory_check(&r.memory).map_err(|e| format!("{label}: {e:#}"))?;
            let min = crate::tiers::DEDICATED_MIN_DISK;
            let disk = crate::capacity::parse_qty_bytes(&r.disk);
            if disk == 0 {
                return Err(format!("{label}: invalid disk '{}'", r.disk));
            }
            if disk < crate::capacity::parse_qty_bytes(min) {
                return Err(format!("{label}: a disk of at least {min}"));
            }
            out.insert(
                kind,
                Some(crate::topology::TierSize {
                    nodes: r.nodes,
                    memory: r.memory.trim().to_string(),
                    disk: r.disk.trim().to_string(),
                    cpu: None,
                }),
            );
        }
        Ok(out)
    }

    /// Dashboards' memory and replicas, checked (amendment 4): memory at
    /// least [`crate::tiers::DASHBOARDS_MIN_MEMORY`], 1 to
    /// [`crate::tiers::DASHBOARDS_MAX_REPLICAS`] replicas.
    pub fn parse_dashboards(
        req: Option<DashboardsReq>,
    ) -> Result<(Option<String>, Option<u32>), String> {
        let Some(r) = req else {
            return Ok((None, None));
        };
        let memory = r
            .memory
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        if let Some(m) = &memory {
            let min = crate::tiers::DASHBOARDS_MIN_MEMORY;
            let bytes = crate::capacity::parse_qty_bytes(m);
            if bytes == 0 {
                return Err(format!("Dashboards: invalid memory '{m}'"));
            }
            if bytes < crate::capacity::parse_qty_bytes(min) {
                return Err(format!("Dashboards: at least {min} of memory"));
            }
        }
        let max = crate::tiers::DASHBOARDS_MAX_REPLICAS;
        if r.replicas.is_some_and(|n| n == 0 || n > max) {
            return Err(format!("Dashboards: between 1 and {max} replicas"));
        }
        Ok((memory, r.replicas))
    }

    /// Check a tiered create against the tier rules (`tiers`), before
    /// anything is written (#52), and turn it into the topology's sizes. Every
    /// message names the tier: the wizard shows it next to that row. A tier's
    /// `nodes` is per zone (ADR-077 amendment 2): the total is that times
    /// `zones`, and the minimums are checked on the total.
    pub fn parse_tiers(
        purpose: &str,
        req: TiersReq,
        zones: u32,
    ) -> Result<(crate::topology::TierSet, crate::tiers::Lifecycle), String> {
        use crate::tiers::Tier;
        if purpose == "search" {
            return Err(
                "data tiers are for observability and security deployments; a search \
                 deployment keeps its indices on one tier"
                    .into(),
            );
        }
        // Days for exactly the tiers added: a count for an absent tier (or a
        // tier without one) is a form out of step with itself, not something
        // to guess a lifecycle from.
        for (t, added, days) in [
            (Tier::Warm, req.warm.is_some(), req.days.warm),
            (Tier::Cold, req.cold.is_some(), req.days.cold),
        ] {
            match (added, days.is_some()) {
                (true, false) => return Err(format!("{} tier: added without its days", t.name())),
                (false, true) => {
                    return Err(format!(
                        "{} tier: days given for a tier that is not added",
                        t.name()
                    ))
                }
                _ => {}
            }
        }
        req.days.validate()?;
        let size = |t: Tier, r: TierReq| -> Result<crate::topology::TierSize, String> {
            let name = t.name();
            let min = crate::tiers::min_nodes(t);
            let nodes = r.nodes.saturating_mul(zones);
            if nodes < min {
                return Err(format!(
                    "{name} tier: at least {min} nodes in all, so every index keeps a \
                     replica on a second node of the tier"
                ));
            }
            crate::k8s::memory_check(&r.memory).map_err(|e| format!("{name} tier: {e:#}"))?;
            crate::tiers::disk_check(t, &r.memory, &r.disk)?;
            let cpu = match r.cpu.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                Some(c) => {
                    crate::tiers::cpu_from_request(c).map_err(|e| format!("{name} tier: {e}"))?
                }
                None => crate::tiers::cpu_for(t.kind(), &r.memory)
                    .ok_or_else(|| format!("{name} tier: invalid memory '{}'", r.memory))?,
            };
            Ok(crate::topology::TierSize {
                nodes,
                memory: r.memory,
                disk: r.disk,
                cpu: Some(cpu),
            })
        };
        Ok((
            crate::topology::TierSet {
                hot: size(Tier::Hot, req.hot)?,
                warm: req.warm.map(|r| size(Tier::Warm, r)).transpose()?,
                cold: req.cold.map(|r| size(Tier::Cold, r)).transpose()?,
            },
            req.days,
        ))
    }

    /// A hot-only create keeps ADR-016's floor: at least 3 nodes, so every
    /// index keeps a replica on a second node. `None` is the wizard's "" — the
    /// 3-node default. Create only: a save is `node_scale_check`'s.
    pub fn hot_only_nodes_check(replicas: Option<u32>) -> Result<(), String> {
        match replicas {
            Some(n) if n < crate::tiers::min_nodes(crate::tiers::Tier::Hot) => Err(format!(
                "{n} nodes: a deployment needs at least 3 nodes, so every index keeps a \
                 replica on a second node"
            )),
            _ => Ok(()),
        }
    }

    /// What a save may do with a deployment's purpose and retention.
    /// `Ok(true)` = reset the retention to the new purpose's default (ADR-062,
    /// an untiered purpose change). A tiered deployment's retention is its
    /// lifecycle, so it is kept across observability ↔ security; and it
    /// cannot become `search` (tiers are not offered for search, and removing
    /// them is a day-2 operation of its own).
    pub fn tiered_save_rule(
        before_purpose: &str,
        purpose: &str,
        tiered: bool,
    ) -> Result<bool, String> {
        if tiered && purpose == "search" {
            return Err(
                "this deployment has data tiers, which a search deployment does not \
                 use; keep it observability or security"
                    .into(),
            );
        }
        Ok(!tiered && before_purpose != purpose)
    }

    /// Turn the wizard's free-form override fields into typed `CreateOverrides`.
    ///
    /// A non-empty `nodes` that isn't a number is a REFUSAL, not a fallback
    /// (#52): silently dropping it would reset an edited deployment's node
    /// count back to its preset — a change the user never asked for.
    pub fn parse_overrides(
        nodes: String,
        memory: String,
        disk: String,
        config: String,
        monitors: Option<String>,
    ) -> Result<crate::k8s::CreateOverrides, String> {
        let opt = |s: String| {
            let t = s.trim().to_string();
            (!t.is_empty()).then_some(t)
        };
        let replicas =
            match nodes.trim() {
                "" => None,
                n => Some(n.parse::<u32>().map_err(|_| {
                    format!("invalid node count '{n}': use a whole number of nodes")
                })?),
            };
        let mut additional = serde_json::Map::new();
        for line in config.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim();
                if !k.is_empty() {
                    additional.insert(
                        k.to_string(),
                        serde_json::Value::String(v.trim().to_string()),
                    );
                }
            }
        }
        let monitors = monitors
            .map(|m| {
                m.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(crate::k8s::CreateOverrides {
            replicas,
            memory: opt(memory),
            disk: opt(disk),
            additional_config: additional,
            monitors,
            // Set by the create handler only; a save never carries a version
            // (ADR-048 invariant 1).
            version: None,
            // Set by the create handler / a purpose change only (ADR-062).
            retention: None,
            // Set by the create handler only (ADR-077 amendment 1).
            tiers: None,
            // Set by the create handler only (ADR-077 amendment 2).
            zones: 1,
            // Set by both handlers from the request's `cpu` map (amendment 3).
            cpu: crate::tiers::CpuMap::new(),
            fit: false,
            // Set by both handlers from the request's `dashboards` (amendment 4).
            dashboards_memory: None,
            dashboards_replicas: None,
            dedicated: Default::default(),
        })
    }

    // #52: the `kubernetes` baseline that used to be force-seeded here is
    // gone. The wizard's default-checked K3S toggle (frontend) keeps the
    // common path identical; the API path respects the selection verbatim.

    // ───────────────────────── auth helpers ────────────────────────────

    /// The verified session on this request, if any.
    ///
    /// Delegates to `auth::session_from_cookies` rather than re-splitting the
    /// cookie here: since #79 a token has two shapes (admin, and tenant-
    /// carrying) and a second parser would be a second thing to get wrong.
    /// This is also the extraction point handlers use to scope by tenant —
    /// `session(headers).and_then(|s| s.tenant)` — which is the seam #80's
    /// ownership enforcement builds on.
    fn session(headers: &HeaderMap) -> Option<crate::auth::Session> {
        crate::auth::session_from_cookies(headers.get(header::COOKIE)?.to_str().ok()?)
    }

    /// A bare 200 carrying a single `Set-Cookie` header.
    fn cookie_response(cookie: String) -> Response {
        let mut resp = StatusCode::OK.into_response();
        if let Ok(hv) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().insert(header::SET_COOKIE, hv);
        }
        resp
    }

    // ───────────────────────── handlers: auth ──────────────────────────

    async fn auth_state(headers: HeaderMap) -> Json<AuthStateDto> {
        let first_run = crate::auth::is_first_run().await;
        let session = session(&headers);
        Json(AuthStateDto {
            first_run,
            authenticated: session.is_some(),
            username: session.as_ref().map(|s| s.user.clone()),
            tenant: session.and_then(|s| s.tenant),
        })
    }

    async fn login(Json(req): Json<LoginReq>) -> Result<Response, ApiError> {
        // The installation admin is tried first and unchanged: with the #79
        // flag off `tenants::authenticate` returns `None` without touching the
        // datastore, so this handler behaves exactly as it did before.
        if crate::auth::check_credentials(&req.username, &req.password).await {
            let token = crate::auth::make_token(&req.username);
            return Ok(cookie_response(crate::auth::session_cookie(&token)));
        }
        match crate::tenants::authenticate(&req.username, &req.password).await {
            Ok(Some(principal)) => {
                let token = crate::auth::make_tenant_token(&principal.email, &principal.tenant_id);
                return Ok(cookie_response(crate::auth::session_cookie(&token)));
            }
            Ok(None) => {}
            // A datastore failure is a failed login, never a bypass.
            Err(e) => tracing::error!("control-plane account lookup failed: {e:#}"),
        }
        Err(ApiError::unauthorized("Invalid username or password"))
    }

    async fn logout() -> Response {
        cookie_response(crate::auth::clear_cookie())
    }

    async fn setup_admin(Json(req): Json<SetupReq>) -> Result<Response, ApiError> {
        if req.password != req.confirm {
            return Err(ApiError::bad_request("passwords do not match"));
        }
        crate::auth::complete_setup(&req.username, &req.password)
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        // Auto-login: hand the new admin a session straight away.
        let token = crate::auth::make_token(&req.username);
        Ok(cookie_response(crate::auth::session_cookie(&token)))
    }

    // ── tenant auth handlers (#79) ─────────────────────────────────────
    //
    // Self-serve account flows on the ADR-041 datastore. All four are
    // unauthenticated by necessity — a stranger has no session — and all four
    // 404 unless `VELOX_MULTITENANT_AUTH` is on, so with the flag off this
    // surface does not exist rather than merely refusing.
    //
    // The responses are shaped by one rule: **a stranger must not learn which
    // addresses have accounts.** Signup answers `202 accepted` whether or not
    // the address was free; a reset request answers `202 accepted` whether or
    // not the account exists; a bad verification or reset link answers the same
    // way whether it is unknown, expired or already spent. The only 400s are
    // for input the user can see is wrong in their own form (a malformed
    // address, a free mailbox, a short password). The domain logic and the
    // reasoning behind it live in `src/tenants.rs`.

    #[derive(Deserialize)]
    pub struct SignupReq {
        pub email: String,
        pub password: String,
        /// Optional human name for the tenant; the slug is derived from it.
        #[serde(default)]
        pub tenant_name: Option<String>,
    }

    #[derive(Deserialize)]
    pub struct TokenReq {
        pub token: String,
    }

    #[derive(Deserialize)]
    pub struct EmailReq {
        pub email: String,
    }

    #[derive(Deserialize)]
    pub struct ResetReq {
        pub token: String,
        pub password: String,
    }

    /// 404 when the flag is off — the endpoint is absent, not forbidden.
    fn require_tenant_auth() -> Result<(), ApiError> {
        if crate::tenants::enabled() {
            Ok(())
        } else {
            Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "self-serve accounts are not enabled on this installation",
            ))
        }
    }

    /// The one answer every enumeration-safe path gives.
    fn accepted(message: &str) -> Response {
        (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "status": "accepted", "message": message })),
        )
            .into_response()
    }

    async fn signup(Json(req): Json<SignupReq>) -> Result<Response, ApiError> {
        require_tenant_auth()?;
        crate::tenants::signup(&req.email, &req.password, req.tenant_name.as_deref())
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        Ok(accepted(
            "If that address can be registered, a confirmation link is on its way.",
        ))
    }

    async fn verify_email(Json(req): Json<TokenReq>) -> Result<Response, ApiError> {
        require_tenant_auth()?;
        let verified = crate::tenants::verify_email(&req.token)
            .await
            .map_err(ApiError::internal)?;
        if verified {
            Ok(Json(serde_json::json!({ "verified": true })).into_response())
        } else {
            Err(ApiError::bad_request(
                "That confirmation link is no longer valid. Request a new one.",
            ))
        }
    }

    async fn request_password_reset(Json(req): Json<EmailReq>) -> Result<Response, ApiError> {
        require_tenant_auth()?;
        crate::tenants::request_password_reset(&req.email)
            .await
            .map_err(ApiError::internal)?;
        Ok(accepted(
            "If that address has an account, a reset link is on its way.",
        ))
    }

    async fn reset_password(Json(req): Json<ResetReq>) -> Result<Response, ApiError> {
        require_tenant_auth()?;
        let reset = crate::tenants::reset_password(&req.token, &req.password)
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        if reset {
            Ok(Json(serde_json::json!({ "reset": true })).into_response())
        } else {
            Err(ApiError::bad_request(
                "That reset link is no longer valid. Request a new one.",
            ))
        }
    }

    // ───────────────────────── handlers: bootstrap ─────────────────────

    async fn bootstrap_status(scope: Scope) -> Result<Json<BootstrapStatus>, ApiError> {
        scope.require_admin()?;
        let mut dto = crate::bootstrap::status()
            .await
            .map(bootstrap_dto)
            .map_err(ApiError::internal)?;
        // The admin notice for #122. Read here, not in `bootstrap::status()`,
        // which is the cluster probe and knows nothing of Postgres.
        dto.unisolated_tenants = crate::tenants::unisolated_slugs().await;
        Ok(Json(dto))
    }

    /// Build identity (#55). Installation-level: the image digest and operator
    /// are facts about the host install, not about any tenant's deployment.
    async fn build_info(scope: Scope) -> Result<Json<BuildInfo>, ApiError> {
        scope.require_admin()?;
        Ok(Json(crate::build_info::collect().await))
    }

    /// Operator upgrade from Settings (#176, ADR-066): the impact report, the
    /// grant and the job. Installation-level, like the operator itself.
    async fn operator_upgrade_status(
        scope: Scope,
    ) -> Result<Json<crate::operator_upgrade::Report>, ApiError> {
        scope.require_admin()?;
        crate::operator_upgrade::report()
            .await
            .map(Json)
            .map_err(ApiError::internal)
    }

    /// Start the operator upgrade. The verdict is recomputed server-side; a
    /// refusal says why (409), never a silent no-op.
    async fn operator_upgrade(scope: Scope) -> Result<StatusCode, ApiError> {
        scope.require_admin()?;
        crate::operator_upgrade::start()
            .await
            .map(|()| StatusCode::ACCEPTED)
            .map_err(ApiError::conflict)
    }

    async fn bootstrap_ensure(scope: Scope) -> Result<Json<BootstrapStatus>, ApiError> {
        scope.require_admin()?;
        crate::bootstrap::ensure()
            .await
            .map(bootstrap_dto)
            .map(Json)
            .map_err(ApiError::internal)
    }

    /// Read-only storage classification (ADR-031). The create flow polls this to
    /// know whether creating a cluster will auto-install Longhorn and to render
    /// the install progress + completion notice. Never triggers an install.
    async fn storage_status(scope: Scope) -> Result<Json<StorageStatus>, ApiError> {
        scope.require_admin()?;
        crate::bootstrap::storage_status()
            .await
            .map(storage_dto)
            .map(Json)
            .map_err(ApiError::internal)
    }

    // ───────────────────────── handlers: deployments ───────────────────

    /// What is running on the HOST cluster that could be monitored. Admin-only
    /// — it enumerates workloads across namespaces, which for a tenant would be
    /// a window onto other tenants' (and the operator's) deployments.
    async fn discover(scope: Scope) -> Result<Json<Discovery>, ApiError> {
        scope.require_admin()?;
        crate::discovery::discover()
            .await
            .map(Json)
            .map_err(ApiError::internal)
    }

    /// Only the caller's deployments: a tenant sees its own namespace filtered
    /// by its owner label, the admin sees everything (`k8s::list_clusters`).
    async fn list_deployments(scope: Scope) -> Result<Json<Vec<ClusterStatus>>, ApiError> {
        let v = crate::k8s::list_deployments(&scope)
            .await
            .map_err(ApiError::internal)?;
        Ok(Json(v.into_iter().map(to_dto).collect()))
    }

    /// Host-cluster capacity & health for the Capacidade panel (node CPU/mem/
    /// disk + "how many more deployments fit"). No-arg read → GET.
    ///
    /// Admin-only: it reports the whole cluster's free resources, which is
    /// aggregate information about every other tenant's footprint. A tenant's
    /// view of headroom is its ADR-041 quota (#84), not the host's node list.
    async fn cluster_capacity(scope: Scope) -> Result<Json<ClusterCapacity>, ApiError> {
        scope.require_admin()?;
        crate::capacity::cluster_capacity()
            .await
            .map(Json)
            .map_err(ApiError::internal)
    }

    /// `?names=true` opts real deployment and index-family names (and, for the
    /// admin, tenant slugs) into the profile. Absent or anything else: off.
    #[derive(Deserialize)]
    pub struct ClusterProfileQuery {
        #[serde(default)]
        names: bool,
    }

    /// The ADR-060 cluster profile: a bounded, derived, read-only document of
    /// size, shape, load and health, for the caller's own scope. It leaves the
    /// cluster only as this response — there is no other export path.
    async fn cluster_profile(
        scope: Scope,
        axum::extract::Query(q): axum::extract::Query<ClusterProfileQuery>,
    ) -> Result<Json<crate::profile::ClusterProfile>, ApiError> {
        crate::profile::gather(&scope, q.names)
            .await
            .map(Json)
            .map_err(ApiError::internal)
    }

    /// One deployment's detail, or `null`.
    ///
    /// Anti-enumeration: `scope.resolve` answers `None` identically for a name
    /// that does not exist and for one that belongs to another tenant, so this
    /// route's response cannot be used to discover that a deployment exists.
    /// The `Option` shape is unchanged — the frontend still reads `null`.
    async fn get_deployment(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<Option<ClusterStatus>>, ApiError> {
        let Some(dep) = scope.resolve(&req.name).await.map_err(ApiError::internal)? else {
            return Ok(Json(None));
        };
        let d = crate::k8s::get_deployment(&dep)
            .await
            .map_err(ApiError::internal)?;
        Ok(Json(d.map(to_dto)))
    }

    /// Deleting something that is not yours is a 404, exactly like deleting
    /// something that does not exist — including the previously silent no-op
    /// on an unknown name, which now says so.
    async fn delete_cluster(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.name).await?;
        crate::k8s::delete_cluster(&dep)
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }

    /// Rolling restart of every node and of Dashboards, on demand. The
    /// operator does the restart (one pod at a time, quorum kept); this only
    /// asks for it — see `k8s::restart_cluster`.
    ///
    /// Refused (400) while the deployment's edits are locked — creating,
    /// upgrading, or already restarting (ADR-050): a second stamp mid-wave
    /// would only restart pods the wave just brought back. Health is NOT a
    /// gate: a yellow or red deployment is exactly when someone reaches for a
    /// restart, and the operator itself never takes the cluster-manager
    /// quorum down. The UI says what a restart costs before it asks.
    async fn restart_cluster(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.name).await?;
        let status = crate::k8s::get_deployment(&dep)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::bad_request("the deployment no longer exists"))?;
        if status.upgrade.in_flight() {
            return Err(ApiError::bad_request(
                "an upgrade is in progress — restart once it has finished",
            ));
        }
        if status.activity.locks_edits {
            return Err(ApiError::bad_request(format!(
                "the deployment is {} — restart once it has settled",
                status.activity.kind
            )));
        }
        match crate::k8s::restart_cluster(&dep)
            .await
            .map_err(ApiError::internal)?
        {
            crate::k8s::RestartOutcome::Requested => Ok(StatusCode::OK),
            crate::k8s::RestartOutcome::TooSoon(secs) => Err(ApiError::bad_request(format!(
                "a restart was requested moments ago — try again in {secs}s"
            ))),
        }
    }

    /// Creates whose request is still being handled, keyed by
    /// [`create_key`]. See [`claim_create`].
    static CREATES_IN_FLIGHT: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());

    /// One create of `<namespace>/<base name>` while its request is in flight.
    /// Dropping it — success, `?` on any error, or the client hanging up and
    /// axum dropping the handler future — releases the name.
    struct CreateClaim<'a> {
        set: &'a std::sync::Mutex<std::collections::BTreeSet<String>>,
        key: String,
    }

    impl Drop for CreateClaim<'_> {
        fn drop(&mut self) {
            self.set
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.key);
        }
    }

    /// The key a create is deduplicated on: the namespace it writes into and
    /// the base name as `unique_name` will sanitize it, so `Logs` and `logs `
    /// are the same request.
    fn create_key(namespace: &str, base: &str) -> String {
        format!("{namespace}/{}", crate::k8s::sanitize_label(base))
    }

    /// #56: `None` when a create for the same key is already being handled.
    ///
    /// Every create generates a fresh `<name>-<suffix>` (ADR-020), so a repeat
    /// submit never re-applies onto the first deployment — it silently creates
    /// a SECOND one, with its own deferred provisioning task. The double-click
    /// window is the request itself (version check against the registry, the
    /// storage gate — minutes when it installs Longhorn — then the apply), so
    /// that is what is guarded. Once the first response is out, another create
    /// of the same base name is a new intent and is allowed, as before.
    ///
    /// In-process only: the backend runs as one replica, and a restart drops
    /// the in-flight requests this guards along with the set.
    fn claim_create(
        set: &std::sync::Mutex<std::collections::BTreeSet<String>>,
        key: String,
    ) -> Option<CreateClaim<'_>> {
        let fresh = set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone());
        fresh.then_some(CreateClaim { set, key })
    }

    /// 409 when the stored access settings ask for routes this cluster cannot
    /// take (#139) — checked BEFORE anything is written, so the answer is an
    /// actionable refusal instead of a raw 404 from the route apply.
    async fn refuse_unroutable_access() -> Result<(), ApiError> {
        let access = crate::access::get().await.map_err(ApiError::internal)?;
        // No domain = no route is applied (see `AccessConfig::opensearch_host`).
        if !access.ingress_enabled() {
            return Ok(());
        }
        match crate::access::route_preflight(&access)
            .await
            .map_err(ApiError::internal)?
        {
            Some(why) => Err(ApiError::conflict(format!(
                "the dashboard access settings cannot be applied: {why}. \
                 Fix them under Settings → Access; nothing was changed"
            ))),
            None => Ok(()),
        }
    }

    /// An apply's error as the API answers it: the fit's refusal (the pods
    /// do not fit the servers' free room, ADR-077 amendment 3) is a 400 with
    /// its own text; anything else is the K8s layer's 500.
    fn apply_error(e: anyhow::Error) -> ApiError {
        match refusal_of(&e) {
            Some(text) => ApiError::bad_request(text),
            None => ApiError::internal(e),
        }
    }

    /// The text of an apply error that is the request's fault — the fit's
    /// refusal (amendment 3) or a pool edit the deployment cannot take
    /// (amendment 4) — `None` for the K8s layer's own failures.
    fn refusal_of(e: &anyhow::Error) -> Option<String> {
        e.downcast_ref::<crate::capacity::FitError>()
            .map(ToString::to_string)
            .or_else(|| {
                e.downcast_ref::<crate::topology::PoolEditError>()
                    .map(ToString::to_string)
            })
    }

    /// #139: a create is whole or gone — never "error" AND "created". When
    /// `create` fails part-way (the CR is in, a route is not), `roll_back`
    /// removes what it wrote before the error is answered, so a retry cannot
    /// pile a second deployment on an orphan the user was told does not exist.
    ///
    /// Generic over both steps so the contract is tested without a cluster.
    async fn whole_or_rolled_back<RF>(
        create: impl std::future::Future<Output = anyhow::Result<()>>,
        roll_back: impl FnOnce() -> RF,
    ) -> Result<(), ApiError>
    where
        RF: std::future::Future<Output = anyhow::Result<()>>,
    {
        let Err(e) = create.await else {
            return Ok(());
        };
        match roll_back().await {
            Ok(()) => match refusal_of(&e) {
                Some(text) => Err(ApiError::bad_request(format!(
                    "{text} — nothing was created"
                ))),
                None => Err(ApiError::internal(format!(
                    "{e:#} — the deployment was rolled back; nothing was created"
                ))),
            },
            Err(r) => {
                tracing::error!("rolling back a failed create: {r:#}");
                Err(ApiError::internal(format!(
                    "{e:#} — and rolling the deployment back failed ({r:#}): \
                     if it is in the deployment list, delete it"
                )))
            }
        }
    }

    /// Create a NEW deployment. Generates a unique `<name>-<suffix>` (ADR-020)
    /// and returns the generated name (a bare JSON string) so the UI can link to it.
    ///
    /// A second create of the same base name while the first is still being
    /// handled is a 409 (#56) — see [`claim_create`].
    async fn create_cluster(
        scope: Scope,
        Json(req): Json<ClusterReq>,
    ) -> Result<Json<String>, ApiError> {
        let purpose = req.purpose;
        let mut ov = parse_overrides(req.nodes, req.memory, req.disk, req.config, req.monitors)
            .map_err(ApiError::bad_request)?;
        // The search profile installs NO agents (ADR-028) — enforce server-side,
        // the UI hiding the checkboxes is just presentation.
        if purpose == "search" {
            ov.monitors.clear();
        }
        // #52: the monitor selection is respected verbatim — empty means no
        // monitors, the Integrations tab is the enable path after create, and
        // the overview already says "no monitors installed" honestly (#47).
        // The wizard's default-checked K3S toggle keeps the common path
        // identical to what the old forced baseline produced.
        // The wizard's version choice (ADR-048 rev. 2). Only the create path
        // passes it on; `save_cluster` deliberately does not.
        ov.version = req.version.clone();
        // ADR-077 amendment 2: zones, checked before anything exists. The
        // servers are counted only for an admin asking for more than one
        // zone: a plain create, and a tenant's refusal, cost no cluster call.
        let servers =
            if zones_need_servers(req.zones, scope.is_admin()).map_err(ApiError::bad_request)? {
                crate::capacity::cluster_servers()
                    .await
                    .map_err(ApiError::internal)?
            } else {
                1
            };
        let zones =
            zones_check(req.zones, servers, scope.is_admin()).map_err(ApiError::bad_request)?;
        ov.zones = zones;
        // ADR-077 amendment 3: a CPU per pool, checked before anything exists.
        ov.cpu = cpu_of_request(req.cpu.clone())?;
        // Amendment 4: dedicated pools and Dashboards' size, likewise.
        ov.dedicated = parse_dedicated(req.dedicated, true).map_err(ApiError::bad_request)?;
        (ov.dashboards_memory, ov.dashboards_replicas) =
            parse_dashboards(req.dashboards).map_err(ApiError::bad_request)?;
        // The fit is an admin's (a tenant never sees the servers, ADR-044).
        ov.fit = scope.is_admin();
        // ADR-077 amendment 1: data tiers, checked before anything exists. The
        // lifecycle's total is the retention, so a different retention in the
        // same request is a contradiction, not a choice.
        if let Some(t) = req.tiers {
            let (sizes, days) = parse_tiers(&purpose, t, zones).map_err(ApiError::bad_request)?;
            if req.retention_days.is_some_and(|d| d != days.total()) {
                return Err(ApiError::bad_request(
                    "the tiers set the retention: the sum of their days",
                ));
            }
            ov.retention = Some((days.total(), crate::retention::Source::Override));
            ov.tiers = Some((sizes, days));
        } else {
            // Spread over zones, the count is per zone: no implicit default,
            // since "3" would silently become 3 × zones.
            if zones > 1 {
                let per_zone = ov.replicas.ok_or_else(|| {
                    ApiError::bad_request("nodes per zone is required with zones")
                })?;
                ov.replicas = Some(per_zone.saturating_mul(zones));
            }
            hot_only_nodes_check(ov.replicas).map_err(ApiError::bad_request)?;
        }
        // ADR-062: every new non-search deployment carries its retention on
        // the CR — the wizard's choice, else the installation default — so the
        // applier never has to consult the (changeable) default later.
        if let Some(default_days) = crate::retention::get()
            .await
            .map_err(ApiError::internal)?
            .for_purpose(&purpose)
            .filter(|_| ov.tiers.is_none())
        {
            // An explicit choice is an override: the admin's "apply default
            // to existing deployments" must never move it.
            let (days, source) = match req.retention_days {
                Some(d) => (d, crate::retention::Source::Override),
                None => (default_days, crate::retention::Source::Default),
            };
            crate::retention::validate_days(days).map_err(ApiError::bad_request)?;
            ov.retention = Some((days, source));
        }
        // Refuse a malformed snapshot configuration BEFORE the cluster is
        // created (#52): the repository is only registered minutes later, once
        // the cluster is green, and a create that silently drops the backup the
        // user configured is worse than a create that never happened.
        let snapshot = req.snapshot.filter(|s| s.enabled);
        if let Some(s) = snapshot.as_ref() {
            crate::snapshot::validate(s).map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        }
        // Claimed before the first await, so two requests racing in on the
        // same tick cannot both pass.
        let _in_flight = claim_create(
            &CREATES_IN_FLIGHT,
            create_key(&scope.write_namespace(), &req.name),
        )
        .ok_or_else(|| {
            ApiError::conflict(format!(
                "a deployment named '{}' is already being created — wait for it to finish",
                req.name.trim()
            ))
        })?;
        let final_name = crate::k8s::unique_name(&scope, &req.name)
            .await
            .map_err(ApiError::internal)?;
        // The new deployment is claimed INTO the caller's namespace, carrying
        // the caller's owner label — which is what makes it resolvable (and
        // only by them) on every later request.
        let dep = scope.claim(&final_name)?;
        refuse_unroutable_access().await?;
        whole_or_rolled_back(
            crate::k8s::create_cluster(&dep, &req.size, &purpose, ov),
            || crate::k8s::delete_created_objects(&dep),
        )
        .await?;
        // Monitor-at-creation (ADR-018) and the purpose profile (ADR-028) are
        // DEFERRED: OpenSearch isn't answering yet, so the work waits for the
        // cluster to settle (ADR-050) and happens in the background.
        //
        // ADR-052 — the record is written HERE, in the request path, before the
        // task exists. That ordering is the fix: a deferred apply that never
        // ran used to leave no trace but a log line, so a green deployment with
        // no agents and no profile was indistinguishable from a finished one.
        // Marking first means the failure is visible even if the backend dies
        // during the wait. It is best-effort — refusing a create because an
        // annotation would not patch is the worse trade — but a create whose
        // mark failed is loud in the log rather than silent in the product.
        if let Err(e) = crate::k8s::begin_deferred_provisioning(&dep).await {
            tracing::error!(
                "could not record the deferred provisioning of {dep}: {e:#} — the profile \
                 and monitors are still being applied, but a failure will not be reported \
                 on the deployment"
            );
        }
        // The task inherits the handle the ownership check already produced —
        // it never re-derives a target from a request body. What it applies is
        // re-read from the CR on every attempt (ADR-052), so nothing but the
        // snapshot credentials travels in memory.
        crate::k8s::spawn_deferred_provisioning(dep, snapshot);
        Ok(Json(final_name))
    }

    /// Save (upsert) an EXISTING deployment — uses the name verbatim (no suffix).
    async fn save_cluster(
        scope: Scope,
        Json(req): Json<ClusterReq>,
    ) -> Result<StatusCode, ApiError> {
        // Save edits an EXISTING deployment, so it must already resolve inside
        // the caller's scope — otherwise a save is an unauthorized create in
        // someone else's namespace.
        let dep = scope.require(&req.name).await?;
        let purpose = req.purpose;
        let mut ov = parse_overrides(req.nodes, req.memory, req.disk, req.config, req.monitors)
            .map_err(ApiError::bad_request)?;
        if purpose == "search" {
            ov.monitors.clear();
        }
        // ADR-077 amendment 3: the CPU of the pools the form changed, and
        // only those; every other pool keeps its CPU as read.
        ov.cpu = cpu_of_request(req.cpu.clone())?;
        // Amendment 4: the dedicated pools added, resized or removed, and
        // Dashboards' size — only what the form names.
        ov.dedicated = parse_dedicated(req.dedicated, false).map_err(ApiError::bad_request)?;
        (ov.dashboards_memory, ov.dashboards_replicas) =
            parse_dashboards(req.dashboards).map_err(ApiError::bad_request)?;
        // The fit is an admin's (a tenant never sees the servers, ADR-044).
        ov.fit = scope.is_admin();
        // ADR-062: a save keeps the deployment's retention — except when it
        // changes the purpose, whose default is what the user just picked.
        let before = crate::k8s::retention_of(&dep)
            .await
            .map_err(ApiError::internal)?;
        let reset = tiered_save_rule(&before.purpose, &purpose, before.tiers.is_some())
            .map_err(ApiError::bad_request)?;
        if reset {
            ov.retention = crate::retention::get()
                .await
                .map_err(ApiError::internal)?
                .for_purpose(&purpose)
                .map(|d| (d, crate::retention::Source::Default));
        }
        refuse_unroutable_access().await?;
        crate::k8s::create_cluster(&dep, &req.size, &purpose, ov)
            .await
            .map_err(apply_error)?;
        // Re-apply the purpose profile (idempotent). A save can change purpose
        // on a live deployment: retention windows move, and switching TO search
        // must honor "no agents" by removing any that are running (data kept).
        //
        // Same defect, same fix (ADR-052): this wait could time out too, and
        // then a save reported 200 with the profile unapplied and nothing on
        // the deployment to say so. The bitter joke is that clicking Save was
        // also the only known recovery from the create-path bug — an operator
        // stumbled into it — which it can only be if the save path itself does
        // not have the same hole.
        //
        // A save deliberately re-marks the record from scratch even when the
        // previous one completed: the purpose or the monitor list may have just
        // changed, and `Record::pending` re-derives from the CR the save wrote.
        if let Err(e) = crate::k8s::begin_deferred_provisioning(&dep).await {
            tracing::error!(
                "could not record the deferred re-apply on {dep}: {e:#} — profile \
                 '{purpose}' is still being re-applied, but a failure will not be \
                 reported on the deployment"
            );
        }
        crate::k8s::spawn_deferred_provisioning(dep, None);
        Ok(StatusCode::OK)
    }

    /// Re-run the deferred profile + monitor application on a deployment that
    /// is reporting `pending` or `failed` (ADR-052).
    ///
    /// The button behind "monitores não aplicados". It starts a FRESH attempt
    /// schedule — the persisted counter is what stops an automatic retry loop,
    /// and a person asking for one is not that loop. Returns as soon as the
    /// work is accepted, because settling takes minutes; the deployment's
    /// `provisioning` field is where the outcome shows up.
    ///
    /// Safe to call on a deployment with nothing outstanding, and safe to call
    /// twice: every item applied is an idempotent upsert, and the applier
    /// re-reads what is owed from the CR rather than from this request.
    async fn retry_provisioning(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.name).await?;
        crate::k8s::begin_deferred_provisioning(&dep)
            .await
            .map_err(ApiError::internal)?;
        crate::k8s::spawn_deferred_provisioning(dep, None);
        Ok(StatusCode::ACCEPTED)
    }

    // ─────────────────── handlers: version upgrade (ADR-048) ───────────

    /// Versions the create wizard offers: the newest few the hourly upstream
    /// check confirmed (both images published), falling back to the pinned
    /// catalog when the check never answered. No args → GET.
    async fn available_versions() -> Json<AvailableVersions> {
        let versions = crate::version_feed::create_choices();
        Json(AvailableVersions {
            default: versions
                .first()
                .cloned()
                .unwrap_or_else(|| crate::upgrade::DEFAULT_VERSION.to_string()),
            versions,
            discovered: !crate::version_feed::latest().is_empty(),
        })
    }

    /// What this deployment could upgrade to, and why it can't right now.
    /// Everything here is read from the CR — the UI never computes the rules.
    async fn upgrade_options(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<UpgradeOptions>, ApiError> {
        let dep = scope.require(&req.name).await?;
        let s = crate::k8s::get_deployment(&dep)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::bad_request(format!("no deployment named '{}'", req.name)))?;

        let mut targets: Vec<UpgradeTarget> = crate::upgrade::targets_for(&s.version)
            .into_iter()
            .map(|e| UpgradeTarget {
                version: e.version.to_string(),
                note: e.note.to_string(),
            })
            .collect();
        // The hourly check's find leads the list when it is ahead of everything
        // we ship — it is the version the "Upgrade vX" tag names, so the modal
        // must offer exactly it (ADR-048 rev. 2).
        if !s.suggested_version.is_empty()
            && !targets.iter().any(|t| t.version == s.suggested_version)
        {
            targets.insert(
                0,
                UpgradeTarget {
                    version: s.suggested_version.clone(),
                    note: "latest".into(),
                },
            );
        }
        let dashboards_behind =
            !s.dashboards_version.is_empty() && s.dashboards_version != s.version;

        // Blocking reasons in the order the user can act on them. A blocked
        // state explains itself in the modal (ADR-045 UI rule 1) — never a
        // disabled button with no reason.
        let blocked_reason = if s.upgrade.in_flight() {
            format!(
                "an upgrade to {} is already in progress",
                if s.target_version.is_empty() {
                    "a new version".into()
                } else {
                    s.target_version.clone()
                }
            )
        } else if s.health != "green" {
            format!(
                "the cluster is {} — a rolling upgrade needs it green",
                s.health
            )
        } else if targets.is_empty() && !dashboards_behind {
            format!("{} is the newest version we know of", s.version)
        } else {
            String::new()
        };

        Ok(Json(UpgradeOptions {
            upgrade: upgrade_dto(&s.upgrade, s.nodes_updated, s.nodes_desired),
            suggested_version: s.suggested_version,
            version: s.version,
            dashboards_version: s.dashboards_version,
            targets,
            blocked_reason,
            dashboards_behind,
        }))
    }

    /// Start the upgrade. Returns as soon as the operator has accepted phase 1;
    /// progress is read back from the CR (`get_deployment` / the SSE stream).
    ///
    /// A failed pre-flight is a 400 with the reason — the CR is untouched.
    async fn upgrade_cluster(
        scope: Scope,
        Json(req): Json<UpgradeReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.name).await?;
        crate::k8s::upgrade_cluster(
            &dep,
            &req.version,
            req.allow_untested,
            req.confirm_unverified,
        )
        .await
        // The pre-flight's refusals ARE the user-facing message (invariant 4):
        // `{e:#}` keeps the context chain, so an operator string arrives whole.
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        Ok(StatusCode::OK)
    }

    // ──────────────── handlers: activity (ADR-050) ─────────────────────

    /// What the cluster is saying about this deployment right now — the
    /// "Detalhes" accordion. Read-only, no new RBAC: Kubernetes Events, pod
    /// container state and the operator's `componentsStatus`. Not container
    /// logs; the ADR explains why they would be both broader and less useful.
    async fn deployment_activity_log(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<Vec<ActivityLine>>, ApiError> {
        let dep = scope.require(&req.name).await?;
        // Capped so a long-lived deployment cannot grow the response without
        // bound. This is a live window, not an audit trail — Kubernetes expires
        // its own events after an hour anyway.
        let lines = crate::k8s::activity_log(&dep, 60)
            .await
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        Ok(Json(
            lines
                .into_iter()
                .map(|l| ActivityLine {
                    at: l.at,
                    severity: l.severity.to_string(),
                    source: l.source.to_string(),
                    object: l.object,
                    title: l.title,
                    detail: l.detail,
                })
                .collect(),
        ))
    }

    // ──────────────── handlers: snapshots (ADR-049) ────────────────────

    /// The saved snapshot configuration of one deployment. Credentials come
    /// back as the `secret_kept` sentinel, never in clear.
    async fn snapshot_config(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<SnapshotConfigDto>, ApiError> {
        let dep = scope.require(&req.name).await?;
        let (config, state, has_credentials) = crate::k8s::get_snapshot_config(&dep)
            .await
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        Ok(Json(SnapshotConfigDto {
            config,
            state: snapshot_dto(&state),
            has_credentials,
            deployment: req.name,
        }))
    }

    /// Dry-run: would saving this configuration restart the nodes, and would it
    /// be refused? Read-only — nothing is written, so the UI can ask before it
    /// shows the confirmation.
    async fn plan_snapshot_config(
        scope: Scope,
        Json(req): Json<SnapshotReq>,
    ) -> Result<Json<crate::k8s::SnapshotPlan>, ApiError> {
        let dep = scope.require(&req.name).await?;
        crate::k8s::plan_snapshot_config(&dep, &req.config)
            .await
            .map(Json)
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))
    }

    /// Write it. A failed pre-flight is a 400 whose body is the refusal itself
    /// — no Secret, no CR slice and no policy are left behind (invariant 3).
    async fn save_snapshot_config(
        scope: Scope,
        Json(req): Json<SnapshotReq>,
    ) -> Result<Json<crate::k8s::SnapshotPlan>, ApiError> {
        let dep = scope.require(&req.name).await?;
        crate::k8s::set_snapshot_config(&dep, req.config)
            .await
            .map(Json)
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))
    }

    /// Ask OpenSearch to reach the bucket from every node. Writes nothing —
    /// the analogue of `test_auth_provider`. The S3 reason on failure (403,
    /// wrong endpoint, missing bucket) is the whole value of this call, so it
    /// is passed through verbatim.
    async fn verify_snapshot_repo(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<ProbeDto>, ApiError> {
        let dep = scope.require(&req.name).await?;
        match crate::k8s::verify_snapshot_repo(&dep).await {
            Ok(nodes) => Ok(Json(ProbeDto {
                ok: true,
                checks: vec![format!("nodes:{nodes}")],
                error: None,
            })),
            Err(e) => Ok(Json(ProbeDto {
                ok: false,
                checks: vec![],
                error: Some(format!("{e:#}")),
            })),
        }
    }

    // ───────────────────────── handlers: sizing (ADR-016) ──────────────

    /// Every number the wizard needs to propose and check data tiers the way
    /// `parse_tiers` will (ADR-077 amendment 1). Static, like the presets.
    async fn tier_defaults() -> Json<crate::tiers::Defaults> {
        Json(crate::tiers::defaults())
    }

    /// The preset sizing tiers, resolved from `k8s::sizing()` (the single
    /// source). No args → GET. The wizard renders its size cards from this
    /// instead of a hardcoded list.
    async fn sizing_presets() -> Json<Vec<crate::k8s::SizingProfile>> {
        Json(crate::k8s::sizing_presets())
    }

    /// Resolve the wizard's custom-size inputs into a full profile — 3 nodes,
    /// heap auto-derived as half the memory (ADR-016). Has a body → POST.
    async fn custom_sizing(Json(req): Json<CustomSizingReq>) -> Json<crate::k8s::SizingProfile> {
        Json(crate::k8s::custom_sizing(
            Some(&req.memory),
            Some(&req.disk),
        ))
    }

    // ───────────────────────── handlers: recipes / monitoring ──────────

    async fn apply_recipe(
        scope: Scope,
        Json(req): Json<RecipeReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        known_recipe(&req.recipe)?;
        crate::recipes::apply(&dep, &req.recipe)
            .await
            .map_err(ApiError::internal)?;
        crate::k8s::set_monitor(&dep, &req.recipe, true)
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }

    /// A recipe id the binary does not know is the caller's mistake: 400, not
    /// the 500 `recipes::apply` refusing it would become.
    fn known_recipe(recipe: &str) -> Result<(), ApiError> {
        if crate::recipes::RECIPES.contains(&recipe) {
            Ok(())
        } else {
            Err(ApiError::bad_request(format!("unknown recipe: {recipe}")))
        }
    }

    async fn disable_recipe(
        scope: Scope,
        Json(req): Json<RecipeReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        crate::recipes::disable(&dep, &req.recipe)
            .await
            .map_err(ApiError::internal)?;
        crate::k8s::set_monitor(&dep, &req.recipe, false)
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }

    // ─────────────────── handlers: OTel observability stack ────────────

    /// Static description of the stack: components, images, and the resource
    /// bill — everything the panel must state *before* the user clicks Install.
    async fn otel_stack_info() -> Json<OtelStackInfo> {
        use crate::otel_stack as os;
        let cost = os::resource_cost();
        let images = [
            ("cortex", os::CORTEX_IMAGE),
            ("alertmanager", os::AM_IMAGE),
            ("os-exporter", os::OSEXP_IMAGE),
            ("data-prepper", os::DP_IMAGE),
            ("collector", os::OTEL_IMAGE),
        ];
        Json(OtelStackInfo {
            version: os::STACK_VERSION.to_string(),
            components: images
                .iter()
                .map(|(k, i)| OtelComponentInfo {
                    key: k.to_string(),
                    image: i.to_string(),
                })
                .collect(),
            cpu_millis: cost.cpu_millis,
            mem_mib: cost.mem_mib,
            disk_gib: cost.disk_gib,
        })
    }

    async fn install_otel_stack(
        scope: Scope,
        Json(req): Json<OtelStackReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        let targets = crate::otel_stack::ScrapeTargets {
            kube_state_metrics: req.kube_state_metrics,
            node_exporter: req.node_exporter,
        };
        crate::otel_stack::install(&dep, targets)
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }

    async fn uninstall_otel_stack(
        scope: Scope,
        Json(req): Json<OtelStackReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        crate::otel_stack::uninstall(&dep, req.delete_indices)
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }

    /// Best-effort, like `node_stats`: a component still pulling its image is
    /// `ready: 0`, not a 5xx, so the panel keeps rendering while it starts.
    async fn otel_stack_status(
        scope: Scope,
        Json(req): Json<OtelStackReq>,
    ) -> Json<crate::otel_stack::StackState> {
        // Unowned reads exactly like a stack that is not installed — the same
        // degradation `node_stats` uses, so an unauthorised name is not even a
        // timing oracle.
        let Ok(dep) = scope.require(&req.deployment).await else {
            return Json(crate::otel_stack::StackState::default());
        };
        match crate::otel_stack::status(&dep).await {
            Ok(s) => Json(s),
            Err(e) => Json(crate::otel_stack::StackState {
                error: format!("{e:#}"),
                ..Default::default()
            }),
        }
    }

    /// The credential for the published OTLP / Alertmanager routes. Its own
    /// call, never a field on the status poll — same rule as the cluster admin
    /// password.
    ///
    /// ---
    /// Set (or clear) a deployment's IP allow-list for its public routes.
    ///
    /// An empty list is the DEFAULT and means open: a customer opts in to
    /// restriction. Validation happens server-side, so a typo in a security
    /// control fails at save time rather than quietly changing who gets in.
    async fn set_ip_allow_list(
        scope: Scope,
        Json(req): Json<IpAllowReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        let cidrs: Vec<String> = req
            .cidrs
            .iter()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        crate::k8s::set_ip_allow_list(&dep, &cidrs)
            .await
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        Ok(StatusCode::OK)
    }

    /// Turn the next-generation UI on or off for one deployment.
    ///
    /// Always `chosen: true` here — this route only ever runs because a user
    /// asked. The observability stack calls `k8s::set_next_ui` directly with
    /// `chosen: false` when it needs workspaces for itself.
    ///
    /// Rolls the Dashboards pod (the operator does), and changes where saved
    /// objects are scoped: on = workspaces, off = the deployment's tenant. The
    /// UI states both consequences before asking.
    async fn set_next_ui(scope: Scope, Json(req): Json<NextUiReq>) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        crate::k8s::set_next_ui(&dep, req.enabled, true)
            .await
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        // Multi-tenancy is a consequence of workspaces, not a separate setting:
        // upstream requires it off when workspaces are on, and back on when
        // they are not, or saved objects land where nothing resolves them.
        crate::otel_stack::set_multitenancy(&dep, !req.enabled).await;
        Ok(StatusCode::OK)
    }

    /// Rotate the telemetry credential. Rolls the collector and Alertmanager
    /// pods, and breaks every exporter still holding the old password — which
    /// is why the UI confirms before calling this.
    async fn reset_otel_credentials(
        scope: Scope,
        Json(req): Json<OtelStackReq>,
    ) -> Result<Json<DashCreds>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        let (username, password) = crate::otel_stack::reset_credentials(&dep)
            .await
            .map_err(otel_error)?;
        Ok(Json(DashCreds { username, password }))
    }

    async fn otel_stack_credentials(
        scope: Scope,
        Json(req): Json<OtelStackReq>,
    ) -> Result<Json<DashCreds>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        let (username, password) = crate::otel_stack::credentials(&dep)
            .await
            .map_err(otel_error)?;
        Ok(Json(DashCreds { username, password }))
    }

    /// #140: a stack that is not installed is a 404 — the thing asked for is
    /// not there, and a 500 reads as our fault in logs and alerting. Every
    /// other failure is ours.
    fn otel_error(e: anyhow::Error) -> ApiError {
        if e.downcast_ref::<crate::otel_stack::NotInstalled>()
            .is_some()
        {
            ApiError::new(StatusCode::NOT_FOUND, e.to_string())
        } else {
            ApiError::internal(e)
        }
    }

    async fn monitoring_status(
        scope: Scope,
        Json(req): Json<RecipeReq>,
    ) -> Result<Json<MonitoringStatus>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        let n = crate::recipes::doc_count(&dep, &req.recipe)
            .await
            .map_err(ApiError::internal)?;
        let r = crate::recipes::recency(&dep, &req.recipe)
            .await
            .map_err(ApiError::internal)?;
        Ok(Json(MonitoringStatus::from_counts(n, r)))
    }

    // -- catalog routes (#75) -------------------------------------------
    // Thin shims only: the client, the trust boundary and the degraded-registry
    // policy all live in `crate::catalog` (ADR-039 / ADR-047).

    /// The Integrations tab's read (#76). ALWAYS 200 — an unreachable registry
    /// comes back as a stale/bootstrap catalog with `error` set, so the
    /// deployment screen never breaks because the registry is down.
    async fn catalog(
        scope: Scope,
        Json(req): Json<crate::catalog::CatalogReq>,
    ) -> Json<crate::catalog::CatalogView> {
        // The catalog itself is installation-wide (the registry's package
        // list), but the *installed* overlay is per deployment. A deployment
        // the caller does not own resolves to `None` and is answered exactly
        // like "no deployment given": the package list, nothing installed.
        let dep = match req.deployment.as_deref() {
            Some(name) => scope.resolve(name).await.unwrap_or(None),
            None => None,
        };
        Json(crate::catalog::view(dep.as_ref()).await)
    }

    /// Install an integration from the registry: download → verify signature →
    /// apply through the fixed engine → record `id@version` on the deployment.
    async fn catalog_install(
        scope: Scope,
        Json(req): Json<crate::catalog::CatalogInstallReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        integration_id(&req.id)?;
        crate::catalog::install(&dep, &req.id, req.version.as_deref(), req.inputs.as_ref())
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }
    /// What one integration brings, before anything is installed: the
    /// collection config, the ingest pipeline, the index template, the index
    /// patterns and the dashboards. The console shows this when an operator
    /// picks an integration for a policy, which is the moment the Fleet-style
    /// promise ("turn it on and it is useful") is either kept or broken.
    /// Installation-wide like `/catalog`, and the package is verified before
    /// a byte of it is described.
    async fn integration_artifacts(
        _scope: Scope,
        Json(req): Json<crate::catalog::IntegrationArtifactsReq>,
    ) -> Result<Json<crate::catalog::IntegrationArtifacts>, ApiError> {
        integration_id(&req.id)?;
        crate::catalog::artifacts(&req.id)
            .await
            .map(Json)
            .map_err(ApiError::internal)
    }
    /// The Spec 2.0 catalogue (ADR-074): `packages/index.json` with the
    /// version this core would install and the deployment's policies that
    /// activate each package. ALWAYS 200, like `/catalog`.
    async fn catalog_v2(
        scope: Scope,
        Json(req): Json<crate::catalog::CatalogV2Req>,
    ) -> Json<crate::catalog::CatalogV2View> {
        let dep = match req.deployment.as_deref() {
            Some(name) => scope.resolve(name).await.unwrap_or(None),
            None => None,
        };
        Json(crate::catalog::view_v2(dep.as_ref(), req.include_prerelease).await)
    }

    /// One Spec 2.0 package as the generated form needs it, read off the
    /// VERIFIED package (signature + inventory) and checked against the
    /// vendored plugin catalogue before a byte of it is described.
    async fn package_v2(
        _scope: Scope,
        Json(req): Json<crate::catalog::PackageV2Req>,
    ) -> Result<Json<crate::catalog::PackageV2View>, ApiError> {
        integration_id(&req.id)?;
        crate::catalog::package_v2(&req.id, req.version.as_deref())
            .await
            .map(Json)
            .map_err(ApiError::internal)
    }
    // -- end catalog routes (#75) ---------------------------------------

    /// Whether this installation has a Velox Mesh (ADR-068). The console
    /// branches on it: no Mesh ⇒ the install guide, Mesh but unreachable ⇒
    /// the URL and the error, Mesh ⇒ the fleet. A tenant gets the two facts
    /// and nothing else — the URL and the probe error are infrastructure.
    async fn mesh_status(scope: Scope) -> Json<crate::mesh::MeshStatus> {
        let mut s = crate::mesh::status().await;
        if !scope.is_admin() {
            s.url = None;
            s.error = None;
        }
        Json(s)
    }

    /// Install — or reapply, which upgrades it to the image this core names —
    /// the Velox Mesh in its own namespace (ADR-072 amendment 5), then find
    /// it and give every deployment its route. Admin-only: one Mesh serves
    /// the installation. Answers the status the screen then shows; the pod
    /// may still be starting, which `reachable: false` says honestly.
    async fn mesh_install(scope: Scope) -> Result<Json<crate::mesh::MeshStatus>, ApiError> {
        scope.require_admin()?;
        if std::env::var("VELOX_MESH_URL").is_ok_and(|v| !v.trim().is_empty()) {
            return Err(ApiError::bad_request(
                "this control plane is pointed at a Mesh by VELOX_MESH_URL; unset it to use the one installed here",
            ));
        }
        let image = std::env::var("VELOX_MESH_IMAGE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        crate::k8s::install_mesh(image.as_deref())
            .await
            .map_err(ApiError::internal)?;
        crate::mesh::discover().await;
        let cfg = crate::access::get().await.map_err(ApiError::internal)?;
        crate::access::backfill_ingresses(&cfg, &scope)
            .await
            .map_err(ApiError::internal)?;
        Ok(Json(crate::mesh::status().await))
    }

    #[derive(Deserialize)]
    struct MeshUninstallReq {
        /// Also drop its database, role and Secret: every agent, policy and
        /// token is forgotten.
        #[serde(default)]
        purge: bool,
    }

    /// Uninstall the Velox Mesh installed here (ADR-072 amendment 5): the
    /// workload and each deployment's route; with `purge`, its data. Admin-
    /// only, and refused while VELOX_MESH_URL points at a Mesh elsewhere —
    /// that one is not this console's to remove.
    async fn mesh_uninstall(
        scope: Scope,
        Json(req): Json<MeshUninstallReq>,
    ) -> Result<Json<crate::mesh::MeshStatus>, ApiError> {
        scope.require_admin()?;
        if std::env::var("VELOX_MESH_URL").is_ok_and(|v| !v.trim().is_empty()) {
            return Err(ApiError::bad_request(
                "this control plane is pointed at a Mesh by VELOX_MESH_URL; that Mesh is not installed by this console",
            ));
        }
        crate::k8s::uninstall_mesh(req.purge)
            .await
            .map_err(ApiError::internal)?;
        crate::mesh::discover().await;
        Ok(Json(crate::mesh::status().await))
    }

    /// Remove one of the deployment's agents from its fleet — row and
    /// credential (a running host is refused on its next check-in).
    async fn mesh_forget_agent(
        scope: Scope,
        Json(req): Json<MeshDepReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        mesh_forward(&scope, req, "forget_agent").await
    }

    /// Every Mesh request about a deployment starts here (ADR-072).
    #[derive(Deserialize)]
    struct MeshDepReq {
        deployment: String,
        #[serde(flatten)]
        rest: serde_json::Map<String, serde_json::Value>,
    }

    /// Resolve the deployment, then forward the rest of the body to the Mesh
    /// about it. The pair the Mesh partitions on comes from the `Deployment`
    /// the scope minted, never from the request — which is what makes every
    /// Mesh route resolve-before-read, like the OpenSearch layer.
    async fn mesh_forward(
        scope: &Scope,
        req: MeshDepReq,
        path: &str,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        crate::mesh::call_for(&dep, path, serde_json::Value::Object(req.rest))
            .await
            .map(Json)
            .map_err(mesh_err)
    }

    /// The Mesh speaks the core's error shape and `mesh::read_mesh` keeps its
    /// words; a refusal it phrased ("not a policy of deployment …") is the
    /// operator's 400, not a 500 of ours.
    fn mesh_err(e: anyhow::Error) -> ApiError {
        let msg = format!("{e:#}");
        // The Mesh's refusals, and the package contract's (`velox_integrations::
        // Error::{Variable, Input}`: an input the package does not declare, a
        // required value missing, a host-only variable given for the cluster)
        // are the caller's to fix, not ours.
        // ...and so is a policy that names no endpoint, or one the settings no
        // longer hold (`mesh::resolve_endpoints`, ADR-072 amendment 2).
        if msg.contains("the Mesh answered 400")
            || msg.contains("the Mesh answered 404")
            || msg.contains("variable `")
            || msg.contains("input `")
            || msg.contains("names no OpenSearch endpoint")
            || msg.contains("names no Velox Mesh endpoint")
            || msg.contains("is not configured on this deployment")
        {
            ApiError::bad_request(msg)
        } else {
            ApiError::internal(e)
        }
    }

    /// The deployment's fleet in one read: where the operator is in the
    /// guided onboarding, its policies, every agent's derived status and each
    /// policy's rollout. The console never talks to the Mesh directly — the
    /// core holds the session and the service token, and the Mesh's URL stays
    /// infrastructure.
    async fn mesh_overview(
        scope: Scope,
        Json(req): Json<MeshDepReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        mesh_forward(&scope, req, "overview").await
    }

    /// Compile a policy draft and store it as a new revision. Compiling
    /// happens HERE because this is the only process holding verified
    /// packages (ADR-039); the Mesh stores what it is handed.
    async fn mesh_save_policy(
        scope: Scope,
        Json(req): Json<crate::mesh::PolicyDraft>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        // The destination must be a deployment this caller owns: a policy is
        // a write of that deployment's data path.
        let dep = scope.require(&req.deployment).await?;
        let revision = crate::mesh::save_policy(&req, &dep, scope.tenant_id())
            .await
            .map_err(mesh_err)?;
        Ok(Json(serde_json::json!({ "revision": revision })))
    }

    /// Mint an enrollment token for one of the deployment's policies.
    /// Returned once; the Mesh keeps only its hash.
    async fn mesh_enrollment_token(
        scope: Scope,
        Json(req): Json<MeshDepReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        mesh_forward(&scope, req, "enrollment_token").await
    }

    /// Move an agent to another policy of the same deployment. No push: the
    /// agent's next check-in sees a different hash and applies it. Another
    /// deployment's policy is refused by the Mesh (ADR-072 §3).
    async fn mesh_assign_policy(
        scope: Scope,
        Json(req): Json<MeshDepReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        mesh_forward(&scope, req, "assign_policy").await
    }

    /// The current document of one of the deployment's policies — what the
    /// Data tab edits an activation from (ADR-073).
    async fn mesh_policy(
        scope: Scope,
        Json(req): Json<MeshDepReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        mesh_forward(&scope, req, "policy").await
    }

    /// Delete one of the deployment's policies. The Mesh refuses (400, with
    /// the count) while a live agent runs it — every agent runs a policy
    /// (ADR-072 amendment 2). OpenSearch is not touched: the policy's
    /// `veloxagent-*` artifacts are shared by name (ADR-071).
    async fn mesh_delete_policy(
        scope: Scope,
        Json(req): Json<MeshDepReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        mesh_forward(&scope, req, "delete_policy").await
    }

    /// Unenrol a host from the deployment's fleet.
    async fn mesh_unenrol(
        scope: Scope,
        Json(req): Json<MeshDepReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        mesh_forward(&scope, req, "unenrol").await
    }

    #[derive(Serialize)]
    struct MeshSettingsView {
        #[serde(flatten)]
        settings: crate::mesh::MeshSettings,
        /// The in-cluster OpenSearch address in endpoint shape, for the
        /// settings screen to offer as a one-click endpoint. Offered, never
        /// assumed (ADR-072 amendment 2).
        in_cluster_os_host: String,
    }

    /// The deployment's Mesh settings (ADR-072 §5, amendment 2), off its CR:
    /// the named endpoints its policies bind to.
    async fn mesh_settings(
        scope: Scope,
        Json(req): Json<MeshDepReq>,
    ) -> Result<Json<MeshSettingsView>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        let settings = crate::k8s::mesh_settings(&dep)
            .await
            .map_err(ApiError::internal)?;
        Ok(Json(MeshSettingsView {
            in_cluster_os_host: crate::k8s::in_cluster_os_host(&dep),
            settings,
        }))
    }

    #[derive(Deserialize)]
    struct MeshSaveSettingsReq {
        deployment: String,
        #[serde(flatten)]
        settings: crate::mesh::MeshSettings,
    }

    /// Write the deployment's Mesh settings. An endpoint a policy still names
    /// cannot be removed (400 naming the policy): the policy would otherwise
    /// fail at its next compile, far from the screen that caused it. A
    /// changed address takes effect on the policy's next save — a compiled
    /// revision is immutable, and agents on the old address keep it until the
    /// operator saves the policy again.
    async fn mesh_save_settings(
        scope: Scope,
        Json(req): Json<MeshSaveSettingsReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        // The screen sends back the derived public-route endpoints with the
        // rest; they are the core's, not the operator's, so they are dropped
        // before anything is checked or written (ADR-072 amendment 4) — on
        // both sides of the comparison, or keeping them would read as a removal.
        let next = crate::mesh::without_route_endpoints(req.settings);
        crate::mesh::validate_settings(&next).map_err(ApiError::bad_request)?;
        let current = crate::mesh::without_route_endpoints(
            crate::k8s::mesh_settings(&dep)
                .await
                .map_err(ApiError::internal)?,
        );
        // Only when a Mesh holds policies to check against; without one no
        // policy can exist. A configured Mesh that does not answer is an
        // error here — removing an endpoint blind is the thing this guards.
        let rows = crate::mesh::policy_endpoint_rows(&dep)
            .await
            .map_err(mesh_err)?;
        let in_use = crate::mesh::removed_endpoints_in_use(&current, &next, &rows);
        if let Some((policy, endpoint)) = in_use.first() {
            return Err(ApiError::bad_request(format!(
                "endpoint `{endpoint}` is still used by policy {policy}; rebind the policy first"
            )));
        }
        crate::k8s::set_mesh_settings(&dep, &next)
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }

    /// Can the control plane reach each of the deployment's configured Mesh
    /// endpoints? The settings screen's daemon list. Coarse by design (see
    /// `mesh::probe_endpoints`): reachable or not, and why in one word.
    async fn mesh_endpoints_status(
        scope: Scope,
        Json(req): Json<MeshDepReq>,
    ) -> Result<Json<Vec<crate::mesh::EndpointProbe>>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        let settings = crate::k8s::mesh_settings(&dep)
            .await
            .map_err(ApiError::internal)?;
        Ok(Json(crate::mesh::probe_endpoints(&settings).await))
    }

    #[derive(Deserialize)]
    struct MeshPolicyEndpointsReq {
        deployment: String,
        policy_id: String,
        #[serde(flatten)]
        endpoints: velox_policy::PolicyEndpoints,
    }

    /// Rebind one of the deployment's policies to other configured endpoints
    /// (ADR-072 amendment 2): a new revision, because the OpenSearch address
    /// is baked into every collector stanza.
    async fn mesh_policy_endpoints(
        scope: Scope,
        Json(req): Json<MeshPolicyEndpointsReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        if !crate::catalog::valid_component(&req.policy_id) {
            return Err(ApiError::bad_request(format!(
                "invalid policy id: {:?}",
                req.policy_id
            )));
        }
        if !req.endpoints.complete() {
            return Err(ApiError::bad_request(
                "a policy needs both an OpenSearch endpoint and a Velox Mesh endpoint",
            ));
        }
        let revision =
            crate::mesh::set_endpoints(&dep, &req.policy_id, req.endpoints, scope.tenant_id())
                .await
                .map_err(mesh_err)?;
        Ok(Json(serde_json::json!({ "revision": revision })))
    }

    // -- integrations tab support (#76) ---------------------------------

    /// Uninstall an integration: tear down exactly the package's own
    /// `teardown` set through the engine, then clear the monitor + version.
    /// NOT `disable_recipe` — that resolves its teardown from the in-binary
    /// recipe table, which defaults to nginx for a registry-only id.
    async fn catalog_uninstall(
        scope: Scope,
        Json(req): Json<crate::catalog::CatalogUninstallReq>,
    ) -> Result<StatusCode, ApiError> {
        // Resolve before mutate — the mirror of catalog_install. Teardown
        // DELETES objects out of a deployment's OpenSearch, so an unowned name
        // must 404 here for exactly the reason it does there (#80).
        let dep = scope.require(&req.deployment).await?;
        integration_id(&req.id)?;
        // The collector goes; the backend half stays while a policy of this
        // deployment still writes through it (`catalog::uninstall` decides,
        // ADR-073 §4).
        crate::catalog::uninstall(&dep, &req.id)
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }

    // -- the one onboarding (ADR-073) ------------------------------------

    /// Add an integration to a target — the cluster collector or one of the
    /// deployment's Velox Mesh policies — with the inputs the operator turned
    /// on and configured. Both targets install the same backend half; the
    /// cluster gets a collector, a policy gets a new revision its agents pick
    /// up on their next check-in.
    async fn add_integration(
        scope: Scope,
        Json(req): Json<crate::catalog::AddIntegrationReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        integration_id(&req.id)?;
        if req.policy == crate::catalog::CLUSTER_TARGET {
            crate::catalog::install(&dep, &req.id, None, Some(&req.inputs))
                .await
                .map_err(ApiError::internal)?;
            return Ok(Json(serde_json::json!({ "target": "cluster" })));
        }
        if !crate::catalog::valid_component(&req.policy) {
            return Err(ApiError::bad_request(format!(
                "invalid policy id: {:?}",
                req.policy
            )));
        }
        let revision =
            crate::mesh::set_activation(&dep, &req.policy, &req.id, &req.inputs, scope.tenant_id())
                .await
                .map_err(mesh_err)?;
        Ok(Json(
            serde_json::json!({ "target": req.policy, "revision": revision }),
        ))
    }

    /// Take an integration off one target. The backend half is torn down
    /// only when no other target of this deployment still uses it.
    async fn remove_integration(
        scope: Scope,
        Json(req): Json<crate::catalog::RemoveIntegrationReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        integration_id(&req.id)?;
        if req.policy == crate::catalog::CLUSTER_TARGET {
            crate::catalog::uninstall(&dep, &req.id)
                .await
                .map_err(ApiError::internal)?;
            return Ok(Json(serde_json::json!({ "target": "cluster" })));
        }
        let revision = crate::mesh::unset_activation(&dep, &req.policy, &req.id, scope.tenant_id())
            .await
            .map_err(mesh_err)?;
        let still = crate::catalog::backend_still_used(
            &dep,
            &req.id,
            crate::catalog::BackendUser::Policy(&req.policy),
        )
        .await
        .map_err(ApiError::internal)?;
        if !still {
            crate::catalog::teardown_backend(&dep, &req.id)
                .await
                .map_err(ApiError::internal)?;
        }
        Ok(Json(serde_json::json!({
            "target": req.policy, "revision": revision, "backend_removed": !still
        })))
    }

    #[derive(Deserialize)]
    struct MeshCreatePolicyReq {
        deployment: String,
        id: String,
        name: String,
        /// Both required (ADR-072 amendment 2): `os_endpoint` and
        /// `mesh_endpoint` as the console sends them.
        #[serde(default)]
        os_endpoint: Option<String>,
        #[serde(default)]
        mesh_endpoint: Option<String>,
    }

    /// Create an empty policy on the deployment (ADR-073): the thing an
    /// integration is then added to — bound to one OpenSearch and one Mesh
    /// endpoint from the deployment's settings, both required.
    async fn mesh_create_policy(
        scope: Scope,
        Json(req): Json<MeshCreatePolicyReq>,
    ) -> Result<Json<serde_json::Value>, ApiError> {
        let dep = scope.require(&req.deployment).await?;
        if !crate::catalog::valid_component(&req.id) {
            return Err(ApiError::bad_request(format!(
                "invalid policy id: {:?}",
                req.id
            )));
        }
        let name = req.name.trim();
        if name.is_empty() {
            return Err(ApiError::bad_request("a policy needs a name"));
        }
        let endpoints = velox_policy::PolicyEndpoints {
            opensearch: req.os_endpoint.filter(|s| !s.trim().is_empty()),
            mesh: req.mesh_endpoint.filter(|s| !s.trim().is_empty()),
        };
        if !endpoints.complete() {
            return Err(ApiError::bad_request(
                "a policy needs both an OpenSearch endpoint and a Velox Mesh endpoint; configure them on the Mesh settings first",
            ));
        }
        let revision =
            crate::mesh::create_policy(&dep, &req.id, name, endpoints, scope.tenant_id())
                .await
                .map_err(mesh_err)?;
        Ok(Json(serde_json::json!({ "revision": revision })))
    }

    /// A malformed integration id is a 400. `catalog` refuses it too, as a
    /// guard on the URL and path it builds, but that refusal surfaces as a 500.
    fn integration_id(id: &str) -> Result<(), ApiError> {
        if crate::catalog::valid_component(id) {
            Ok(())
        } else {
            Err(ApiError::bad_request(format!(
                "invalid integration id: {id:?}"
            )))
        }
    }

    // -- end integrations tab support (#76) -----------------------------

    /// Live per-node stats for the Overview blocks (meeting 3). Best-effort:
    /// while a deployment is still provisioning OpenSearch isn't answering, so
    /// the caller treats an error as "no stats yet" and keeps the spinner.
    async fn node_stats(scope: Scope, Json(req): Json<NameReq>) -> Json<ClusterMetrics> {
        // A not-yet-green deployment has no metrics to report. Return an empty
        // snapshot (200) rather than a 5xx so the SPA's network panel stays
        // clean (issue #32 gate) — the metric bars just render zero until the
        // cluster comes up. A deployment the caller does not own takes the
        // same branch, so "not yours" is indistinguishable from "not ready".
        let Some(dep) = scope.resolve(&req.name).await.unwrap_or(None) else {
            // `capacity_enforced: true`: the empty stub has no PVCs behind it,
            // and "not enforced" is a claim about a provisioner we never saw.
            return Json(ClusterMetrics {
                capacity_enforced: true,
                ..Default::default()
            });
        };
        Json(crate::metrics::node_stats(&dep).await.unwrap_or_default())
    }

    /// Recent cluster-health time-series for the Overview (#9). Like
    /// `node_stats`, best-effort: a not-yet-green deployment (or one whose
    /// `velox-metrics-*` index doesn't exist yet) has no series, so an error
    /// degrades to an empty 200 and the SPA shows "still collecting" instead of
    /// surfacing a console error (issue #32 gate).
    async fn metrics_series(scope: Scope, Json(req): Json<MetricSeriesReq>) -> Json<MetricSeries> {
        let window = req.window_minutes.unwrap_or(60);
        let buckets = req.buckets.unwrap_or(60);
        // Same degradation as `node_stats`: unowned reads like not-collecting.
        let Some(dep) = scope.resolve(&req.name).await.unwrap_or(None) else {
            return Json(MetricSeries::default());
        };
        let mut series = crate::metrics::series(&dep, window, buckets)
            .await
            .unwrap_or_default();
        // #47: the overview's "receiving" claim derives from the monitor
        // indices, never from the self-telemetry rate the points carry. One
        // bulk `_count` at this endpoint's existing 10s poll cadence — the
        // SSE stream stays free of per-frame REST calls (ADR-050 invariant 5
        // discipline, applied to a read).
        let monitors = crate::k8s::monitors_of(&dep).await;
        series.monitor_docs = if monitors.is_empty() {
            None
        } else {
            let pattern = monitors
                .iter()
                .map(|m| crate::recipes::recipe_pattern(m))
                .collect::<Vec<_>>()
                .join(",");
            Some(
                crate::recipes::doc_count_of(&dep, &pattern)
                    .await
                    .unwrap_or(0),
            )
        };
        Json(series)
    }

    // ───────────────────────── handlers: retention (ADR-062) ───────────

    /// The installation's default retention per purpose. Every signed-in
    /// account reads it: the create wizard shows it. Names no deployment.
    async fn retention_defaults() -> Result<Json<crate::retention::Defaults>, ApiError> {
        Ok(Json(
            crate::retention::get().await.map_err(ApiError::internal)?,
        ))
    }

    /// Change the default. Touches no deployment: new ones pick it up at
    /// create; existing ones move only through `apply_default_retention`.
    async fn save_retention_defaults(
        scope: Scope,
        Json(req): Json<crate::retention::Defaults>,
    ) -> Result<StatusCode, ApiError> {
        scope.require_admin()?;
        req.validate().map_err(ApiError::bad_request)?;
        crate::retention::set(&req)
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }

    /// The "apply default to existing deployments" outcome for a tiered
    /// deployment: skipped as `tiered`, before any other rule.
    pub fn retention_action_for(tiered: bool) -> Option<&'static str> {
        tiered.then_some("tiered")
    }

    /// "Reset to default" on a tiered deployment is refused: it would write a
    /// flat policy over the tiered one.
    pub fn reset_gate_for_tiers(tiered: bool) -> Result<(), String> {
        if tiered {
            return Err(
                "this deployment's lifecycle comes from its data tiers; it has \
                        no default to reset to"
                    .into(),
            );
        }
        Ok(())
    }

    /// The admin's explicit "apply the default to existing deployments".
    /// Sequential and reported per deployment. It moves only deployments that
    /// inherit the default: a value chosen for a deployment (`override`) and a
    /// policy the user customized inside OpenSearch are both skipped, with the
    /// CR left untouched.
    async fn apply_default_retention(
        scope: Scope,
    ) -> Result<Json<Vec<RetentionApplyResult>>, ApiError> {
        scope.require_admin()?;
        let defaults = crate::retention::get().await.map_err(ApiError::internal)?;
        let deps = crate::k8s::scoped_deployments(&scope)
            .await
            .map_err(ApiError::internal)?;
        let mut out = Vec::with_capacity(deps.len());
        for dep in deps {
            let mut row = RetentionApplyResult {
                name: dep.name().to_string(),
                namespace: dep.namespace().to_string(),
                outcome: String::new(),
                days: None,
                detail: String::new(),
                otel: Vec::new(),
            };
            let result = async {
                let cr = crate::k8s::retention_of(&dep).await?;
                let Some(days) = defaults.for_purpose(&cr.purpose) else {
                    return Ok::<_, anyhow::Error>(("search", None, Vec::new()));
                };
                // Skipped rows report what the deployment keeps, not the
                // default it did not get.
                let own = crate::retention::effective_days(&cr.purpose, cr.value.as_deref());
                let source = crate::retention::source_of(
                    &cr.purpose,
                    cr.value.as_deref(),
                    cr.source.as_deref(),
                    &defaults,
                );
                // A tiered deployment's lifecycle is its own (ADR-077
                // amendment 1): a flat default written over it would undo the
                // tiers. Skipped before anything else is asked.
                if let Some(skip) = retention_action_for(cr.tiers.is_some()) {
                    return Ok((skip, own, Vec::new()));
                }
                // Asked only when it matters: an override skips without a
                // write, whatever the deployment is doing.
                let settled = source == crate::retention::Source::Default
                    && crate::k8s::is_settled(&dep).await?;
                if let Some(skip) = crate::retention::apply_skip(source, settled) {
                    return Ok((skip, own, Vec::new()));
                }
                let outcome = crate::profiles::ensure_retention(
                    &dep,
                    crate::profiles::Lifecycle::Flat(days),
                    cr.stamp.as_deref(),
                    false,
                )
                .await?;
                // The stack's policies follow the same value, each skipped on
                // its own if someone customized it (ADR-062 §6).
                let otel = if cr.otel_stack {
                    crate::otel_stack::ensure_retention(
                        &dep,
                        days,
                        cr.otel_stamps.as_deref(),
                        false,
                    )
                    .await
                } else {
                    Vec::new()
                };
                let customized = |o: &crate::retention::RetentionOutcome| {
                    *o == crate::retention::RetentionOutcome::Customized
                };
                // The CR moves when any policy took the value; a deployment
                // whose every policy is customized keeps its own, untouched.
                let moved = !customized(&outcome)
                    || otel
                        .iter()
                        .any(|r| r.outcome.as_ref().is_ok_and(|o| !customized(o)));
                let otel = otel
                    .into_iter()
                    .map(|r| OtelRetention::applied(r, days))
                    .collect();
                if !moved {
                    return Ok((outcome.as_str(), own, otel));
                }
                crate::k8s::set_retention(
                    &dep,
                    Some((days, crate::retention::Source::Default)),
                    None,
                )
                .await?;
                Ok((outcome.as_str(), Some(days), otel))
            }
            .await;
            match result {
                Ok((outcome, days, otel)) => {
                    row.outcome = outcome.to_string();
                    row.days = days;
                    row.otel = otel;
                }
                Err(e) => {
                    row.outcome = "error".to_string();
                    row.detail = format!("{e:#}");
                }
            }
            out.push(row);
        }
        Ok(Json(out))
    }

    /// Where one deployment's retention stands, including whether the user
    /// customized the policy inside OpenSearch (a live read).
    async fn retention_status(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<RetentionStatus>, ApiError> {
        let dep = scope.require(&req.name).await?;
        Ok(Json(retention_status_of(&dep).await?))
    }

    async fn retention_status_of(
        dep: &crate::scope::Deployment,
    ) -> Result<RetentionStatus, ApiError> {
        let cr = crate::k8s::retention_of(dep)
            .await
            .map_err(ApiError::internal)?;
        let days = crate::retention::effective_days(&cr.purpose, cr.value.as_deref());
        let defaults = crate::retention::get().await.map_err(ApiError::internal)?;
        let default_days = defaults.for_purpose(&cr.purpose);
        let source = if days.is_some() {
            crate::retention::source_of(
                &cr.purpose,
                cr.value.as_deref(),
                cr.source.as_deref(),
                &defaults,
            )
            .as_str()
        } else {
            ""
        };
        let (state, detail) = if days.is_none() {
            ("none".to_string(), String::new())
        } else {
            match crate::profiles::retention_state(dep, cr.stamp.as_deref(), cr.tiers.is_some())
                .await
            {
                Ok(s) => (s.to_string(), String::new()),
                Err(e) => ("unreachable".to_string(), format!("{e:#}")),
            }
        };
        let otel = if cr.otel_stack {
            crate::otel_stack::retention_state(dep, cr.otel_stamps.as_deref())
                .await
                .into_iter()
                .map(|r| {
                    let (state, days, detail) = match r.outcome {
                        Ok((s, d)) => (s.to_string(), d, String::new()),
                        Err(e) => ("unreachable".to_string(), None, e),
                    };
                    OtelRetention {
                        policy_id: r.policy_id.to_string(),
                        state,
                        days,
                        detail,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(RetentionStatus {
            purpose: cr.purpose,
            days,
            // A tiered deployment has no default to reset to: its lifecycle
            // is its own (ADR-077 amendment 1).
            default_days: default_days.filter(|_| cr.tiers.is_none()),
            tiers: cr.tiers.as_deref().and_then(crate::tiers::Lifecycle::parse),
            source: source.to_string(),
            state,
            detail,
            otel,
        })
    }

    /// "Reset to default": overwrite the deployment's policy — customized or
    /// not — with the installation default for its purpose, and stamp both on
    /// the CR. The one path that replaces a user's edit, and only on request.
    async fn reset_retention(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<RetentionStatus>, ApiError> {
        let dep = scope.require(&req.name).await?;
        let cr = crate::k8s::retention_of(&dep)
            .await
            .map_err(ApiError::internal)?;
        reset_gate_for_tiers(cr.tiers.is_some()).map_err(ApiError::bad_request)?;
        let days = crate::retention::get()
            .await
            .map_err(ApiError::internal)?
            .for_purpose(&cr.purpose)
            .ok_or_else(|| {
                ApiError::bad_request("a search deployment has no retention to reset")
            })?;
        // #140: refuse up front while the deployment is still changing, as the
        // admin-password reset does (ADR-064). Otherwise OpenSearch refuses
        // the ISM write mid-roll and the refusal arrives a minute later as a
        // 500 of ours.
        retention_gate(
            crate::k8s::is_settled(&dep)
                .await
                .map_err(ApiError::internal)?,
        )?;
        crate::profiles::ensure_retention(
            &dep,
            crate::profiles::Lifecycle::Flat(days),
            cr.stamp.as_deref(),
            true,
        )
        .await
        .map_err(ApiError::internal)?;
        // The stack's policies too: "restore default" is the one path that
        // overwrites them when customized, as it does `velox-retention`.
        let otel = if cr.otel_stack {
            crate::otel_stack::ensure_retention(&dep, days, cr.otel_stamps.as_deref(), true).await
        } else {
            Vec::new()
        };
        // Restoring the default also turns an override back into inheriting,
        // so the next "apply default" moves this deployment again.
        crate::k8s::set_retention(&dep, Some((days, crate::retention::Source::Default)), None)
            .await
            .map_err(ApiError::internal)?;
        if let Some(e) = otel.iter().find_map(|r| {
            r.outcome
                .as_ref()
                .err()
                .map(|e| format!("ISM policy {}: {e}", r.policy_id))
        }) {
            return Err(ApiError::internal(e));
        }
        Ok(Json(retention_status_of(&dep).await?))
    }

    /// A retention write needs a settled deployment (ADR-050): 409 until then.
    fn retention_gate(settled: bool) -> Result<(), ApiError> {
        if settled {
            Ok(())
        } else {
            Err(ApiError::conflict(crate::retention::NOT_SETTLED))
        }
    }

    // ───────────────────────── handlers: access / security ─────────────

    /// Installation-wide dashboard-access configuration (ingress class, base
    /// domain, TLS Secret name). Admin-only: it is the operator's config, not a
    /// tenant's, and it names cluster-level objects.
    async fn get_access_settings(scope: Scope) -> Result<Json<AccessSettings>, ApiError> {
        scope.require_admin()?;
        let cfg = crate::access::get().await.map_err(ApiError::internal)?;
        let available_classes = crate::access::ingress_classes().await.unwrap_or_default();
        Ok(Json(AccessSettings {
            mode: cfg.mode,
            base_domain: cfg.base_domain,
            ingress_class: cfg.ingress_class,
            tls_secret: cfg.tls_secret,
            available_classes,
            default_base_domain: crate::access::default_base_domain()
                .await
                .unwrap_or_default(),
        }))
    }

    async fn save_access_settings(
        scope: Scope,
        Json(req): Json<AccessSettingsReq>,
    ) -> Result<StatusCode, ApiError> {
        scope.require_admin()?;
        // #139: the classes this screen reports as available are the ones it
        // accepts — a class the cluster lacks would fail every create later.
        // Checked first, so a refused save writes nothing (not even the TLS
        // Secret below).
        let wanted = crate::access::AccessConfig {
            mode: req.mode.clone(),
            ingress_class: req.ingress_class.clone(),
            ..Default::default()
        };
        if let Some(why) = crate::access::route_preflight(&wanted)
            .await
            .map_err(ApiError::internal)?
        {
            return Err(ApiError::bad_request(why));
        }
        // BYO TLS (issue #54): a pasted PEM pair becomes a kubernetes.io/tls
        // Secret the Ingresses reference. Cert and key only make sense together.
        let (tls_cert, tls_key) = (req.tls_cert.trim(), req.tls_key.trim());
        if tls_cert.is_empty() != tls_key.is_empty() {
            return Err(ApiError::bad_request(
                "TLS certificate and private key must be provided together",
            ));
        }
        let mut tls_secret = req.tls_secret.trim().to_string();
        if !tls_cert.is_empty() {
            if tls_secret.is_empty() {
                tls_secret = "veloxsearch-dashboards-tls".into();
            }
            // Malformed paste = client error; a failed Secret apply = ours.
            crate::k8s::validate_tls_pem(tls_cert, tls_key)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            let client = crate::k8s::client().await.map_err(ApiError::internal)?;
            crate::k8s::ensure_tls_secret(&client, &tls_secret, tls_cert, tls_key)
                .await
                .map_err(ApiError::internal)?;
        }
        let cfg = crate::access::AccessConfig {
            mode: req.mode,
            base_domain: req.base_domain,
            ingress_class: req.ingress_class,
            tls_secret,
        };
        crate::access::set(&cfg).await.map_err(ApiError::internal)?;
        // Switching to ingress mode must cover deployments that already exist —
        // their status URLs flip immediately, so the Ingress objects must too.
        crate::access::backfill_ingresses(&cfg, &scope)
            .await
            .map_err(ApiError::internal)?;
        Ok(StatusCode::OK)
    }

    /// The OpenSearch Dashboards login for a deployment — the single most
    /// sensitive read in the API, and the one the acceptance test aims at: a
    /// caller who does not own the deployment gets 404, never a credential.
    async fn dashboard_credentials(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<DashCreds>, ApiError> {
        let dep = scope.require(&req.name).await?;
        let (username, password) = crate::k8s::dashboard_credentials(&dep)
            .await
            .map_err(ApiError::internal)?;
        Ok(Json(DashCreds { username, password }))
    }

    /// Current auth provider of a deployment, with credentials redacted, plus
    /// the constraints the screen needs (ADR-045).
    async fn auth_provider(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<AuthProviderDto>, ApiError> {
        let dep = scope.require(&req.name).await?;
        let spec = crate::k8s::get_auth_provider(&dep)
            .await
            .map_err(ApiError::internal)?;
        let access = crate::access::get().await.map_err(ApiError::internal)?;
        let public_url =
            crate::auth_provider::public_url(dep.name(), &access.mode, &access.base_domain);

        // Redirect flows need a stable HTTPS origin — say so up front rather
        // than letting the user fill a form that cannot be saved.
        let redirect_ok = public_url.is_some();
        let mut kinds_available = vec!["internal", "ldap"];
        if redirect_ok {
            kinds_available.push("oidc");
            kinds_available.push("saml");
        }
        kinds_available.push("jwt");
        kinds_available.push("proxy");

        Ok(Json(AuthProviderDto {
            spec: crate::auth_provider::redacted(&spec),
            public_url,
            kinds_available,
            redirect_blocked_reason: (!redirect_ok).then(|| {
                "Single sign-on sends the browser back to this deployment, so it needs a public \
                 HTTPS address. Set a base domain under Settings → dashboard access first."
                    .to_string()
            }),
            builtin_roles: crate::auth_provider::BUILTIN_ROLES.to_vec(),
            break_glass_user: crate::k8s::ADMIN_USER.to_string(),
            secret_kept: crate::auth_provider::SECRET_KEPT,
        }))
    }

    /// Apply (or remove, with `kind: "internal"`) a deployment's auth provider.
    /// Rejections from the generator are user errors, not server faults.
    async fn save_auth_provider(
        scope: Scope,
        Json(req): Json<AuthProviderReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.name).await?;
        crate::k8s::set_auth_provider(&dep, req.spec)
            .await
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        Ok(StatusCode::OK)
    }

    /// Reachability probe for a provider the user is about to save. Never
    /// writes: a failed probe leaves the deployment exactly as it was.
    async fn test_auth_provider(
        scope: Scope,
        Json(req): Json<AuthProviderReq>,
    ) -> Result<Json<ProbeDto>, ApiError> {
        // Scoped even though it only probes: it resolves `SECRET_KEPT` against
        // the STORED credential, so an unscoped probe would be a read oracle
        // for another tenant's bind password.
        let dep = scope.require(&req.name).await?;
        let stored = crate::k8s::get_auth_provider(&dep)
            .await
            .unwrap_or_default();
        let spec = crate::auth_provider::merge_secrets(&req.spec, &stored);
        let r = crate::auth_probe::probe(&spec).await;
        Ok(Json(ProbeDto {
            ok: r.ok,
            checks: r.checks,
            error: r.error,
        }))
    }

    /// Reset a deployment's OpenSearch admin password (Security tab).
    /// Reset the cluster admin password to a generated one and hand it back.
    ///
    /// The only reset path the UI offers. There is no "choose your own": for a
    /// machine account a typed password is weaker in practice than a generated
    /// one, and having a single path means the strength rules cannot be
    /// bypassed by a client that skips the form.
    async fn reset_admin_password_random(
        scope: Scope,
        Json(req): Json<NameReq>,
    ) -> Result<Json<DashCreds>, ApiError> {
        let dep = scope.require(&req.name).await?;
        let password = crate::k8s::reset_admin_password_random(&dep)
            .await
            .map_err(reset_error)?;
        let (username, _) = crate::k8s::admin_creds(&dep).await;
        Ok(Json(DashCreds { username, password }))
    }

    async fn reset_admin_password(
        scope: Scope,
        Json(req): Json<ResetPasswordReq>,
    ) -> Result<StatusCode, ApiError> {
        let dep = scope.require(&req.name).await?;
        crate::k8s::reset_admin_password(&dep, &req.new_password)
            .await
            .map_err(reset_error)?;
        Ok(StatusCode::OK)
    }

    /// #115: a reset refused before anything was written is a 409 — the
    /// deployment is busy, and the SPA shows its own wording for it. Every
    /// other failure is a 500 whose message states whether the password
    /// changed (`admin_reset::ResetError`).
    fn reset_error(e: anyhow::Error) -> ApiError {
        match e.downcast_ref::<crate::admin_reset::ResetError>() {
            Some(crate::admin_reset::ResetError::Refused(_)) => ApiError::conflict(e.to_string()),
            _ => ApiError::internal(e),
        }
    }

    // ───────────────────────── SSE status stream (ADR-005) ─────────────

    /// Streams the full deployment-status snapshot every 3s as SSE. The browser
    /// holds one EventSource instead of hammering the list endpoint; the backend
    /// keeps polling K8s (detection is fundamentally poll, see ADR-005). Sits
    /// behind the auth middleware like every other `/api` route.
    pub fn sse_events(
        scope: Scope,
    ) -> impl std::future::Future<
        Output = axum::response::sse::Sse<
            impl futures::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
        >,
    > + Send {
        use axum::response::sse::{Event, KeepAlive, Sse};
        async move {
            // The scope is captured ONCE, from the cookie that opened the
            // stream, and every tick re-lists through it — a long-lived stream
            // is scoped exactly like a one-shot read.
            let stream = futures::stream::unfold((0u64, scope), |(i, scope)| async move {
                if i > 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                }
                let ev = match crate::k8s::list_deployments(&scope).await {
                    Ok(v) => {
                        let dtos: Vec<ClusterStatus> = v.into_iter().map(to_dto).collect();
                        Event::default()
                            .data(serde_json::to_string(&dtos).unwrap_or_else(|_| "[]".into()))
                    }
                    // Comment frames are ignored by EventSource — keeps the pipe
                    // warm through transient K8s errors instead of killing it.
                    Err(e) => Event::default().comment(e.to_string()),
                };
                Some((Ok::<_, std::convert::Infallible>(ev), (i + 1, scope)))
            });
            Sse::new(stream).keep_alive(KeepAlive::default())
        }
    }

    // ───────────────────────── router ──────────────────────────────────

    /// The ownership rule a route carries. There is no default and no
    /// "unreviewed" variant: [`ROUTES`] must name every mounted path, and
    /// [`p`] refuses to mount one that is missing — so adding a route without
    /// deciding how it is scoped panics at startup and reddens the tests,
    /// instead of shipping a quiet hole (#80's whole point).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Policy {
        /// Reachable with no session at all (the auth guard allowlists it).
        Public,
        /// Needs a session; touches nothing that belongs to a tenant.
        Authenticated,
        /// Installation-level. Tenants get the 404 of `Scope::require_admin`.
        AdminOnly,
        /// Names or lists deployment state. Every access goes through
        /// `Scope::resolve`/`require`, i.e. the caller's namespace + owner
        /// label; unowned reads as not-found.
        TenantScoped,
    }

    /// One row per `/api` route: the audit table for the M3 security review
    /// (#87/#100). `note` says WHY, so a reviewer can check the decision rather
    /// than just the mechanism.
    pub struct RoutePolicy {
        pub path: &'static str,
        pub policy: Policy,
        pub note: &'static str,
    }

    use Policy::{AdminOnly, Authenticated, Public, TenantScoped};

    pub const ROUTES: &[RoutePolicy] = &[
        // -- auth / account ------------------------------------------------
        RoutePolicy { path: "/auth_state", policy: Public, note: "the SPA's pre-login probe: first-run state + whether THIS cookie is valid. Returns the caller's own identity and nothing else." },
        RoutePolicy { path: "/login", policy: Public, note: "credential exchange; mints the session the whole scope layer reads." },
        RoutePolicy { path: "/logout", policy: Authenticated, note: "behind the auth guard like every other /api route; clears the caller's OWN cookie and touches nothing else." },
        RoutePolicy { path: "/setup_admin", policy: Public, note: "pre-session by necessity, but reachable ONLY in first-run mode (auth::is_setup) and refused once an admin exists (auth::complete_setup)." },
        RoutePolicy { path: "/signup", policy: Public, note: "#79 self-serve; 404 unless VELOX_MULTITENANT_AUTH. Enumeration-safe by design." },
        RoutePolicy { path: "/verify_email", policy: Public, note: "#79; single-use token IS the authorization." },
        RoutePolicy { path: "/request_password_reset", policy: Public, note: "#79; answers 202 whether or not the account exists." },
        RoutePolicy { path: "/reset_password", policy: Public, note: "#79; single-use token IS the authorization." },
        // -- installation-level --------------------------------------------
        RoutePolicy { path: "/build_info", policy: AdminOnly, note: "version + commit, this Pod's image digest and the operator image (#55) — install-level facts a tenant has no use for." },
        RoutePolicy { path: "/bootstrap_status", policy: AdminOnly, note: "operator/cert-manager/Longhorn state of the HOST cluster." },
        RoutePolicy { path: "/bootstrap_ensure", policy: AdminOnly, note: "installs cluster-wide components; never a tenant action." },
        RoutePolicy { path: "/operator_upgrade_status", policy: AdminOnly, note: "the operator-upgrade impact report (#176): every deployment across tenants, CRDs, the grant — install-level." },
        RoutePolicy { path: "/operator_upgrade", policy: AdminOnly, note: "replaces the cluster-wide operator behind a one-time admin grant (#176, ADR-066); never a tenant action." },
        RoutePolicy { path: "/storage_status", policy: AdminOnly, note: "host StorageClass classification (ADR-043)." },
        RoutePolicy { path: "/discover", policy: AdminOnly, note: "enumerates workloads across host namespaces — a window onto other tenants." },
        RoutePolicy { path: "/cluster_capacity", policy: AdminOnly, note: "host node CPU/mem/disk; aggregate info about everyone's footprint. A tenant's headroom is its quota (#84)." },
        RoutePolicy { path: "/access_settings", policy: AdminOnly, note: "installation ingress class / base domain / TLS Secret name." },
        RoutePolicy { path: "/save_access_settings", policy: AdminOnly, note: "writes that config and backfills Ingresses; admin-scoped backfill." },
        RoutePolicy { path: "/save_retention_defaults", policy: AdminOnly, note: "the installation's default retention per purpose (ADR-062); touches no deployment." },
        RoutePolicy { path: "/apply_default_retention", policy: AdminOnly, note: "rewrites the retention policy of EVERY deployment not customized by its user — cross-tenant by nature (ADR-062)." },
        // -- deployment surface --------------------------------------------
        RoutePolicy { path: "/list_deployments", policy: TenantScoped, note: "namespace + owner-label filtered (k8s::list_clusters)." },
        RoutePolicy { path: "/get_deployment", policy: TenantScoped, note: "unowned answers null, identically to nonexistent." },
        RoutePolicy { path: "/delete_cluster", policy: TenantScoped, note: "resolve-before-mutate; unowned/unknown → 404." },
        RoutePolicy { path: "/restart_cluster", policy: TenantScoped, note: "stamps a rolling restart on an existing CR; resolve-before-mutate, unowned/unknown → 404." },
        RoutePolicy { path: "/create_cluster", policy: TenantScoped, note: "claims a name INTO the caller's namespace with the caller's owner label." },
        RoutePolicy { path: "/save_cluster", policy: TenantScoped, note: "edits an existing CR — must resolve first, or a save is a cross-tenant create." },
        RoutePolicy { path: "/retry_provisioning", policy: TenantScoped, note: "re-runs the deferred profile + monitors on an existing CR (ADR-052) — writes into a deployment, so it resolves first." },
        RoutePolicy { path: "/apply_recipe", policy: TenantScoped, note: "writes pipelines/dashboards INTO the deployment's OpenSearch." },
        RoutePolicy { path: "/disable_recipe", policy: TenantScoped, note: "removes them; same write surface." },
        RoutePolicy { path: "/monitoring_status", policy: TenantScoped, note: "doc counts are data about the deployment's contents." },
        RoutePolicy { path: "/catalog", policy: TenantScoped, note: "package list is installation-wide; the installed overlay is per deployment, and an unowned name reads as no-deployment." },
        RoutePolicy { path: "/catalog_install", policy: TenantScoped, note: "applies a package to a deployment; resolve-before-mutate." },
        RoutePolicy { path: "/catalog_uninstall", policy: TenantScoped, note: "removes the cluster collector and, when no policy still uses the integration, DELETES the package's teardown set from the deployment's OpenSearch; resolve-before-mutate, same surface as catalog_install." },
        RoutePolicy { path: "/add_integration", policy: TenantScoped, note: "the one onboarding (ADR-073): adds an integration with its inputs to the cluster collector or to one of the deployment's Mesh policies; resolve-before-mutate on both." },
        RoutePolicy { path: "/remove_integration", policy: TenantScoped, note: "takes an integration off one target; the backend half goes only when no other target of the deployment uses it." },
        RoutePolicy { path: "/mesh_create_policy", policy: TenantScoped, note: "creates an empty policy on the deployment (ADR-073); resolve-before-mutate." },
        RoutePolicy { path: "/catalog_v2", policy: TenantScoped, note: "Spec 2.0 package index (ADR-074): installation-wide; the policies-using overlay is per deployment, and an unowned name reads as no-deployment." },
        RoutePolicy { path: "/package_v2", policy: TenantScoped, note: "one Spec 2.0 package's streams/fields/plugins, read off the VERIFIED package; installation-wide metadata like /catalog_v2, no deployment named, no write." },
        RoutePolicy { path: "/integration_artifacts", policy: TenantScoped, note: "what a package brings (pipeline/template/index patterns/dashboards), read off the VERIFIED package; installation-wide metadata like /catalog, no deployment named, no write." },
        RoutePolicy { path: "/mesh_install", policy: AdminOnly, note: "installs or reapplies the Velox Mesh in its own namespace — its database, Secret and workload (ADR-072 amendment 5); one Mesh per installation, never a tenant action." },
        RoutePolicy { path: "/mesh_uninstall", policy: AdminOnly, note: "removes the Velox Mesh installed here — workload and routes, and with `purge` its database, role and Secret (ADR-072 amendment 5)." },
        RoutePolicy { path: "/mesh_forget_agent", policy: TenantScoped, note: "removes one of the deployment's agents from its fleet — row and credential; resolve-before-mutate." },
        RoutePolicy { path: "/mesh_status", policy: TenantScoped, note: "whether a Velox Mesh is configured for this installation and reachable (ADR-068) — the two facts a tenant needs to see its deployment's Mesh tab; the URL and the probe error are stripped for a tenant (ADR-072 §7)." },
        RoutePolicy { path: "/mesh_overview", policy: TenantScoped, note: "the DEPLOYMENT's fleet (ADR-072): onboarding step, its policies, its agents' derived status, rollout per policy. Resolve-before-read; the Mesh partitions on the pair the resolved Deployment carries." },
        RoutePolicy { path: "/mesh_save_policy", policy: TenantScoped, note: "compiles a policy against VERIFIED packages and stores it as a new revision; the destination deployment is resolve-before-mutate, because a policy writes that deployment's data path." },
        RoutePolicy { path: "/mesh_enrollment_token", policy: TenantScoped, note: "mints a token that enrols a HOST into one of the deployment's policies; the Mesh refuses a policy of another deployment (ADR-072 §3)." },
        RoutePolicy { path: "/mesh_assign_policy", policy: TenantScoped, note: "moves one of the deployment's hosts between its policies; another deployment's policy is refused — re-enrol instead (ADR-072 §3)." },
        RoutePolicy { path: "/mesh_delete_policy", policy: TenantScoped, note: "deletes one of the deployment's policies; the Mesh refuses while a live agent runs it (every agent runs a policy, ADR-072 amendment 2); resolve-before-mutate." },
        RoutePolicy { path: "/mesh_unenrol", policy: TenantScoped, note: "unenrols one of the deployment's hosts; the agent is refused on its next check-in." },
        RoutePolicy { path: "/mesh_policy", policy: TenantScoped, note: "the current document of one of the deployment's policies (its activations and their inputs, ADR-073); resolve-before-read." },
        RoutePolicy { path: "/mesh_settings", policy: TenantScoped, note: "the deployment's Mesh settings — its named OpenSearch and Mesh endpoints — off its CR (ADR-072 §5, amendment 2)." },
        RoutePolicy { path: "/mesh_save_settings", policy: TenantScoped, note: "writes them — a merge patch on the CR's metadata; resolve-before-mutate; an endpoint a policy still names cannot be removed (400)." },
        RoutePolicy { path: "/mesh_endpoints_status", policy: TenantScoped, note: "probes the deployment's configured Mesh endpoints (GET /healthz, coarse result, body never returned): the settings screen's daemon list." },
        RoutePolicy { path: "/mesh_policy_endpoints", policy: TenantScoped, note: "rebinds one of the deployment's policies to other configured endpoints — a new revision (ADR-072 amendment 2); resolve-before-mutate." },
        RoutePolicy { path: "/node_stats", policy: TenantScoped, note: "live cluster stats; unowned degrades to the empty snapshot." },
        RoutePolicy { path: "/metrics_series", policy: TenantScoped, note: "historical series out of the deployment's own index." },
        RoutePolicy { path: "/dashboard_credentials", policy: TenantScoped, note: "THE credential read — unowned is 404, never a password." },
        RoutePolicy { path: "/reset_admin_password", policy: TenantScoped, note: "rewrites the deployment's admin Secret." },
        RoutePolicy { path: "/auth_provider", policy: TenantScoped, note: "reads the deployment's IdP config (redacted, but still its shape)." },
        RoutePolicy { path: "/save_auth_provider", policy: TenantScoped, note: "replaces the deployment's security configuration." },
        RoutePolicy { path: "/test_auth_provider", policy: TenantScoped, note: "probes with STORED credentials when the form echoes SECRET_KEPT — an unscoped probe would be a read oracle." },
        RoutePolicy { path: "/events", policy: TenantScoped, note: "SSE re-lists through the scope captured when the stream opened." },
        RoutePolicy { path: "/upgrade_options", policy: TenantScoped, note: "reads the deployment's running version + upgrade state off its CR (ADR-048)." },
        RoutePolicy { path: "/upgrade_cluster", policy: TenantScoped, note: "patches spec.general.version — an irreversible write; resolve-before-mutate." },
        RoutePolicy { path: "/snapshot_config", policy: TenantScoped, note: "the deployment's backup target: bucket, endpoint, schedule (ADR-049)." },
        RoutePolicy { path: "/plan_snapshot_config", policy: TenantScoped, note: "dry run over the STORED config — unscoped it would leak whether a bucket is set." },
        RoutePolicy { path: "/save_snapshot_config", policy: TenantScoped, note: "writes the repository slice, its Secret and the policy CR; resolve-before-mutate." },
        RoutePolicy { path: "/verify_snapshot_repo", policy: TenantScoped, note: "makes the deployment's nodes reach the bucket with its stored credentials." },
        RoutePolicy { path: "/cluster_profile", policy: TenantScoped, note: "ADR-060 read-only capacity export. Takes no deployment name: its only list is k8s::scoped_deployments(&scope). Installation sections (kubernetes/nodes/storage/fit) only for the admin; a tenant gets its own deployments plus its quota row as headroom." },
        RoutePolicy { path: "/retention_status", policy: TenantScoped, note: "reads the deployment's retention off its CR and its ISM policy out of its OpenSearch (ADR-062)." },
        RoutePolicy { path: "/reset_retention", policy: TenantScoped, note: "overwrites the deployment's ISM retention policy; resolve-before-mutate (ADR-062)." },
        RoutePolicy { path: "/deployment_activity_log", policy: TenantScoped, note: "Events, pod state and componentsStatus OF that deployment (ADR-050)." },
        // -- OTel observability stack (ADR-053) ---------------------------
        RoutePolicy { path: "/otel_stack_info", policy: Authenticated, note: "static component/image/resource-cost table out of the binary (otel_stack::resource_cost) — names no deployment and reads no cluster." },
        RoutePolicy { path: "/install_otel_stack", policy: TenantScoped, note: "creates the stack's 17 objects in the deployment's namespace and writes its OpenSearch; resolve-before-mutate." },
        RoutePolicy { path: "/uninstall_otel_stack", policy: TenantScoped, note: "deletes those objects and optionally the indices — the destructive half of the same surface." },
        RoutePolicy { path: "/otel_stack_status", policy: TenantScoped, note: "per-component readiness of THAT deployment's stack; unowned degrades to the empty state, never a 5xx." },
        RoutePolicy { path: "/otel_stack_credentials", policy: TenantScoped, note: "THE telemetry credential read — unowned is 404, never a password. Same rule as /dashboard_credentials." },
        RoutePolicy { path: "/reset_otel_credentials", policy: TenantScoped, note: "rotates that credential and rolls the pods holding it; a write to the deployment." },
        RoutePolicy { path: "/set_next_ui", policy: TenantScoped, note: "flips workspaces on the deployment's Dashboards and moves where its saved objects are scoped; a write to that deployment, so resolve-before-mutate." },
        // -- public per-deployment routes (ADR-053) ------------------------
        RoutePolicy { path: "/set_ip_allow_list", policy: TenantScoped, note: "writes the deployment's own network allow-list — a security control, so an unowned name must 404 rather than widen someone else's exposure." },
        RoutePolicy { path: "/reset_admin_password_random", policy: TenantScoped, note: "rewrites the deployment's admin Secret with a generated value; same surface as /reset_admin_password." },
        // -- stateless helpers ---------------------------------------------
        RoutePolicy { path: "/sizing_presets", policy: Authenticated, note: "static preset table (k8s::sizing) — no cluster read." },
        RoutePolicy { path: "/tier_defaults", policy: Authenticated, note: "static tier rules (tiers::defaults) — no cluster read." },
        RoutePolicy { path: "/custom_sizing", policy: Authenticated, note: "pure arithmetic on the submitted numbers." },
        RoutePolicy { path: "/retention_defaults", policy: Authenticated, note: "the installation's default retention days per purpose, shown by the create wizard — no deployment, no secret (ADR-062)." },
        RoutePolicy { path: "/available_versions", policy: Authenticated, note: "the pinned catalog + the hourly upstream check — installation-wide data, no cluster read (ADR-048 rev. 2)." },
    ];

    /// Mount-time gate: a path with no [`ROUTES`] entry cannot be mounted.
    ///
    /// A panic here is deliberate. `routes()` runs at process start and in
    /// every test that builds the router, so "someone added a route and forgot
    /// to decide its scoping" is a crash on the first boot, not a finding in
    /// the next security review.
    fn p(path: &'static str) -> &'static str {
        assert!(
            ROUTES.iter().any(|r| r.path == path),
            "route {path} has no entry in api::ROUTES — declare its ownership \
             policy before mounting it (#80)",
        );
        path
    }

    /// All JSON endpoints, to be mounted under `/api` by `main`.
    pub fn routes() -> Router {
        Router::new()
            .route(p("/auth_state"), get(auth_state))
            .route(p("/login"), post(login))
            .route(p("/logout"), post(logout))
            .route(p("/setup_admin"), post(setup_admin))
            // -- tenant auth routes (#79)
            .route(p("/signup"), post(signup))
            .route(p("/verify_email"), post(verify_email))
            .route(p("/request_password_reset"), post(request_password_reset))
            .route(p("/reset_password"), post(reset_password))
            // -- end tenant auth routes (#79)
            .route(p("/build_info"), get(build_info))
            .route(p("/bootstrap_status"), get(bootstrap_status))
            .route(p("/bootstrap_ensure"), post(bootstrap_ensure))
            .route(p("/operator_upgrade_status"), get(operator_upgrade_status))
            .route(p("/operator_upgrade"), post(operator_upgrade))
            .route(p("/storage_status"), get(storage_status))
            .route(p("/discover"), get(discover))
            .route(p("/list_deployments"), get(list_deployments))
            .route(p("/cluster_capacity"), get(cluster_capacity))
            .route(p("/get_deployment"), post(get_deployment))
            .route(p("/delete_cluster"), post(delete_cluster))
            .route(p("/restart_cluster"), post(restart_cluster))
            .route(p("/create_cluster"), post(create_cluster))
            .route(p("/save_cluster"), post(save_cluster))
            .route(p("/retry_provisioning"), post(retry_provisioning))
            // -- version upgrade (ADR-048, #109)
            .route(p("/available_versions"), get(available_versions))
            .route(p("/upgrade_options"), post(upgrade_options))
            .route(p("/upgrade_cluster"), post(upgrade_cluster))
            .route(p("/sizing_presets"), get(sizing_presets))
            .route(p("/tier_defaults"), get(tier_defaults))
            .route(p("/custom_sizing"), post(custom_sizing))
            .route(p("/apply_recipe"), post(apply_recipe))
            .route(p("/disable_recipe"), post(disable_recipe))
            .route(p("/monitoring_status"), post(monitoring_status))
            // -- catalog routes (#75)
            .route(p("/catalog"), post(catalog))
            .route(p("/catalog_install"), post(catalog_install))
            // -- integrations tab support (#76)
            .route(p("/catalog_uninstall"), post(catalog_uninstall))
            .route(p("/add_integration"), post(add_integration))
            .route(p("/remove_integration"), post(remove_integration))
            .route(p("/mesh_create_policy"), post(mesh_create_policy))
            .route(p("/integration_artifacts"), post(integration_artifacts))
            .route(p("/catalog_v2"), post(catalog_v2))
            .route(p("/package_v2"), post(package_v2))
            .route(p("/mesh_status"), get(mesh_status))
            .route(p("/mesh_install"), post(mesh_install))
            .route(p("/mesh_uninstall"), post(mesh_uninstall))
            .route(p("/mesh_forget_agent"), post(mesh_forget_agent))
            .route(p("/mesh_overview"), post(mesh_overview))
            .route(p("/mesh_save_policy"), post(mesh_save_policy))
            .route(p("/mesh_enrollment_token"), post(mesh_enrollment_token))
            .route(p("/mesh_assign_policy"), post(mesh_assign_policy))
            .route(p("/mesh_unenrol"), post(mesh_unenrol))
            .route(p("/mesh_delete_policy"), post(mesh_delete_policy))
            .route(p("/mesh_policy"), post(mesh_policy))
            .route(p("/mesh_settings"), post(mesh_settings))
            .route(p("/mesh_save_settings"), post(mesh_save_settings))
            .route(p("/mesh_endpoints_status"), post(mesh_endpoints_status))
            .route(p("/mesh_policy_endpoints"), post(mesh_policy_endpoints))
            .route(p("/node_stats"), post(node_stats))
            .route(p("/metrics_series"), post(metrics_series))
            .route(p("/access_settings"), get(get_access_settings))
            .route(p("/save_access_settings"), post(save_access_settings))
            // -- default retention (ADR-062)
            .route(p("/retention_defaults"), get(retention_defaults))
            .route(p("/save_retention_defaults"), post(save_retention_defaults))
            .route(p("/apply_default_retention"), post(apply_default_retention))
            .route(p("/retention_status"), post(retention_status))
            .route(p("/reset_retention"), post(reset_retention))
            .route(p("/dashboard_credentials"), post(dashboard_credentials))
            .route(p("/reset_admin_password"), post(reset_admin_password))
            .route(p("/auth_provider"), post(auth_provider))
            .route(p("/save_auth_provider"), post(save_auth_provider))
            .route(p("/test_auth_provider"), post(test_auth_provider))
            // -- snapshot repository + policy (ADR-049, #52)
            .route(p("/snapshot_config"), post(snapshot_config))
            .route(p("/plan_snapshot_config"), post(plan_snapshot_config))
            .route(p("/save_snapshot_config"), post(save_snapshot_config))
            .route(p("/verify_snapshot_repo"), post(verify_snapshot_repo))
            // -- cluster profile export (ADR-060)
            .route(p("/cluster_profile"), get(cluster_profile))
            // -- deployment activity (ADR-050)
            .route(p("/deployment_activity_log"), post(deployment_activity_log))
            // -- OTel observability stack (ADR-053)
            .route(p("/otel_stack_info"), get(otel_stack_info))
            .route(p("/install_otel_stack"), post(install_otel_stack))
            .route(p("/uninstall_otel_stack"), post(uninstall_otel_stack))
            .route(p("/otel_stack_status"), post(otel_stack_status))
            .route(p("/otel_stack_credentials"), post(otel_stack_credentials))
            .route(p("/reset_otel_credentials"), post(reset_otel_credentials))
            // -- next-generation Dashboards UI, a per-deployment opt-in (ADR-053 rev. 9-10)
            .route(p("/set_next_ui"), post(set_next_ui))
            // -- public per-deployment routes (ADR-053)
            .route(p("/set_ip_allow_list"), post(set_ip_allow_list))
            .route(
                p("/reset_admin_password_random"),
                post(reset_admin_password_random),
            )
            .route(p("/events"), get(sse_events))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The mount-time gate (`p`) only fires when the router is built: build
        /// it, so a route mounted without a [`ROUTES`] entry fails here and not
        /// on the first boot of a release (#176 shipped one to the fabric).
        #[test]
        fn every_mounted_route_is_declared() {
            let _ = routes();
        }

        fn tier_req(nodes: u32, memory: &str, disk: &str) -> TierReq {
            TierReq {
                nodes,
                memory: memory.into(),
                disk: disk.into(),
                cpu: None,
            }
        }

        /// Hot 3 × 2Gi/32Gi for 3 days, plus the tiers and days given.
        fn req(
            warm: Option<TierReq>,
            cold: Option<TierReq>,
            warm_days: bool,
            cold_days: bool,
        ) -> TiersReq {
            TiersReq {
                hot: tier_req(3, "2Gi", "32Gi"),
                warm,
                cold,
                days: crate::tiers::Lifecycle {
                    hot: 3,
                    warm: warm_days.then_some(7),
                    cold: cold_days.then_some(14),
                },
            }
        }

        fn tiers_req() -> TiersReq {
            req(
                Some(tier_req(2, "2Gi", "256Gi")),
                Some(tier_req(2, "2Gi", "1024Gi")),
                true,
                true,
            )
        }

        #[test]
        fn tiers_may_be_hot_and_cold() {
            let (set, days) = parse_tiers(
                "observability",
                req(None, Some(tier_req(2, "2Gi", "1024Gi")), false, true),
                1,
            )
            .unwrap();
            assert!(set.warm.is_none());
            assert_eq!(set.cold.unwrap().nodes, 2);
            assert_eq!(days.cold, Some(14));
            assert_eq!(days.warm, None);
        }

        #[test]
        fn zones_are_bounded_by_the_servers_and_admin_only() {
            assert_eq!(zones_check(None, 1, true), Ok(1));
            assert_eq!(zones_check(Some(3), 3, true), Ok(3));
            assert!(zones_check(Some(3), 2, true)
                .unwrap_err()
                .contains("2 servers"));
            assert!(zones_check(Some(4), 5, true)
                .unwrap_err()
                .contains("at most 3"));
            assert!(zones_check(Some(0), 3, true).is_err());
            assert!(zones_check(Some(2), 3, false)
                .unwrap_err()
                .contains("administrator"));
            assert_eq!(zones_check(Some(1), 3, false), Ok(1));
        }

        /// ADR-077 amendment 4: each dedicated pool field checked, every
        /// message naming the pool; `null` removes, on a save only.
        #[test]
        fn parse_dedicated_checks_each_field() {
            use crate::topology::{PoolKind, TierSize};
            use std::collections::BTreeMap;
            let req = |nodes: u32, memory: &str, disk: &str| {
                Some(DedicatedReq {
                    nodes,
                    memory: memory.into(),
                    disk: disk.into(),
                })
            };
            let one = |k: &str, v: Option<DedicatedReq>| Some(BTreeMap::from([(k.to_string(), v)]));
            assert_eq!(
                parse_dedicated(one("ml", req(1, "4Gi", "20Gi")), true).unwrap(),
                BTreeMap::from([(
                    PoolKind::Ml,
                    Some(TierSize {
                        nodes: 1,
                        memory: "4Gi".into(),
                        disk: "20Gi".into(),
                        cpu: None
                    })
                )])
            );
            let err = |k: &str, v: Option<DedicatedReq>, create: bool| {
                parse_dedicated(one(k, v), create).unwrap_err()
            };
            assert!(err("ml", req(0, "4Gi", "20Gi"), true).starts_with("machine learning:"));
            assert!(err("coord", req(11, "4Gi", "10Gi"), true).starts_with("coordinating:"));
            assert!(err("ml", req(1, "512Mi", "20Gi"), true).starts_with("machine learning:"));
            assert!(err("ml", req(1, "4Gi", "1Gi"), true).starts_with("machine learning:"));
            assert!(err("ml", req(1, "4Gi", "lots"), true).starts_with("machine learning:"));
            assert!(err("warm", req(1, "4Gi", "20Gi"), true).contains("warm"));
            assert!(err("ml", None, true).starts_with("machine learning:"));
            assert_eq!(
                parse_dedicated(one("ml", None), false).unwrap(),
                BTreeMap::from([(PoolKind::Ml, None)])
            );
            assert!(parse_dedicated(None, true).unwrap().is_empty());
        }

        #[test]
        fn parse_dashboards_bounds() {
            let r = |m: Option<&str>, n: Option<u32>| {
                parse_dashboards(Some(DashboardsReq {
                    memory: m.map(String::from),
                    replicas: n,
                }))
            };
            assert!(r(Some("256Mi"), None).is_err());
            assert!(r(Some("lots"), None).is_err());
            assert!(r(None, Some(0)).is_err());
            assert!(r(None, Some(4)).is_err());
            assert_eq!(
                r(Some("2Gi"), Some(2)).unwrap(),
                (Some("2Gi".to_string()), Some(2))
            );
            assert_eq!(parse_dashboards(None).unwrap(), (None, None));
        }

        /// A pool edit the deployment cannot take is the caller's to change.
        #[test]
        fn a_pool_edit_refusal_is_a_400() {
            let e = apply_error(
                anyhow::Error::new(crate::topology::PoolEditError(
                    "the deployment has no \"ml\" pool to remove".into(),
                ))
                .context("applying"),
            );
            assert_eq!(e.status, StatusCode::BAD_REQUEST);
            assert!(e.message.contains("\"ml\""), "{}", e.message);
        }

        /// A create or save whose pods do not fit is the caller's to change:
        /// a 400 with the fit's text, not a 500 (ADR-077 amendment 3).
        #[test]
        fn a_fit_refusal_is_a_400() {
            let fit = crate::capacity::FitError {
                pool: "warm".into(),
                pods: 2,
                cpu_millis: 4000,
                mem_bytes: 1 << 30,
                max_cpu_millis: 3000,
                max_mem_bytes: 1 << 30,
                spread: false,
            };
            let e = apply_error(anyhow::Error::new(fit).context("applying"));
            assert_eq!(e.status, StatusCode::BAD_REQUEST);
            assert!(
                e.message.starts_with("warm: not enough free CPU"),
                "{}",
                e.message
            );
            let other = apply_error(anyhow::anyhow!("boom"));
            assert_eq!(other.status, StatusCode::INTERNAL_SERVER_ERROR);
        }

        #[test]
        fn cluster_req_reads_a_cpu_map() {
            let base = serde_json::json!({
                "name": "x", "size": "small", "purpose": "observability",
                "nodes": "", "memory": "", "disk": "", "config": "",
            });
            let mut with = base.clone();
            with["cpu"] = serde_json::json!({ "nodes": "2" });
            let req: ClusterReq = serde_json::from_value(with).unwrap();
            assert_eq!(req.cpu.unwrap()["nodes"], "2");
            let req: ClusterReq = serde_json::from_value(base).unwrap();
            assert!(req.cpu.is_none());
        }

        /// A tenant, a zero or more than 3 is refused before the servers are
        /// counted: only an admin asking for 2 or 3 zones costs a cluster call.
        #[test]
        fn zones_are_refused_before_the_servers_are_counted() {
            assert!(zones_need_servers(Some(2), false)
                .unwrap_err()
                .contains("administrator"));
            assert!(zones_need_servers(Some(4), true)
                .unwrap_err()
                .contains("at most 3"));
            assert!(zones_need_servers(Some(0), true).is_err());
            assert_eq!(zones_need_servers(None, false), Ok(false));
            assert_eq!(zones_need_servers(Some(1), false), Ok(false));
            assert_eq!(zones_need_servers(Some(3), true), Ok(true));
        }

        /// Tier nodes are per zone: the totals are what the minimums check.
        #[test]
        fn tier_nodes_are_per_zone() {
            let one_per_zone = || TiersReq {
                hot: tier_req(1, "2Gi", "32Gi"),
                warm: None,
                cold: Some(tier_req(1, "2Gi", "1024Gi")),
                days: crate::tiers::Lifecycle {
                    hot: 3,
                    warm: None,
                    cold: Some(14),
                },
            };
            // hot 1 per zone × 3 = 3, cold 1 × 3 = 3
            let (set, _) = parse_tiers("observability", one_per_zone(), 3).unwrap();
            assert_eq!(set.hot.nodes, 3);
            assert_eq!(set.cold.unwrap().nodes, 3);
            // one zone: 1 hot < 3, 1 cold < 2
            assert!(parse_tiers("observability", one_per_zone(), 1).is_err());
        }

        #[test]
        fn days_must_match_the_tiers_present() {
            let cold = || Some(tier_req(2, "2Gi", "1024Gi"));
            // warm days without a warm tier
            let e = parse_tiers("observability", req(None, cold(), true, true), 1).unwrap_err();
            assert!(e.contains("warm"), "{e}");
            assert!(e.contains("not added"), "{e}");
            // a cold tier without cold days
            let e = parse_tiers("observability", req(None, cold(), false, false), 1).unwrap_err();
            assert!(e.contains("cold tier: added without its days"), "{e}");
            // hot alone
            let e = parse_tiers("observability", req(None, None, false, false), 1).unwrap_err();
            assert!(e.contains("warm or cold"), "{e}");
        }

        #[test]
        fn a_hot_only_create_needs_three_nodes() {
            assert!(hot_only_nodes_check(Some(2))
                .unwrap_err()
                .contains("at least 3"));
            assert!(hot_only_nodes_check(Some(3)).is_ok());
            assert!(hot_only_nodes_check(Some(6)).is_ok());
            assert!(hot_only_nodes_check(None).is_ok()); // "" = the 3-node default
        }

        #[test]
        fn tiers_are_refused_for_search() {
            let e = parse_tiers("search", tiers_req(), 1).unwrap_err();
            assert!(e.contains("search"), "{e}");
            assert!(parse_tiers("security", tiers_req(), 1).is_ok());
        }

        #[test]
        fn a_tier_below_its_minimum_nodes_is_refused() {
            let mut r = tiers_req();
            r.warm.as_mut().unwrap().nodes = 1;
            let e = parse_tiers("observability", r, 1).unwrap_err();
            assert!(e.contains("warm") && e.contains('2'), "{e}");
        }

        #[test]
        fn a_disk_beyond_the_ratio_is_refused() {
            let mut r = tiers_req();
            r.hot.disk = "65Gi".into();
            let e = parse_tiers("observability", r, 1).unwrap_err();
            assert!(e.contains("1:32"), "{e}");
        }

        #[test]
        fn a_tier_memory_out_of_bounds_is_refused() {
            let mut r = tiers_req();
            r.cold.as_mut().unwrap().memory = "512Mi".into();
            let e = parse_tiers("observability", r, 1).unwrap_err();
            assert!(e.contains("cold"), "{e}");
        }

        #[test]
        fn tier_days_out_of_range_are_refused() {
            let mut r = tiers_req();
            r.days.hot = 0;
            assert!(parse_tiers("observability", r, 1).is_err());
        }

        #[test]
        fn a_valid_tier_request_parses_with_derived_cpu() {
            let (sizes, days) = parse_tiers("observability", tiers_req(), 1).unwrap();
            assert_eq!(days, crate::tiers::Lifecycle::DEFAULT);
            assert_eq!(sizes.hot.nodes, 3);
            assert_eq!(sizes.cold.as_ref().unwrap().disk, "1024Gi");
            assert_eq!(sizes.hot.cpu, Some(("500m".into(), "1".into())));
            let mut r = tiers_req();
            r.hot.cpu = Some("2".into());
            let (sizes, _) = parse_tiers("observability", r, 1).unwrap();
            assert_eq!(sizes.hot.cpu, Some(("2".into(), "4".into())));
            let mut r = tiers_req();
            r.hot.cpu = Some("1500m".into());
            let (sizes, _) = parse_tiers("observability", r, 1).unwrap();
            assert_eq!(sizes.hot.cpu, Some(("1500m".into(), "3".into())));
        }

        #[test]
        fn a_tier_cpu_below_the_floor_or_malformed_is_refused() {
            for bad in ["100m", "abc", "0"] {
                let mut r = tiers_req();
                r.warm.as_mut().unwrap().cpu = Some(bad.into());
                let e = parse_tiers("observability", r, 1).unwrap_err();
                assert!(e.contains("warm"), "{bad}: {e}");
            }
        }

        #[test]
        fn a_tiered_deployment_cannot_become_search() {
            assert!(tiered_save_rule("observability", "search", true).is_err());
            assert_eq!(tiered_save_rule("observability", "search", false), Ok(true));
        }

        #[test]
        fn a_tiered_purpose_change_keeps_its_retention() {
            assert_eq!(
                tiered_save_rule("observability", "security", true),
                Ok(false)
            );
            assert_eq!(
                tiered_save_rule("observability", "security", false),
                Ok(true)
            );
            assert_eq!(
                tiered_save_rule("observability", "observability", false),
                Ok(false)
            );
        }

        #[test]
        fn apply_default_skips_a_tiered_deployment() {
            assert_eq!(retention_action_for(true), Some("tiered"));
            assert_eq!(retention_action_for(false), None);
        }

        #[test]
        fn reset_refuses_a_tiered_deployment() {
            let e = reset_gate_for_tiers(true).unwrap_err();
            assert!(e.contains("data tiers"), "{e}");
            assert!(reset_gate_for_tiers(false).is_ok());
        }

        #[test]
        fn the_tier_defaults_route_is_in_the_policy_table() {
            assert!(ROUTES.iter().any(|r| r.path == "/tier_defaults"));
        }

        fn recency(timed: u64, recent: u64, newest: Option<&str>) -> crate::recipes::Recency {
            crate::recipes::Recency {
                timed,
                recent,
                newest: newest.map(str::to_owned),
            }
        }

        /// #165: the 0.12.1 outage — 7816 lifetime documents, none in the
        /// window — reads `stale`, not `receiving`, and says when data stopped.
        #[test]
        fn a_dead_collector_with_history_is_not_receiving() {
            let s = MonitoringStatus::from_counts(
                7816,
                recency(7816, 0, Some("2026-10-12T19:28:06.000Z")),
            );
            assert!(!s.receiving);
            assert_eq!(s.state, "stale");
            assert_eq!(s.doc_count, 7816, "doc_count keeps its lifetime meaning");
            assert_eq!(s.last_doc_at.as_deref(), Some("2026-10-12T19:28:06.000Z"));
        }

        #[test]
        fn the_state_follows_recency_not_the_lifetime_count() {
            let at = Some("2026-10-16T12:00:00.000Z");
            let live = MonitoringStatus::from_counts(10, recency(10, 3, at));
            assert!(live.receiving);
            assert_eq!(live.state, "receiving");
            let never = MonitoringStatus::from_counts(0, recency(0, 0, None));
            assert!(!never.receiving);
            assert_eq!(never.state, "waiting");
            assert_eq!(never.last_doc_at, None);
        }

        /// Documents with no `@timestamp` at all cannot be judged: the state
        /// says so instead of passing for a dead collector.
        #[test]
        fn untimed_documents_are_unknown_not_stale() {
            let s = MonitoringStatus::from_counts(42, recency(0, 0, None));
            assert!(!s.receiving);
            assert_eq!(s.state, "untimed");
        }

        /// The wire shape: the old fields are untouched and the new ones are
        /// always present (`last_doc_at` as null, never absent).
        #[test]
        fn the_response_shape_keeps_old_fields_and_adds_new_ones() {
            let v = serde_json::to_value(MonitoringStatus::from_counts(0, recency(0, 0, None)))
                .unwrap();
            assert_eq!(
                v,
                serde_json::json!({
                    "doc_count": 0, "receiving": false,
                    "last_doc_at": null, "state": "waiting"
                })
            );
            // A pre-#165 body still deserializes.
            let old: MonitoringStatus =
                serde_json::from_value(serde_json::json!({"doc_count": 5, "receiving": true}))
                    .unwrap();
            assert_eq!(old.last_doc_at, None);
        }

        /// #52: the monitor selection is respected verbatim at create — the
        /// old forced baseline (empty selection re-seeded `kubernetes`) is
        /// gone, so an API create with no monitors now means no monitors.
        /// The deferred plan for that state (purpose profile only, no agent)
        /// is proven by `provisioning::tests` against `plan()`.
        #[test]
        fn an_empty_selection_stays_empty() {
            let ov = parse_overrides(
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                Some(String::new()),
            )
            .unwrap();
            assert!(
                ov.monitors.is_empty(),
                "no baseline re-seed: empty means no monitors"
            );
        }

        /// `search` installs no agents (ADR-028) — unchanged by #52: the
        /// wizard sends no sources for a search deployment, and the create
        /// path no longer adds anything to any selection.
        #[test]
        fn search_never_seeds_an_agent() {
            let ov = parse_overrides(
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                Some(String::new()),
            )
            .unwrap();
            assert!(ov.monitors.is_empty());
        }

        fn overrides(nodes: &str) -> Result<crate::k8s::CreateOverrides, String> {
            parse_overrides(
                nodes.to_string(),
                String::new(),
                String::new(),
                String::new(),
                None,
            )
        }

        /// #139: a create that fails part-way is rolled back before the error
        /// is answered, and says so; a create that succeeds rolls nothing back.
        #[tokio::test]
        async fn a_failed_create_is_rolled_back_before_it_answers() {
            use std::sync::atomic::{AtomicBool, Ordering};
            let rolled_back = AtomicBool::new(false);
            let roll_back = || async {
                rolled_back.store(true, Ordering::SeqCst);
                Ok(())
            };
            let err = whole_or_rolled_back(
                async {
                    Err(anyhow::anyhow!(
                        "applying IngressRoute/logs-ab12-opensearch: 404"
                    ))
                },
                roll_back,
            )
            .await
            .expect_err("the create failed");
            assert!(rolled_back.load(Ordering::SeqCst), "the orphan was removed");
            assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(err.message.contains("IngressRoute"), "{}", err.message);
            assert!(
                err.message.contains("nothing was created"),
                "{}",
                err.message
            );

            let untouched = AtomicBool::new(false);
            let ok = whole_or_rolled_back(async { Ok(()) }, || async {
                untouched.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await;
            assert!(ok.is_ok(), "the create succeeded");
            assert!(
                !untouched.load(Ordering::SeqCst),
                "a success rolls nothing back"
            );
        }

        /// A rollback that itself fails must not be reported as "nothing was
        /// created": the user is told to delete what is left.
        #[tokio::test]
        async fn a_failed_rollback_is_not_hidden() {
            let err =
                whole_or_rolled_back(async { Err(anyhow::anyhow!("route: 404")) }, || async {
                    Err(anyhow::anyhow!("deleting OpenSearchCluster CR: 500"))
                })
                .await
                .expect_err("the create failed");
            assert!(
                !err.message.contains("nothing was created"),
                "{}",
                err.message
            );
            assert!(
                err.message.contains("rolling the deployment back failed"),
                "{}",
                err.message
            );
            assert!(err.message.contains("delete it"), "{}", err.message);
        }

        /// #56: a double-submitted create is refused while the first is in
        /// flight, only for the same namespace and base name, and the name is
        /// free again the moment the first request finishes — on any path.
        #[test]
        fn a_create_in_flight_refuses_its_duplicate_until_it_finishes() {
            let set = std::sync::Mutex::new(std::collections::BTreeSet::new());
            let first = claim_create(&set, create_key("legacy", "logs"));
            assert!(first.is_some(), "the first create goes through");
            assert!(
                claim_create(&set, create_key("legacy", " Logs ")).is_none(),
                "the same base name, as sanitized, is the same create"
            );
            assert!(
                claim_create(&set, create_key("legacy", "metrics")).is_some(),
                "another name is another create"
            );
            assert!(
                claim_create(&set, create_key("tenant-a", "logs")).is_some(),
                "another namespace is another create"
            );
            drop(first);
            assert!(
                claim_create(&set, create_key("legacy", "logs")).is_some(),
                "a finished (or failed) create frees its name"
            );
        }

        /// #52: an empty node count means "keep the preset"; a number is used;
        /// garbage is a refusal — NOT a silent fallback that would reset an
        /// edited deployment's node count to its preset.
        #[test]
        fn node_count_parses_or_refuses() {
            assert_eq!(overrides("").unwrap().replicas, None);
            assert_eq!(overrides(" 4 ").unwrap().replicas, Some(4));
            let err = overrides("abc").unwrap_err();
            assert!(err.contains("abc"), "names the bad value: {err}");
            assert!(overrides("-1").is_err(), "negative counts refused");
            assert!(overrides("3.5").is_err(), "fractional counts refused");
        }

        /// #140: the OTel credential routes answer 404 when the stack is not
        /// installed — on both the read and the rotate path, and through any
        /// context a caller wraps around it — and 500 for everything else.
        #[test]
        fn a_stack_that_is_not_installed_is_a_404_not_a_500() {
            let not_installed =
                || anyhow::Error::new(crate::otel_stack::NotInstalled("crawl-5q26".into()));
            let e = otel_error(not_installed());
            assert_eq!(e.status, StatusCode::NOT_FOUND);
            assert_eq!(
                e.message,
                "the observability stack is not installed on crawl-5q26"
            );
            assert_eq!(
                otel_error(not_installed().context("rotating")).status,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                otel_error(anyhow::anyhow!("applying Deployment otel-collector")).status,
                StatusCode::INTERNAL_SERVER_ERROR
            );
        }

        /// #140: a retention reset on a deployment that has not settled is
        /// refused with 409 before anything is written — ADR-064's gate — and
        /// goes through once it has.
        #[test]
        fn a_retention_reset_waits_for_a_settled_deployment() {
            let e = retention_gate(false).unwrap_err();
            assert_eq!(e.status, StatusCode::CONFLICT);
            assert!(e.message.contains("still changing"), "{}", e.message);
            assert!(retention_gate(true).is_ok());
        }

        /// #140: malformed input on the recipe and catalog routes is a 400,
        /// not the 500 the module's own refusal used to become.
        #[test]
        fn unknown_recipes_and_malformed_integration_ids_are_400() {
            assert!(known_recipe("nginx").is_ok());
            assert_eq!(
                known_recipe("no-such-recipe").unwrap_err().status,
                StatusCode::BAD_REQUEST
            );
            assert!(integration_id("nginx").is_ok());
            for bad in ["", "../etc", "a/b"] {
                assert_eq!(
                    integration_id(bad).unwrap_err().status,
                    StatusCode::BAD_REQUEST,
                    "{bad:?}"
                );
            }
        }
    }
}

// `parse_overrides`/`bootstrap_dto` are re-exported only so the transitional
// Leptos `#[server]` fns in `app.rs` can borrow them until `app.rs` is deleted
// (#26); `routes`/`sse_events`/`to_dto` are the lasting public surface.
#[cfg(feature = "ssr")]
pub use server::{
    bootstrap_dto, parse_overrides, routes, sse_events, to_dto, Policy, RoutePolicy, ROUTES,
};
