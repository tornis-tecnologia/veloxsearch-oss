// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! Server-only Kubernetes integration: multi-tenant OpenSearch deployments.
//!
//! Each deployment is an `OpenSearchCluster` CR (opensearch.org/v1) managed by
//! the operator, plus a per-cluster admin Secret and a dashboards Ingress at
//! `<name>.veloxsearch.ai`. Create / list / delete, parameterized by sizing.

use anyhow::{bail, Context, Result};
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::{Namespace, PersistentVolumeClaim, Pod, Secret};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::api::{
    Api, ApiResource, DeleteParams, DynamicObject, GroupVersionKind, ListParams, Patch,
    PatchParams, PostParams,
};
use kube::Client;
use std::collections::BTreeMap;

use crate::scope::{Deployment, LocatedCluster, Scope};

/// The off-cluster fallback namespace (#67). Deliberately a namespace that does
/// NOT exist in any real deployment — never `veloxsearch-test` or
/// any other namespace holding customer data. A dev box whose kubeconfig still
/// points at a live cluster then lands on this inert namespace, so `ns()` cannot
/// silently drive production; the `ensure_namespace_exists` guard turns every
/// write op into a loud, actionable refusal instead.
const DEV_FALLBACK_NS: &str = "veloxsearch-dev";

/// App namespace (= where OpenSearch CRs, the operator and our Secrets live).
/// Downward-API env first, then the SA-mounted file — the two signals that we
/// are genuinely running as a pod in a namespace — so the same binary runs in
/// veloxsearch-system (generic install, ADR-027) or veloxsearch-test (Tornis
/// prod). Off-cluster with neither signal, it falls back to the inert
/// `DEV_FALLBACK_NS` and warns loudly (#67): it must NEVER default to a
/// namespace that holds real data.
pub(crate) fn ns() -> &'static str {
    static NS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NS.get_or_init(|| {
        let pod_env = std::env::var("POD_NAMESPACE").ok();
        let sa_file =
            std::fs::read_to_string("/var/run/secrets/kubernetes.io/serviceaccount/namespace").ok();
        resolve_ns(pod_env, sa_file).unwrap_or_else(|fallback| {
            // Off-cluster with nothing configured. Say so loudly and pick an
            // inert namespace — a stale-kubeconfig dev run must not touch a
            // live deployment namespace (e.g. veloxsearch-test) by default.
            tracing::warn!(
                namespace = fallback,
                "POD_NAMESPACE is unset and no in-cluster service-account namespace \
                 was found — falling back to the inert dev namespace '{fallback}'. \
                 Set POD_NAMESPACE explicitly to target a real namespace; this \
                 binary will NOT drive an existing deployment namespace by default."
            );
            fallback.to_string()
        })
    })
}

/// Pick the app namespace from the two in-cluster signals: the downward-API
/// `POD_NAMESPACE` env (`pod_env`) first, then the SA-mounted namespace file
/// (`sa_file`). Returns `Ok(ns)` when either named a non-blank namespace, or
/// `Err(DEV_FALLBACK_NS)` when neither did — the `Err` carries the inert
/// fallback so the caller can warn before using it. Split out (like
/// `disk_resize_check`) so the selection is unit-testable without touching
/// process env or the filesystem (#67).
fn resolve_ns(pod_env: Option<String>, sa_file: Option<String>) -> Result<String, &'static str> {
    pod_env
        .or(sa_file)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or(DEV_FALLBACK_NS)
}
// OpenSearch admin username — conventional, NOT a secret. The PASSWORD is never
// a literal: it is generated per cluster by `gen_admin_password` and stored in
// that cluster's admin Secret (read back via `admin_creds`).
pub(crate) const ADMIN_USER: &str = "admin";
const LABEL_SIZE: &str = "veloxsearch.ai/size";
const LABEL_PURPOSE: &str = "veloxsearch.ai/purpose";
const LABEL_MONITORS: &str = "veloxsearch.ai/monitors";
/// Installed integration package versions, `id=version` comma-separated — the
/// ADR-039 extension of the `monitors` list (#75). A sibling annotation, not a
/// new encoding inside `monitors`, so nothing that reads `monitors` changes.
const LABEL_INTEGRATION_VERSIONS: &str = "veloxsearch.ai/integration-versions";
/// Which identity provider a deployment authenticates against (ADR-045).
/// Denormalized onto the CR so list views don't read a Secret per deployment.
const LABEL_AUTH_KIND: &str = "veloxsearch.ai/auth-kind";
/// `otel_stack::STACK_VERSION` when the OTel observability stack is installed
/// on this deployment, absent otherwise (ADR-053). Written only by
/// `set_otel_stack`; deliberately NOT part of `monitors`, see that function.
const LABEL_OTEL_STACK: &str = "veloxsearch.ai/otel-stack";

pub async fn client() -> Result<Client> {
    Client::try_default()
        .await
        .context("failed to build kube client (KUBECONFIG / in-cluster)")
}

pub(crate) fn cluster_resource() -> ApiResource {
    ApiResource::from_gvk(&GroupVersionKind::gvk(
        "opensearch.org",
        "v1",
        "OpenSearchCluster",
    ))
}

/// The `OpenSearchCluster` API in ONE named namespace.
///
/// Since #80 a deployment's namespace is a property of the deployment (its
/// tenant's, per ADR-044), not an ambient global: every CR call below goes
/// through a handle built from a resolved [`Deployment`] or an explicit
/// [`Scope`], so no deployment path can silently fall back to `ns()` and act
/// on another tenant's object.
pub(crate) fn cluster_api_in(client: &Client, namespace: &str) -> Api<DynamicObject> {
    Api::namespaced_with(client.clone(), namespace, &cluster_resource())
}

/// The CR API for one deployment the caller has been proven to own.
fn os_api(client: &Client, dep: &Deployment) -> Api<DynamicObject> {
    cluster_api_in(client, dep.namespace())
}

fn ingress_api(client: &Client, namespace: &str) -> Api<DynamicObject> {
    let gvk = GroupVersionKind::gvk("networking.k8s.io", "v1", "Ingress");
    Api::namespaced_with(client.clone(), namespace, &ApiResource::from_gvk(&gvk))
}

/// Reduce a CR to what an ownership decision needs.
fn located(o: &DynamicObject, namespace: &str) -> LocatedCluster {
    LocatedCluster {
        namespace: namespace.to_string(),
        labels: o.metadata.labels.clone().unwrap_or_default(),
    }
}

/// Every `OpenSearchCluster` a scope may read.
///
/// Three shapes, one rule — a caller only ever sees objects it owns:
///   * **tenant** → its own namespace, filtered server-side by the owner label;
///   * **admin, flag off** → the app namespace, no selector: byte-identical to
///     the query that shipped before #80 (the whole no-regression claim);
///   * **admin, flag on** → every namespace, because the installation admin is
///     the super-tenant (see `scope.rs`).
pub(crate) async fn list_clusters(scope: &Scope) -> Result<Vec<DynamicObject>> {
    let client = client().await?;
    let mut lp = ListParams::default();
    if let Some(sel) = scope.label_selector() {
        lp = lp.labels(&sel);
    }
    let api = match scope {
        Scope::Tenant { namespace, .. } => cluster_api_in(&client, namespace),
        Scope::Admin if !crate::tenants::enabled() => cluster_api_in(&client, ns()),
        Scope::Admin => Api::all_with(client.clone(), &cluster_resource()),
    };
    let list = api.list(&lp).await.context("listing OpenSearchClusters")?;
    // Belt to the selector's braces: re-check ownership in-process, so a server
    // that ignored the selector still cannot leak a foreign deployment.
    Ok(list
        .into_iter()
        .filter(|o| scope.owns(&o.metadata.labels.clone().unwrap_or_default()))
        .collect())
}

/// Find one CR by name within a scope's reach — the lookup behind
/// [`Scope::resolve`]. A tenant's query never leaves its own namespace, which
/// is what makes "not yours" and "does not exist" the same answer.
pub(crate) async fn locate_cluster(scope: &Scope, name: &str) -> Result<Option<LocatedCluster>> {
    let client = client().await?;
    let found = match scope {
        Scope::Tenant { namespace, .. } => cluster_api_in(&client, namespace)
            .get_opt(name)
            .await
            .context("looking up deployment")?
            .map(|o| located(&o, namespace)),
        Scope::Admin if !crate::tenants::enabled() => cluster_api_in(&client, ns())
            .get_opt(name)
            .await
            .context("looking up deployment")?
            .map(|o| located(&o, ns())),
        Scope::Admin => {
            let api: Api<DynamicObject> = Api::all_with(client.clone(), &cluster_resource());
            api.list(&ListParams::default().fields(&format!("metadata.name={name}")))
                .await
                .context("looking up deployment")?
                .into_iter()
                .next()
                .map(|o| {
                    let n = o
                        .metadata
                        .namespace
                        .clone()
                        .unwrap_or_else(|| ns().to_string());
                    located(&o, &n)
                })
        }
    };
    Ok(found)
}

/// Server-side-apply one object of any kind, resolving the API from a literal
/// GVK (no discovery round-trip — the caller knows the kind at compile time).
///
/// This is the workload-provisioning counterpart of `bootstrap::apply_doc`,
/// which resolves through `kube::discovery` because it applies vendored YAML
/// bundles of unknown shape. Callers here build the manifest inline, so the
/// discovery cost would buy nothing.
///
/// The field manager is `veloxsearch` with `force`, and both are load-bearing:
/// changing either would make the next apply of an existing DaemonSet a
/// conflicting co-owner rather than the same owner updating in place.
pub(crate) async fn apply_dynamic(
    client: &Client,
    group: &str,
    version: &str,
    kind: &str,
    namespace: Option<&str>,
    name: &str,
    manifest: &serde_json::Value,
) -> Result<()> {
    let ar = ApiResource::from_gvk(&GroupVersionKind::gvk(group, version, kind));
    let api: Api<DynamicObject> = match namespace {
        Some(ns) => Api::namespaced_with(client.clone(), ns, &ar),
        None => Api::all_with(client.clone(), &ar),
    };
    let pp = PatchParams::apply("veloxsearch").force();
    api.patch(name, &pp, &Patch::Apply(manifest))
        .await
        .with_context(|| format!("applying {kind}/{name}"))?;
    Ok(())
}

/// Best-effort delete of one object, by literal GVK. Deliberately infallible:
/// teardown paths iterate an inventory in which a missing object is the normal
/// case (a partial install, or a second uninstall), and one 404 must never stop
/// the rest of the sweep.
pub(crate) async fn delete_dynamic(
    client: &Client,
    group: &str,
    version: &str,
    kind: &str,
    namespace: Option<&str>,
    name: &str,
) {
    let ar = ApiResource::from_gvk(&GroupVersionKind::gvk(group, version, kind));
    let api: Api<DynamicObject> = match namespace {
        Some(ns) => Api::namespaced_with(client.clone(), ns, &ar),
        None => Api::all_with(client.clone(), &ar),
    };
    let _ = api.delete(name, &DeleteParams::default()).await;
}

/// Read one object by literal GVK as JSON, `None` when it does not exist. The
/// read side of `apply_dynamic`, for reconcilers that must inspect what is live
/// before deciding whether to re-apply.
pub(crate) async fn get_dynamic(
    client: &Client,
    group: &str,
    version: &str,
    kind: &str,
    namespace: Option<&str>,
    name: &str,
) -> Result<Option<serde_json::Value>> {
    let ar = ApiResource::from_gvk(&GroupVersionKind::gvk(group, version, kind));
    let api: Api<DynamicObject> = match namespace {
        Some(ns) => Api::namespaced_with(client.clone(), ns, &ar),
        None => Api::all_with(client.clone(), &ar),
    };
    let obj = api
        .get_opt(name)
        .await
        .with_context(|| format!("reading {kind}/{name}"))?;
    obj.map(serde_json::to_value)
        .transpose()
        .with_context(|| format!("serializing {kind}/{name}"))
}

/// Every object of one kind in a namespace, as JSON. The agents namespace is
/// small (a handful of collectors per deployment), so no paging.
pub(crate) async fn list_dynamic(
    client: &Client,
    group: &str,
    version: &str,
    kind: &str,
    namespace: &str,
) -> Result<Vec<serde_json::Value>> {
    let ar = ApiResource::from_gvk(&GroupVersionKind::gvk(group, version, kind));
    let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), namespace, &ar);
    api.list(&ListParams::default())
        .await
        .with_context(|| format!("listing {kind} in {namespace}"))?
        .items
        .into_iter()
        .map(|o| serde_json::to_value(o).with_context(|| format!("serializing a {kind}")))
        .collect()
}

/// A JSON merge patch of one object, under the default field manager — NOT
/// `apply_dynamic`'s. Used for the few fields a reconcile changes on an object
/// an install owns (a pod-template annotation that rolls it, one Secret key):
/// a server-side apply of that fragment under the install's manager would
/// prune everything else the install wrote.
pub(crate) async fn merge_patch_dynamic(
    client: &Client,
    group: &str,
    version: &str,
    kind: &str,
    namespace: &str,
    name: &str,
    patch: &serde_json::Value,
) -> Result<()> {
    let ar = ApiResource::from_gvk(&GroupVersionKind::gvk(group, version, kind));
    let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), namespace, &ar);
    api.patch(name, &PatchParams::default(), &Patch::Merge(patch))
        .await
        .with_context(|| format!("patching {kind}/{name}"))?;
    Ok(())
}

/// One key of a Secret as UTF-8: `None` when the Secret or the key is absent.
pub(crate) async fn secret_value(
    client: &Client,
    namespace: &str,
    name: &str,
    key: &str,
) -> Result<Option<String>> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
    Ok(secrets
        .get_opt(name)
        .await
        .with_context(|| format!("reading Secret/{name}"))?
        .and_then(|s| s.data)
        .and_then(|d| d.get(key).map(|b| b.0.clone()))
        .and_then(|b| String::from_utf8(b).ok()))
}

fn admin_secret_name(name: &str) -> String {
    format!("{name}-admin-credentials")
}

/// Credentials for the `kibanaserver` account Dashboards logs in with. We own
/// this Secret (rather than letting the operator generate one) because the
/// auth-provider path replaces `internal_users.yml`, and the hash we write
/// there has to match a password we actually know (ADR-045).
fn dashboards_secret_name(name: &str) -> String {
    format!("{name}-dashboards-credentials")
}

/// Holds the securityconfig YAML file set the operator hands to `securityadmin`.
fn securityconfig_secret_name(name: &str) -> String {
    format!("{name}-securityconfig")
}

/// Holds the saved auth-provider spec plus any credential the Dashboards pod
/// reads through `spec.dashboards.env` — deliberately NOT the securityconfig
/// Secret, whose keys are all mounted as files for `securityadmin -cd`.
fn auth_state_secret_name(name: &str) -> String {
    format!("{name}-auth")
}

/// Key under which `auth_state_secret_name` stores the spec (as JSON).
const AUTH_SPEC_KEY: &str = "spec.json";

/// Field manager owning ONLY the auth-related fields of the CR. Separate from
/// the `veloxsearch` manager that applies the full manifest, so neither prunes
/// the other's fields — and so dropping a provider prunes exactly what auth
/// added (same trick as `veloxsearch-secreset`).
const AUTH_FIELD_MANAGER: &str = "veloxsearch-auth";

/// Conventional Dashboards service account in the OpenSearch security config.
const DASHBOARDS_USER: &str = "kibanaserver";

/// Deployment name must be a DNS-1123 label (used as a hostname component).
pub(crate) fn validate_name(name: &str) -> Result<()> {
    let ok = (1..=40).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if !ok {
        bail!("invalid name '{name}': use 1-40 chars, lowercase letters/digits/'-', not starting/ending with '-'");
    }
    Ok(())
}

/// Coerce arbitrary user input into a valid DNS-1123 label fragment: lowercase,
/// only `[a-z0-9-]`, no leading/trailing `-`, capped so `<base>-<suffix>` fits.
pub(crate) fn sanitize_label(s: &str) -> String {
    let mapped: String = s
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed: String = mapped.trim_matches('-').chars().take(35).collect();
    let trimmed = trimmed.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "cluster".to_string()
    } else {
        trimmed
    }
}

/// A short random base-36 suffix (Elastic-Cloud-style `name-xxxx`).
fn rand_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static CTR: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let c = CTR.fetch_add(1, Ordering::Relaxed);
    // mix time + monotonic counter so rapid successive calls differ
    let mut x = nanos ^ c.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    const CS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(4);
    for _ in 0..4 {
        out.push(CS[(x % 36) as usize] as char);
        x /= 36;
    }
    out
}

/// Draw `len` characters uniformly at random from `alphabet` using the OS
/// CSPRNG (`getrandom`). Rejection-samples raw bytes so the mapping carries no
/// modulo bias. `alphabet` must be 1..=128 bytes.
pub(crate) fn random_chars(alphabet: &[u8], len: usize) -> Result<String> {
    let n = alphabet.len();
    // Largest multiple of n that fits in a byte — bytes at/above it are rejected
    // so every alphabet index is equally likely.
    let limit = (256 / n * n) as u16;
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        // getrandom 0.3's `Error` (pulled in via bcrypt 0.19's tree) no longer
        // implements `std::error::Error`, so anyhow's `.context()` bound fails.
        // Wrap by hand instead — Display is all it guarantees.
        getrandom::fill(&mut buf)
            .map_err(|e| anyhow::anyhow!("OS CSPRNG (getrandom) unavailable: {e}"))?;
        for &b in &buf {
            if (b as u16) < limit {
                out.push(alphabet[b as usize % n] as char);
                if out.len() == len {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// Generate a strong, random, per-cluster OpenSearch admin password (CSPRNG).
///
/// 24 chars from an alphabet that satisfies OpenSearch 3.0's strict password
/// regex — at least one upper, lower, digit and special — while staying free of
/// any character that could break a shell, JSON, a URL or a Fluent Bit config:
/// the only specials are the RFC-3986 "unreserved" set `-._~`. Loops until all
/// four classes are present (overwhelmingly the first draw at length 24), so the
/// operator's securityconfig seeding never rejects it. NEVER a literal default.
pub(crate) fn gen_admin_password() -> Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    const LEN: usize = 24;
    loop {
        let pw = random_chars(ALPHABET, LEN)?;
        let has = |f: fn(char) -> bool| pw.chars().any(f);
        // A LEADING '-' makes the password look like a command-line flag, and
        // several things downstream pass it as an argv element rather than as
        // an environment value. The OpenSearch Dashboards entrypoint turns
        // OPENSEARCH_PASSWORD into `--opensearch.password <value>`, and a value
        // starting with '-' is consumed as the next option, so the container
        // dies at boot with `Extra serve options "--opensearch.password" must
        // have a value` — roughly one deployment in seventy, on a code path
        // that only runs once the auth provider is set (found in MR4, #56).
        // Requiring the first character to be alphanumeric costs nothing in
        // entropy that matters here and removes the whole class.
        if pw.starts_with(|c: char| c.is_ascii_alphanumeric())
            && has(|c| c.is_ascii_uppercase())
            && has(|c| c.is_ascii_lowercase())
            && has(|c| c.is_ascii_digit())
            && has(|c| matches!(c, '-' | '.' | '_' | '~'))
        {
            return Ok(pw);
        }
    }
}

/// Generate a unique deployment name `<base>-<suffix>` for a NEW deployment
/// (ADR-020). Always appends a suffix (like competitors) so two "blablabl"s
/// never collide.
///
/// Uniqueness is **cluster-wide**, not per namespace: the name becomes a
/// dashboards subdomain (`<name>.veloxsearch.ai`) and a collection-agent name
/// in the shared `velox-agents` namespace, both of which are global. Two
/// tenants picking the same name must therefore still get different names —
/// so with multi-tenancy on the candidate is checked against every namespace.
/// That reveals nothing: the caller never learns why a candidate was skipped,
/// only which random suffix it ended up with. With the flag off the check is
/// the single-namespace one that shipped before.
pub async fn unique_name(scope: &Scope, base: &str) -> Result<String> {
    let base = sanitize_label(base);
    let client = client().await?;
    for _ in 0..25 {
        let candidate = format!("{base}-{}", rand_suffix());
        let taken = if crate::tenants::enabled() {
            let api: Api<DynamicObject> = Api::all_with(client.clone(), &cluster_resource());
            !api.list(&ListParams::default().fields(&format!("metadata.name={candidate}")))
                .await
                .context("checking deployment name uniqueness")?
                .items
                .is_empty()
        } else {
            cluster_api_in(&client, &scope.write_namespace())
                .get_opt(&candidate)
                .await?
                .is_some()
        };
        if !taken {
            return Ok(candidate);
        }
    }
    bail!("could not generate a unique name for '{base}' after 25 tries")
}

struct Sizing {
    replicas: u32,
    disk: &'static str,
    /// The ONE memory number of a tier: nodePool request AND limit (Guaranteed
    /// QoS — never overcommit a data node), and the value the operator derives
    /// the JVM heap from (ADR-035). Values = the previous tiers' *requests*, so
    /// scheduling footprints and the capacity planner's math are unchanged.
    mem: &'static str,
    cpu_req: &'static str,
    cpu_lim: &'static str,
}

/// Sizing presets = memory + disk tiers. Replicas are ALWAYS 3 (product
/// decision, 2026-06-09 daily): 3 nodes for quorum/safety, never varied by
/// preset (≥3 also survives the operator removing its bootstrap pod). The JVM
/// heap is NOT a preset field — the OPERATOR derives it as half the memory
/// request (ADR-035): small 2Gi→1g, medium/large 3Gi→1536m.
fn sizing(size: &str) -> Sizing {
    match size {
        "large" => Sizing {
            replicas: 3,
            disk: "20Gi",
            mem: "3Gi",
            cpu_req: "1",
            cpu_lim: "2",
        },
        "medium" => Sizing {
            replicas: 3,
            disk: "10Gi",
            mem: "3Gi",
            cpu_req: "1",
            cpu_lim: "2",
        },
        // "small" / default
        _ => Sizing {
            replicas: 3,
            disk: "5Gi",
            mem: "2Gi",
            cpu_req: "500m",
            cpu_lim: "1",
        },
    }
}

/// The named sizing presets, in ascending order. The single list the API and
/// the wizard agree on — `sizing()` defines each one's actual values.
pub const PRESET_SIZES: [&str; 3] = ["small", "medium", "large"];

/// Per-node resource *requests* of a sizing preset as raw K8s quantity strings
/// `(cpu_request, mem_request, disk)` — read straight from `sizing()` so the
/// capacity planner (`capacity.rs`) sizes "how many more deployments fit" from
/// the same preset table the creator uses (never a second copy of the numbers).
/// A deployment is always 3 nodes (ADR-016), so the planner multiplies by 3.
pub(crate) fn preset_requests(size: &str) -> (String, String, String) {
    let s = sizing(size);
    (s.cpu_req.to_string(), s.mem.to_string(), s.disk.to_string())
}

/// A resolved sizing tier as the wizard consumes it (ADR-016): the preset key,
/// a display label, the always-3 node count, the node memory, the operator-
/// derived JVM heap (half the memory, ADR-035), and the disk. This is the
/// serializable projection of `sizing()` + `heap_short()` — the
/// `/api/sizing_presets` and `/api/custom_sizing` responses — so the frontend
/// never hardcodes tier values.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SizingProfile {
    /// Preset key ("small"/"medium"/"large") or "custom".
    pub name: String,
    /// Human label for the size card ("Small" / "Custom").
    pub label: String,
    /// Node count — ALWAYS 3 (ADR-016 invariant), never varied by tier.
    pub nodes: u32,
    /// Node memory (request = limit), e.g. "4Gi".
    pub mem: String,
    /// JVM heap, short form ("1536m"/"2g") — the value the OPERATOR will set
    /// (half of `mem`, ADR-035); shown so users know before applying.
    pub heap: String,
    /// Persistent disk per node, e.g. "20Gi".
    pub disk: String,
}

/// One preset resolved into its wire shape. Reads straight from `sizing()` so
/// the preset values live in exactly one place.
pub fn sizing_profile(size: &str) -> SizingProfile {
    let s = sizing(size);
    let name = match size {
        "large" => "large",
        "medium" => "medium",
        _ => "small",
    };
    let mut label = name.to_string();
    label[..1].make_ascii_uppercase();
    SizingProfile {
        name: name.to_string(),
        label,
        nodes: s.replicas,
        mem: s.mem.to_string(),
        heap: heap_short(s.mem),
        disk: s.disk.to_string(),
    }
}

/// All preset tiers — the `/api/sizing_presets` payload.
pub fn sizing_presets() -> Vec<SizingProfile> {
    PRESET_SIZES.iter().map(|s| sizing_profile(s)).collect()
}

/// The "custom size" profile (ADR-016): resolve user-supplied memory/disk into
/// a full sizing, applying the same invariants as a preset — 3 nodes, and the
/// JVM heap the operator will derive (half the memory, ADR-035). Blank inputs
/// fall back to the `small` preset's value, so a partial custom config is
/// still complete.
pub fn custom_sizing(memory: Option<&str>, disk: Option<&str>) -> SizingProfile {
    let base = sizing("small");
    fn nonblank(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|s| !s.is_empty())
    }
    let mem = nonblank(memory).unwrap_or(base.mem).to_string();
    let disk = nonblank(disk).unwrap_or(base.disk).to_string();
    SizingProfile {
        name: "custom".to_string(),
        label: "Custom".to_string(),
        nodes: base.replicas, // 3-node invariant holds for custom too
        heap: heap_short(&mem),
        mem,
        disk,
    }
}

/// Guard a disk resize on an EXISTING deployment (the Edit/resize flow). No-op
/// for a brand-new cluster (the create flow passes a name that doesn't exist
/// yet), so it's safe to call unconditionally from `create_cluster`.
///
/// Two rules, matching what Kubernetes/CSI actually allow:
///  1. **No shrink** — a PVC's `requests.storage` can only grow; a smaller value
///     is rejected downstream, so refuse it up front with a clear message
///     instead of letting the CR drift from the real (larger) volume.
///  2. **Grow needs an expandable class** — increasing `diskSize` only takes
///     effect if the default StorageClass has `allowVolumeExpansion: true`;
///     otherwise the CR changes but the volume never grows. Refuse rather than
///     silently no-op. (Permissive when there's no default class to inspect.)
async fn validate_disk_resize(client: &Client, dep: &Deployment, new_disk: &str) -> Result<()> {
    let Some(obj) = os_api(client, dep).get_opt(dep.name()).await? else {
        return Ok(()); // new cluster — nothing to compare against
    };
    let Some(cur) = hot_disk_of(&obj.data) else {
        return Ok(()); // current size unknown — don't block
    };
    // Only consult the StorageClass when the size actually changes (a resize),
    // so the common no-op save doesn't pay an extra list call.
    let sc_allows = if cur == new_disk {
        None
    } else {
        crate::bootstrap::deployment_sc_allows_expansion(client).await?
    };
    disk_resize_check(cur, new_disk, sc_allows)
}

/// The hot pool's `diskSize` as the CR carries it — the pool the form sizes,
/// wherever it sits in the list (ADR-077). Pure.
fn hot_disk_of(data: &serde_json::Value) -> Option<&str> {
    crate::topology::hot_pool(data)?
        .get("diskSize")
        .and_then(|v| v.as_str())
}

/// Pure shrink/grow decision for the disk-resize guard — split out so the rules
/// are unit-testable without a live cluster. `sc_allows_expansion` is the
/// deployment StorageClass's `allowVolumeExpansion` (None = unknown → permissive).
fn disk_resize_check(cur: &str, new: &str, sc_allows_expansion: Option<bool>) -> Result<()> {
    let (Some(cur_mib), Some(new_mib)) = (parse_mem_mib(cur), parse_mem_mib(new)) else {
        return Ok(()); // unparseable — leave it to the operator/apiserver
    };
    if new_mib < cur_mib {
        bail!(
            "disk cannot shrink ({cur} → {new}): Kubernetes does not support \
             reducing a PVC. Keep the disk at {cur} or larger."
        );
    }
    if new_mib > cur_mib && sc_allows_expansion == Some(false) {
        bail!(
            "disk expansion ({cur} → {new}) needs the default StorageClass to \
             allow volume expansion (allowVolumeExpansion: true), which it does not — \
             the change was not applied."
        );
    }
    Ok(())
}

/// Node-memory bounds for the operator-delegated heap (#52 guard, bounds from
/// ADR-035): the operator derives the JVM heap as **half the memory** (request
/// = limit) and applies no floor/cap of its own, so the input is bounded here.
/// Under 1Gi the derived heap lands below 512Mi — too small to run an
/// OpenSearch node; over 62Gi the heap would cross the 31g compressed-oops
/// ceiling.
const MIN_NODE_MEM_MIB: u64 = 1024;
const MAX_NODE_MEM_MIB: u64 = 62 * 1024;

/// Node-scaling guard (#52). Scaling up AND down are supported. A scale-down
/// is safe because every apply turns on the operator's smart scaler
/// (`cluster_spec`, #161): it removes one node at a time, highest ordinal
/// first, and only after excluding it from allocation and waiting until it
/// holds no shard. A drain that cannot finish (nowhere left to put a shard)
/// holds the scale-down instead of dropping data. The one unsupported value
/// is zero: a deployment with no nodes is not "paused", it is unreachable,
/// and the CR would sit broken. The supported way to stop paying for a
/// deployment is deleting it.
fn node_scale_check(replicas: u32) -> Result<()> {
    if replicas == 0 {
        bail!(
            "cannot scale to 0 nodes: an OpenSearch deployment needs at least \
             one node. To stop a deployment entirely, delete it instead."
        );
    }
    Ok(())
}

/// A user-supplied memory/disk override must be a valid Kubernetes quantity —
/// otherwise it goes into the CR verbatim and the apply breaks downstream with
/// an apiserver quantity-parse error nobody can act on. Refuse clearly (#52).
fn quantity_check(field: &str, v: &str) -> Result<u64> {
    parse_mem_mib(v).ok_or_else(|| {
        anyhow::anyhow!("invalid {field} '{v}': use a Kubernetes quantity like 512Mi or 4Gi")
    })
}

/// Memory guard (#52, reconciled with #55/ADR-035's operator-managed heap):
/// up AND down are supported — syntax first (`quantity_check`), then the
/// delegated-heap bounds (`MIN`/`MAX_NODE_MEM_MIB`). Presets pass trivially;
/// this protects the custom-size and day-2 memory paths.
pub(crate) fn memory_check(mem: &str) -> Result<()> {
    let mib = quantity_check("memory", mem)?;
    if mib < MIN_NODE_MEM_MIB {
        bail!(
            "memory {mem} is below the 1Gi minimum: the operator sets the JVM \
             heap to half the memory, and an OpenSearch node needs at least a \
             512Mi heap."
        );
    }
    if mib > MAX_NODE_MEM_MIB {
        bail!(
            "memory {mem} is above the 62Gi maximum: the operator sets the JVM \
             heap to half the memory, which would cross the 31g compressed-oops \
             ceiling."
        );
    }
    Ok(())
}

/// Admin-password guard — the rule `reset_admin_password` enforces, split out
/// (like `disk_resize_check`) so it is unit-testable without a cluster.
fn password_check(new_password: &str) -> Result<()> {
    if new_password.trim().len() < 8 {
        bail!("password must be at least 8 characters");
    }
    Ok(())
}

/// Namespace-first guard (#52): every deployment op lands in the deployment's
/// namespace — the app namespace for the admin, the tenant's namespace since
/// ADR-044. If it is missing (bootstrap never ran, POD_NAMESPACE points
/// somewhere stale, or the tenant was never provisioned) the apiserver would
/// answer each op with a bare "namespaces not found" — refuse up front with the
/// actionable message instead. Permissive when the namespace can't be read
/// (tight RBAC): the apply itself will surface the real error.
async fn ensure_namespace_exists(client: &Client, namespace: &str) -> Result<()> {
    let api: Api<Namespace> = Api::all(client.clone());
    match api.get_opt(namespace).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => bail!(
            "namespace '{namespace}' does not exist on this cluster — run the \
             VeloxSearch bootstrap (first-run setup) before creating or \
             editing deployments"
        ),
        Err(e) => {
            tracing::debug!("namespace check skipped (cannot read namespaces): {e}");
            Ok(())
        }
    }
}

/// The nodePool `persistence` block for the OpenSearchCluster CR (ADR-031,
/// pinned by ADR-043, flexible per ADR-061).
///
/// A `pvc` claim (the operator sizes it from the pool's `diskSize`). When the
/// `longhorn` StorageClass exists the claim is pinned to it — one predictable,
/// tested storage path (ADR-043). When it does not (flexible default storage,
/// ADR-061: the cluster rides its own default SC), the `storageClass` field is
/// OMITTED entirely so the claim binds through whatever class the cluster
/// already defaulted — naming a class that doesn't exist would hang the PVC in
/// Pending forever. Choosing another class in the UI is a non-goal
/// (REQUIREMENTS.md R3); ensuring a usable class exists is owned by the
/// storage gate in bootstrap.rs (`ensure_storage_ready`, #13/#14).
fn node_persistence(longhorn_sc: bool) -> serde_json::Value {
    let mut pvc = serde_json::json!({ "accessModes": ["ReadWriteOnce"] });
    if longhorn_sc {
        pvc["storageClass"] = serde_json::Value::String(crate::bootstrap::LONGHORN_SC.into());
    }
    serde_json::json!({ "pvc": pvc })
}

/// Parse a Kubernetes memory quantity ("4Gi" / "512Mi" / "2G" / "1000M" /
/// plain bytes) into MiB. Returns None when unparseable.
pub(crate) fn parse_mem_mib(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, to_bytes): (&str, f64) = if let Some(n) = s.strip_suffix("Gi") {
        (n, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(n) = s.strip_suffix("Mi") {
        (n, 1024.0 * 1024.0)
    } else if let Some(n) = s.strip_suffix('G') {
        (n, 1_000_000_000.0)
    } else if let Some(n) = s.strip_suffix('M') {
        (n, 1_000_000.0)
    } else {
        (s, 1.0)
    };
    let v: f64 = num.trim().parse().ok()?;
    if v <= 0.0 {
        return None;
    }
    Some((v * to_bytes / (1024.0 * 1024.0)) as u64)
}

/// The JVM heap size in MiB **as the operator computes it** (ADR-035): half
/// the nodePool memory request, 512 MiB when the request is missing or
/// unparseable. This is a display-side mirror of the operator's
/// `CalculateJvmHeapSizeSettings` (verified in the vendored operator, image
/// v3.0.0 / chart 3.0.14) — VeloxSearch no longer renders JVM flags into
/// the CR, it only PREDICTS what the operator will set so the wizard/status
/// can show it. Keep in lockstep with the vendored operator on upgrades.
fn heap_mib(mem: &str) -> u64 {
    parse_mem_mib(mem).map(|mib| mib / 2).unwrap_or(512)
}

/// The heap as a short human quantity ("1536m" / "2g") — what the wizard's JVM
/// hint, size cards and deployment status display. Same value the operator
/// derives (`heap_mib`), just in a compact unit.
fn heap_short(mem: &str) -> String {
    let half = heap_mib(mem);
    if half.is_multiple_of(1024) {
        format!("{}g", half / 1024)
    } else {
        format!("{half}m")
    }
}

async fn ensure_admin_secret(client: &Client, dep: &Deployment) -> Result<()> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), dep.namespace());
    let secret_name = admin_secret_name(dep.name());
    if secrets.get_opt(&secret_name).await?.is_some() {
        return Ok(());
    }
    // Fresh CSPRNG password per cluster, generated once at create and stored in
    // the Secret the operator seeds the admin hash from (and `admin_creds` reads).
    let mut string_data = BTreeMap::new();
    string_data.insert("username".to_string(), ADMIN_USER.to_string());
    string_data.insert("password".to_string(), gen_admin_password()?);
    let secret = Secret {
        metadata: kube::api::ObjectMeta {
            name: Some(secret_name),
            namespace: Some(dep.namespace().to_string()),
            // The per-deployment credential carries the same owner labels as
            // its CR, so an offboarding sweep (or an audit) can find every
            // object belonging to a tenant with one selector.
            labels: Some(dep.owner_labels()),
            ..Default::default()
        },
        string_data: Some(string_data),
        ..Default::default()
    };
    secrets
        .create(&PostParams::default(), &secret)
        .await
        .context("creating admin credentials secret")?;
    Ok(())
}

/// Optional overrides on top of a sizing preset, plus extra opensearch.yml
/// config and the monitoring targets to remember for this deployment.
#[derive(Debug, Default)]
pub struct CreateOverrides {
    pub replicas: Option<u32>,
    /// Node memory (request = limit). The OPERATOR derives the JVM heap as
    /// half of this (ADR-035) — the heap is never set directly (meeting 3 rule).
    pub memory: Option<String>,
    pub disk: Option<String>,
    /// Extra `opensearch.yml` settings → `spec.general.additionalConfig`.
    pub additional_config: serde_json::Map<String, serde_json::Value>,
    /// Monitoring recipe ids configured for this deployment (e.g. ["nginx"]).
    pub monitors: Vec<String>,
    /// OpenSearch version to CREATE this deployment with (wizard choice). Only
    /// ever read when the CR does not exist yet: on an existing deployment the
    /// version is preserved and moves solely through `upgrade_cluster`
    /// (ADR-048 invariant 1). `None` = `DEFAULT_VERSION`.
    pub version: Option<String>,
    /// Retention days to stamp on the CR (ADR-062), and whether they inherit
    /// the installation default or were chosen for this deployment. `None`
    /// keeps whatever the CR already carries, so an unrelated save never
    /// moves it.
    pub retention: Option<(u32, crate::retention::Source)>,
    /// A NEW deployment's data tiers (ADR-077 amendment 1): hot plus the warm
    /// and/or cold it adds, and the lifecycle, already checked by
    /// `api::parse_tiers`. Read only when the CR does not exist yet; a save
    /// carries `None` and the tiers stay exactly as the CR holds them.
    pub tiers: Option<(crate::topology::TierSet, crate::tiers::Lifecycle)>,
    /// A NEW deployment's zones (servers its pools spread over, ADR-077
    /// amendment 2), already checked by `api::zones_check`; 0 or 1 = none. A
    /// save's value is ignored: the CR's own spread says how many it has.
    pub zones: u32,
    /// The CPU of the pools (and Dashboards) the request names (ADR-077
    /// amendment 3), already checked by `tiers::parse_cpu`. Create and save
    /// alike; a pool not named keeps its suggested (create) or read (save) CPU.
    pub cpu: crate::tiers::CpuMap,
    /// Whether the pods this apply starts must fit what the servers have
    /// free (ADR-077 amendment 3, the fit): an admin's request. The servers
    /// are listed only when the apply starts pods; a listing that fails
    /// skips the fit with a warning. A tenant is never checked (ADR-044).
    pub fit: bool,
    /// Dashboards' memory (request = limit) and desired replicas the request
    /// names (ADR-077 amendment 4), already checked by `api::parse_dashboards`.
    /// `None` keeps what the CR carries (a save) or the default (a create).
    pub dashboards_memory: Option<String>,
    pub dashboards_replicas: Option<u32>,
    /// The dedicated ML / coordinating pools the request adds or resizes
    /// (`Some`) or removes (`None`, a save only), already checked by
    /// `api::parse_dedicated` (amendment 4). Absent = untouched.
    pub dedicated: BTreeMap<crate::topology::PoolKind, Option<crate::topology::TierSize>>,
}

/// The zones an apply renders for: a new deployment's request, or what an
/// existing CR already spreads over ([`crate::topology::zones_of`]) — a save
/// neither adds nor drops zones.
fn zones_for_apply(existing: Option<&serde_json::Value>, requested: u32) -> u32 {
    existing.map_or(requested.max(1), crate::topology::zones_of)
}

/// `general.additionalConfig` for an apply: what the person typed, plus the
/// shard-awareness setting on a zoned deployment. A save rebuilds this map
/// from the Config tab's textarea, so a line the person deleted (or never
/// saw) must not take the awareness away: without it, new replicas stop
/// respecting servers while the pods still spread over them.
fn zoned_additional_config(
    mut ac: serde_json::Map<String, serde_json::Value>,
    zones: u32,
) -> serde_json::Map<String, serde_json::Value> {
    if zones > 1 {
        ac.entry(crate::topology::AWARENESS)
            .or_insert_with(|| serde_json::json!("zone"));
    }
    ac
}

/// The versions to write for a deployment: whatever the CR already carries, or
/// `DEFAULT_VERSION` when there is no CR yet (a create). Pure over the CR's
/// `data` so the preservation rule is testable without a cluster (ADR-048
/// invariant 1).
///
/// A CR with nodes pinned but `spec.dashboards.version` absent (an interrupted
/// phase 2, or a hand-written CR) follows the nodes rather than jumping to the
/// default — same reasoning: never move a version the user did not ask to move.
fn versions_of(cr: Option<&serde_json::Value>) -> (String, String) {
    let read = |ptr: &str| {
        cr.and_then(|d| d.pointer(ptr))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let nodes = read("/spec/general/version")
        .unwrap_or_else(|| crate::upgrade::DEFAULT_VERSION.to_string());
    let dashboards = read("/spec/dashboards/version").unwrap_or_else(|| nodes.clone());
    (nodes, dashboards)
}

/// Guard a version chosen in the create wizard (ADR-048 rev. 2). Unlike an
/// upgrade there is no "current" to compare against — a new deployment can be
/// created at any version that exists. What we refuse is a version that would
/// simply never come up: a malformed tag, or one whose images are not
/// published. A registry we cannot reach degrades to a warning: the operator
/// can still delete a deployment that fails to pull, which is exactly what an
/// upgrade cannot do.
async fn validate_create_version(v: &str) -> Result<()> {
    crate::upgrade::Version::parse(v)?;
    for repo in [
        crate::upgrade::IMAGE_NODES,
        crate::upgrade::IMAGE_DASHBOARDS,
    ] {
        match crate::version_feed::image_tag_exists(repo, v).await {
            Ok(true) => {}
            Ok(false) => bail!(
                "the image {repo}:{v} does not exist — the deployment's pods would sit in \
                 ImagePullBackOff and never start"
            ),
            Err(e) => tracing::warn!("could not verify {repo}:{v} before creating: {e:#}"),
        }
    }
    Ok(())
}

/// Create (or update) a named OpenSearch deployment + its dashboards ingress.
///
/// Takes a resolved [`Deployment`], not a name: `dep` carries the namespace the
/// CR lands in and the owner labels stamped onto it, both of which come from
/// the caller's session rather than from the request body.
pub async fn create_cluster(
    dep: &Deployment,
    size: &str,
    purpose: &str,
    ov: CreateOverrides,
) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    // Day-2 guards (#52): refuse unsupported/broken values BEFORE anything is
    // created or mutated — never leave a half-applied change behind.
    if let Some(r) = ov.replicas {
        node_scale_check(r)?;
    }
    if let Some(m) = ov.memory.as_deref() {
        memory_check(m)?;
    }
    if let Some(d) = ov.disk.as_deref() {
        quantity_check("disk", d)?;
    }
    // Same rule as every other guard (#52): refuse BEFORE anything is created.
    // This ran after `ensure_admin_secret` at first, which left an orphan
    // credentials Secret behind for a deployment that was never created.
    // `ov.version` is only ever set by the create handler — a save carries
    // `None`, so this cannot fire on an existing deployment.
    if let Some(v) = ov
        .version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        validate_create_version(v).await?;
    }
    let client = client().await?;
    // Namespace-first (#52): all resources below land in the deployment's
    // namespace, which for a tenant is the one ADR-044 provisioned for it.
    ensure_namespace_exists(&client, dep.namespace()).await?;
    // The CR as it stands, read before anything is written: a save restates
    // every node pool it holds (ADR-077), and a pool this console cannot
    // restate refuses the save here — before the storage gate or the admin
    // Secret touch the cluster — rather than being pruned by the apply below.
    let existing = os_api(&client, dep).get_opt(name).await?;
    let existing_topology = existing
        .as_ref()
        .map(|o| crate::topology::Topology::from_cr(&o.data))
        .transpose()
        .context("reading the deployment's node pools")?
        .flatten();
    // A save naming the CPU of a pool this deployment neither has nor adds,
    // or removing one it lacks, is refused here, before anything is written
    // (ADR-077 amendments 3 and 4). A create learns its pools only below;
    // its rollback covers that refusal.
    if let Some(t) = &existing_topology {
        save_pool_check(t, &ov.dedicated, &ov.cpu)?;
    }
    // Storage-ready gate (#14, ADR-031/043, flexible per ADR-061): the node
    // pool below claims a PVC, so never provision without usable storage. On
    // a cluster whose default SC is usable (Longhorn, foreign CSI, or
    // node-local — the last with a durability warning) this passes untouched;
    // only a cluster with no default SC at all remediates (install Longhorn)
    // or refuses with a clear message.
    crate::bootstrap::ensure_storage_ready(&client)
        .await
        .context("storage not ready for PVC-backed cluster")?;
    ensure_admin_secret(&client, dep).await?;
    let s = sizing(size);
    let pp = PatchParams::apply("veloxsearch").force();

    let replicas = ov.replicas.unwrap_or(s.replicas);
    let disk = ov.disk.unwrap_or_else(|| s.disk.to_string());
    // Resize guard (#16): on an existing deployment, refuse a disk shrink or a
    // grow the default StorageClass can't honor. No-op for a new cluster.
    validate_disk_resize(&client, dep, &disk).await?;
    // Classify ONCE, after the storage gate: pin node-pool PVCs to `longhorn`
    // only when that SC actually exists (ADR-061); on a flexible-default
    // cluster the field is omitted so the PVCs ride the cluster's own default
    // class. A classification failure here degrades to riding the default —
    // permissive, since the gate above already proved usable storage.
    let longhorn_sc = crate::bootstrap::classify_storage(&client)
        .await
        .map(|d| d.longhorn_ready())
        .unwrap_or(false);
    // Memory is THE user-facing tuning knob (ADR-035): one number, applied as
    // request = limit. The operator derives the JVM heap from it. An override
    // was already bounds-checked by the day-2 guards above; preset values are
    // in range by construction (asserted in tests).
    let mem = ov.memory.unwrap_or_else(|| s.mem.to_string());
    // A tiered deployment's hot pool keeps its tier rules on a save too
    // (ADR-077 amendment 1): the edit form does not know them.
    let tiered_save = existing.is_some()
        && existing
            .as_ref()
            .and_then(|o| o.metadata.annotations.as_ref())
            .is_some_and(|a| a.contains_key(crate::tiers::ANNOTATION));
    if tiered_save {
        crate::tiers::hot_save_check(replicas, &mem, &disk).map_err(anyhow::Error::msg)?;
    }

    // ADR-048 invariant 1 — NO implicit version change, ever. This function is
    // also the save path for an existing deployment (`POST /api/save_cluster`),
    // so a literal here means editing memory or ticking a monitor rewrites the
    // version and the operator starts a rolling upgrade nobody asked for and
    // that cannot be undone (it rejects downgrades). An existing CR therefore
    // re-applies the versions it already runs; only a genuinely new one gets
    // `DEFAULT_VERSION`. The version moves via `upgrade_cluster()` alone.
    let (mut node_version, mut dash_version) = versions_of(existing.as_ref().map(|o| &o.data));
    // A version chosen in the create wizard applies to a NEW deployment only.
    // On an existing CR the request is ignored on purpose: changing the version
    // through this path is the very bug invariant 1 forbids, and the supported
    // way to move it is the upgrade operation, which pre-flights first.
    if existing.is_none() {
        // Already validated above, before anything was written.
        if let Some(v) = ov
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            node_version = v.to_string();
            dash_version = v.to_string();
        }
    }

    let mut general = serde_json::json!({
        "serviceName": name,
        "version": node_version,
        "httpPort": 9200,
        "setVMMaxMapCount": true,
    });
    let zones = zones_for_apply(existing.as_ref().map(|o| &o.data), ov.zones);
    let additional = zoned_additional_config(ov.additional_config, zones);
    if !additional.is_empty() {
        general["additionalConfig"] = serde_json::Value::Object(additional);
    }

    // #46 (ADR-063): a NEW deployment's Dashboards is held at zero replicas
    // until the cluster has settled — its first saved-objects migration must
    // not run against a cluster that is still allocating. The zero does not
    // survive the operator's first write, so `watch_new_dashboards_hold` and
    // the sampler enforce it. A save of an existing deployment re-applies the
    // replicas and the hold annotation exactly as the CR stores them: a save
    // never moves Dashboards replicas, so it can neither start a held
    // Dashboards early nor stop a running one.
    //
    // ADR-077 amendment 4: the replicas the person asks for are recorded on
    // the CR (`LABEL_DASHBOARDS_REPLICAS`); the release starts that many,
    // and a save with no hold on writes it.
    let dashboards_recorded = ov.dashboards_replicas.or_else(|| {
        dashboards_recorded_of(
            existing
                .as_ref()
                .and_then(|o| o.metadata.annotations.as_ref()),
        )
    });
    let dashboards_desired = dashboards_recorded.unwrap_or(1);
    let (dashboards_hold, dashboards_replicas) = match existing.as_ref() {
        None => (Some(DASHBOARDS_HOLD_FIRST_BOOT.to_string()), 0),
        Some(o) => {
            let hold = dashboards_hold_of(o.metadata.annotations.as_ref());
            let stored = dashboards_replicas_of(&o.data);
            let replicas =
                dashboards_replicas_for_apply(stored, hold.is_some(), dashboards_recorded);
            (hold, replicas)
        }
    };

    let mut annotations = serde_json::Map::new();
    if let Some(reason) = &dashboards_hold {
        annotations.insert(
            LABEL_DASHBOARDS_HOLD.to_string(),
            serde_json::Value::String(reason.clone()),
        );
    }
    // Carried through every apply like the retention keys below: omitted, the
    // server-side apply would prune it. Only written once it says more than
    // the default of 1, so a deployment that never asked keeps its bytes.
    if dashboards_desired != 1
        || existing
            .as_ref()
            .and_then(|o| o.metadata.annotations.as_ref())
            .is_some_and(|a| a.contains_key(LABEL_DASHBOARDS_REPLICAS))
    {
        annotations.insert(
            LABEL_DASHBOARDS_REPLICAS.to_string(),
            serde_json::Value::String(dashboards_desired.to_string()),
        );
    }
    if !ov.monitors.is_empty() {
        annotations.insert(
            LABEL_MONITORS.to_string(),
            serde_json::Value::String(ov.monitors.join(",")),
        );
    }
    // ADR-062: carried through every apply. This manifest is server-side
    // applied by one field manager, so omitting the key would prune it — the
    // same trap the additionalConfig round-trip avoids. A save that does not
    // name a value re-applies what the CR already says.
    let carried = |key: &str| {
        existing
            .as_ref()
            .and_then(|o| o.metadata.annotations.as_ref())
            .and_then(|a| a.get(key))
            .cloned()
    };
    let (retention, source) = match ov.retention {
        Some((days, src)) => (
            Some(crate::retention::render_age(days)),
            Some(src.as_str().to_string()),
        ),
        None => (
            carried(crate::retention::ANNOTATION),
            carried(crate::retention::SOURCE_ANNOTATION),
        ),
    };
    for (key, value) in [
        (crate::retention::ANNOTATION, retention),
        (crate::retention::SOURCE_ANNOTATION, source),
    ] {
        if let Some(v) = value {
            annotations.insert(key.to_string(), serde_json::Value::String(v));
        }
    }

    // ADR-077 amendment 1: a new tiered deployment stamps its lifecycle, and
    // the lifecycle's total IS its retention (an override: the installation
    // default must never flatten it). Every later apply carries the tiers key
    // like the retention keys above — omitting it would prune it, and the
    // deployment would quietly read as untiered.
    let new_tiers = if existing.is_none() { ov.tiers } else { None };
    match &new_tiers {
        Some((_, lifecycle)) => {
            for (key, value) in tier_annotations(lifecycle) {
                annotations.insert(key.to_string(), serde_json::Value::String(value));
            }
        }
        None => {
            if let Some(v) = carried(crate::tiers::ANNOTATION) {
                annotations.insert(
                    crate::tiers::ANNOTATION.to_string(),
                    serde_json::Value::String(v),
                );
            }
        }
    }

    // Ownership is stamped at creation, in the same apply as the spec, so a CR
    // can never exist without an owner: `Scope::owns` reads exactly this label
    // back, and `list_clusters` selects on it.
    let mut labels = dep.owner_labels();
    labels.insert(LABEL_SIZE.to_string(), size.to_string());
    labels.insert(LABEL_PURPOSE.to_string(), purpose.to_string());

    let before = existing_topology.clone();
    // Amendment 4: a dedicated pool's disk obeys the hot pool's resize
    // guard; the StorageClass is asked only when one grows.
    let sc_allows = if dedicated_disk_grows(before.as_ref(), &ov.dedicated) {
        crate::bootstrap::deployment_sc_allows_expansion(&client).await?
    } else {
        None
    };
    dedicated_disk_check(before.as_ref(), &ov.dedicated, sc_allows)?;
    let topology = topology_for_apply(
        existing_topology,
        new_tiers.as_ref().map(|(set, _)| set),
        replicas,
        &disk,
        &mem,
        (s.cpu_req, s.cpu_lim),
        zones,
        name,
        &ov.cpu,
        &ov.dedicated,
    )?;
    let (dash_cpu, dash_cpu_limit) =
        dashboards_cpu_for_apply(existing.as_ref().map(|o| &o.data), &ov.cpu);
    let (dash_mem, dash_mem_limit) = dashboards_memory_for_apply(
        existing.as_ref().map(|o| &o.data),
        ov.dashboards_memory.as_deref(),
    );
    // The fit (ADR-077 amendment 3): the pods this apply starts must fit
    // what the servers have free, less the system's margin — refused here,
    // before the CR moves, rather than left Pending mid-roll. An admin's
    // only (`ov.fit`); a save gives back what the pools it rolls hold.
    if ov.fit {
        let (mut pods, back) = topology.demand(before.as_ref(), zones > 1);
        // A new deployment's Dashboards is held at 0 until first boot and
        // then started: its desired pods are counted now. A CR without a
        // Dashboards CPU or memory runs with the carried one: unchanged.
        // The replicas counted are the ones that run (or will, once a hold
        // is released): a CR nobody sized keeps the replicas it stores.
        let runs = |held: bool, stored: i64, desired: u32| {
            if held {
                desired
            } else {
                u32::try_from(stored.max(0)).unwrap_or(u32::MAX)
            }
        };
        let dash_now = DashboardsRes {
            cpu: dash_cpu.clone(),
            memory: dash_mem.clone(),
            replicas: runs(
                dashboards_hold.is_some(),
                dashboards_replicas,
                dashboards_desired,
            ),
        };
        let dash_before = existing.as_ref().map(|o| DashboardsRes {
            cpu: dashboards_cpu_of(&o.data).map_or_else(|| dash_cpu.clone(), |c| c.0),
            memory: dashboards_memory_of(&o.data).map_or_else(|| dash_mem.clone(), |m| m.0),
            replicas: runs(
                dashboards_hold_of(o.metadata.annotations.as_ref()).is_some(),
                dashboards_replicas_of(&o.data),
                dashboards_desired_of(o.metadata.annotations.as_ref()),
            ),
        });
        pods.extend(dashboards_demand(&dash_now, dash_before.as_ref()));
        if !pods.is_empty() {
            let rooms = crate::capacity::cluster_rooms().await;
            let given = if back.is_empty() {
                Ok(BTreeMap::new())
            } else {
                own_requests(&client, dep, &back).await
            };
            match (rooms, given) {
                (Ok(rooms), Ok(given)) => {
                    crate::capacity::fit(&crate::capacity::with_give_back(&rooms, &given), &pods)?
                }
                (Err(e), _) | (_, Err(e)) => {
                    tracing::warn!("fit skipped for {name}: {e:#}")
                }
            }
        }
    }
    let mut spec = cluster_spec(
        name,
        general,
        dashboards_spec(
            &dash_version,
            dashboards_replicas,
            (&dash_cpu, &dash_cpu_limit),
            (&dash_mem, &dash_mem_limit),
        ),
        topology.render(&node_persistence(longhorn_sc)),
    );
    carry_restart_stamps(&mut spec, existing.as_ref().map(|o| &o.data));
    let manifest = serde_json::json!({
        "apiVersion": "opensearch.org/v1",
        "kind": "OpenSearchCluster",
        "metadata": {
            "name": name,
            "namespace": dep.namespace(),
            "labels": labels,
            "annotations": annotations
        },
        "spec": spec
    });
    os_api(&client, dep)
        .patch(name, &pp, &Patch::Apply(&manifest))
        .await
        .context("applying OpenSearchCluster CR")?;
    if existing.is_none() {
        tokio::spawn(watch_new_dashboards_hold(
            dep.namespace().to_string(),
            name.to_string(),
        ));
    }

    // Public dashboards ingress at <name>.<base_domain> — ingress mode only
    // (ADR-027). In portforward mode no Ingress exists and the UI hands out a
    // kubectl port-forward command instead.
    let access = crate::access::get().await?;
    ensure_dashboards_ingress(&client, &access, dep).await?;
    ensure_opensearch_ingress(&client, &access, dep).await?;
    // The Mesh is optional and another component's: its route failing must
    // not fail a create.
    if let Err(e) = ensure_mesh_ingress(&client, &access, dep).await {
        tracing::warn!("mesh route for {}: {e:#}", dep.name());
    }
    Ok(())
}

/// `spec` of the OpenSearchCluster as `create_cluster` applies it. Pure, so
/// what every apply carries is testable without a cluster.
///
/// `create_cluster` is the create AND the save path, and its manifest is
/// server-side applied whole, so whatever is here reaches an existing CR on
/// its next save — the same apply that carries a replica change (#161).
fn cluster_spec(
    name: &str,
    general: serde_json::Value,
    dashboards: serde_json::Value,
    node_pools: Vec<serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "general": general,
        "security": {
            // TLS generate:true is REQUIRED or the operator never initializes
            // security and the node hangs at "Security not initialized".
            "tls": { "transport": { "generate": true }, "http": { "generate": true } },
            "config": { "adminCredentialsSecret": { "name": admin_secret_name(name) } }
        },
        // #161: the operator drains a node (allocation exclusion, wait until
        // it holds no shard, then shrink the StatefulSet) on scale-down ONLY
        // when `smartScaler` is on. The CRD default never applies, because
        // it sits inside `confMgmt` and an absent object is not defaulted —
        // without this the highest-ordinal node is deleted with its shards.
        // `general.drainDataNodes` is a different switch: it drains on
        // rolling restarts and upgrades, and is deliberately left off.
        "confMgmt": { "smartScaler": true },
        "dashboards": dashboards,
        "nodePools": node_pools
    })
}

/// Render the dashboards Ingress manifest for one deployment (pure — testable
/// without a cluster). When the access config names a TLS secret (issue #54),
/// a `spec.tls` block terminates TLS with that client-provided certificate;
/// otherwise the spec is byte-identical to the historical one (edge/controller
/// default TLS — regression-free default path).
fn dashboards_ingress_manifest(
    access: &crate::access::AccessConfig,
    dep: &Deployment,
    host: &str,
    allow: &[String],
) -> serde_json::Value {
    let name = dep.name();
    let ing_name = format!("{name}-dashboards");
    let backend = serde_json::json!({
        "service": { "name": format!("{name}-dashboards"), "port": { "number": 5601 } }
    });
    let rule = |h: &str| {
        serde_json::json!({
            "host": h,
            "http": { "paths": [{ "path": "/", "pathType": "Prefix", "backend": backend }]}
        })
    };
    // Both the historical short host and the explicit `-dashboard` one. Adding
    // rather than renaming: the short host is what SSO redirect URIs were
    // registered with (ADR-045).
    let mut hosts = vec![host.to_string()];
    if let Some(alias) = access.dashboard_alias_host(name) {
        if alias != host {
            hosts.push(alias);
        }
    }
    let mut spec = serde_json::json!({
        "ingressClassName": access.ingress_class,
        "rules": hosts.iter().map(|h| rule(h)).collect::<Vec<_>>()
    });
    let tls_secret = access.tls_secret.trim();
    if !tls_secret.is_empty() {
        spec["tls"] = serde_json::json!([{ "hosts": hosts, "secretName": tls_secret }]);
    }
    serde_json::json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "Ingress",
        "metadata": {
            "name": ing_name,
            "namespace": dep.namespace(),
            "labels": dep.owner_labels(),
            "annotations": ip_allow_annotations(dep, allow),
        },
        "spec": spec
    })
}

/// Router annotation attaching the allow-list middleware, or an empty map when
/// the deployment has no list — the default, which leaves the route open.
fn ip_allow_annotations(dep: &Deployment, allow: &[String]) -> serde_json::Value {
    let name = dep.name();
    if allow.is_empty() {
        return serde_json::json!({});
    }
    serde_json::json!({
        "traefik.ingress.kubernetes.io/router.middlewares":
            format!("{}-{name}-ipallow@kubernetescrd", dep.namespace())
    })
}

/// Apply the dashboards Ingress for one deployment per the access config
/// (no-op in portforward mode). Called at create time and again for every
/// existing deployment when access settings switch to ingress mode.
pub async fn ensure_dashboards_ingress(
    client: &Client,
    access: &crate::access::AccessConfig,
    dep: &Deployment,
) -> Result<()> {
    let Some(host) = access.dashboard_host(dep.name()) else {
        return Ok(());
    };
    let allow = ip_allow_list(dep).await;
    ensure_ip_allow_middleware(client, dep, &allow).await;
    let ing_name = format!("{}-dashboards", dep.name());
    let ingress = dashboards_ingress_manifest(access, dep, &host, &allow);
    ingress_api(client, dep.namespace())
        .patch(
            &ing_name,
            &PatchParams::apply("veloxsearch").force(),
            &Patch::Apply(&ingress),
        )
        .await
        .context("applying dashboards ingress")?;
    Ok(())
}

/// Render the OpenSearch **API** Ingress (pure — testable without a cluster).
///
/// Separate from the Dashboards route because it is a different audience: this
/// is what a client library, an agent outside the cluster, or a direct `_bulk`
/// writer targets. It is authenticated by OpenSearch's own security plugin, so
/// unlike Cortex or Alertmanager it is not an open surface — but it is the
/// cluster's full admin API, which is why it gets its own explicitly-named host
/// rather than sharing one with the UI.
///
/// The backend speaks **HTTPS with the operator's internal CA**, which no
/// ingress controller trusts by default. Both controller-specific ways of
/// saying "the backend is HTTPS, do not verify it" are set: Traefik reads the
/// `serversscheme`/`serverstransport` pair (the transport itself is a separate
/// object, `opensearch_transport_manifest`), nginx reads `backend-protocol`.
/// A controller that understands neither ignores both annotations, and the
/// route then fails its TLS handshake rather than silently serving plaintext.
fn opensearch_ingress_manifest(
    access: &crate::access::AccessConfig,
    dep: &Deployment,
    host: &str,
    allow: &[String],
) -> serde_json::Value {
    let name = dep.name();
    let ing_name = format!("{name}-opensearch");
    let mut annotations = serde_json::json!({
        "traefik.ingress.kubernetes.io/service.serversscheme": "https",
        "traefik.ingress.kubernetes.io/service.serverstransport":
            format!("{}-{name}-opensearch@kubernetescrd", dep.namespace()),
        "nginx.ingress.kubernetes.io/backend-protocol": "HTTPS",
    });
    if let Some(m) = ip_allow_annotations(dep, allow).as_object() {
        for (k, v) in m {
            annotations[k] = v.clone();
        }
    }
    let mut spec = serde_json::json!({
        "ingressClassName": access.ingress_class,
        "rules": [{
            "host": host,
            "http": { "paths": [{
                "path": "/", "pathType": "Prefix",
                "backend": { "service": { "name": name, "port": { "number": 9200 } } }
            }]}
        }]
    });
    let tls_secret = access.tls_secret.trim();
    if !tls_secret.is_empty() {
        spec["tls"] = serde_json::json!([{ "hosts": [host], "secretName": tls_secret }]);
    }
    serde_json::json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "Ingress",
        "metadata": {
            "name": ing_name,
            "namespace": dep.namespace(),
            "annotations": annotations
        },
        "spec": spec
    })
}

/// Create or remove the allow-list middleware to match the deployment's list.
///
/// Best-effort in both directions: on a cluster without Traefik's CRDs the
/// middleware never exists, and the annotation referencing it is inert. That is
/// a real limitation and it is named in the UI rather than hidden.
async fn ensure_ip_allow_middleware(client: &Client, dep: &Deployment, allow: &[String]) {
    let name = dep.name();
    let mw = format!("{name}-ipallow");
    if allow.is_empty() {
        delete_dynamic(
            client,
            "traefik.io",
            "v1alpha1",
            "Middleware",
            Some(dep.namespace()),
            &mw,
        )
        .await;
        return;
    }
    if let Err(e) = apply_dynamic(
        client,
        "traefik.io",
        "v1alpha1",
        "Middleware",
        Some(dep.namespace()),
        &mw,
        &ip_allow_middleware_manifest(dep, allow),
    )
    .await
    {
        tracing::warn!("ip allow-list for {name}: middleware not applied: {e:#}");
    }
}

/// Traefik-native route for the OpenSearch API.
///
/// A plain `Ingress` with `service.serversscheme`/`service.serverstransport`
/// annotations is the portable way to say "this backend is HTTPS, do not verify
/// it" — and on Traefik 3.7.4 it does not work: the router comes up and every
/// request answers 502, because the transport is never applied and the default
/// one rejects the operator's CA. The same backend behind an `IngressRoute`
/// naming the transport explicitly answers immediately. Measured, both ways, on
/// the live cluster.
///
/// So Traefik gets its own object and every other controller keeps the plain
/// Ingress. Two shapes for one route is worse than one — but silently serving
/// 502 on the endpoint we tell customers to send data to is worse still.
fn opensearch_route_manifest(
    access: &crate::access::AccessConfig,
    dep: &Deployment,
    host: &str,
    allow: &[String],
) -> serde_json::Value {
    let name = dep.name();
    let mut service = serde_json::json!({
        "name": name, "port": 9200, "scheme": "https",
        "serversTransport": format!("{name}-opensearch"),
    });
    if service["serversTransport"].is_null() {
        service.as_object_mut().unwrap().remove("serversTransport");
    }
    let mut route = serde_json::json!({
        "match": format!("Host(`{host}`)"),
        "kind": "Rule",
        "services": [service],
    });
    if !allow.is_empty() {
        route["middlewares"] = serde_json::json!([{ "name": format!("{name}-ipallow"), "namespace": dep.namespace() }]);
    }
    let mut spec = serde_json::json!({
        "entryPoints": ["websecure"],
        "routes": [route],
    });
    let tls_secret = access.tls_secret.trim();
    if !tls_secret.is_empty() {
        spec["tls"] = serde_json::json!({ "secretName": tls_secret });
    }
    serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "IngressRoute",
        "metadata": { "name": format!("{name}-opensearch"), "namespace": dep.namespace() },
        "spec": spec
    })
}

/// Traefik `ServersTransport` telling it not to verify the operator's CA.
///
/// Only meaningful on Traefik; applied best-effort so a cluster running another
/// controller (or one without the CRD) is not blocked by its absence.
fn opensearch_transport_manifest(dep: &Deployment) -> serde_json::Value {
    let name = dep.name();
    serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "ServersTransport",
        "metadata": { "name": format!("{name}-opensearch"), "namespace": dep.namespace() },
        "spec": { "insecureSkipVerify": true }
    })
}

/// Apply the OpenSearch API Ingress per the access config (no-op in
/// port-forward mode).
pub async fn ensure_opensearch_ingress(
    client: &Client,
    access: &crate::access::AccessConfig,
    dep: &Deployment,
) -> Result<()> {
    let name = dep.name();
    let Some(host) = access.opensearch_host(name) else {
        return Ok(());
    };
    if access.ingress_class == "traefik" {
        // Best-effort: without it Traefik refuses the backend handshake, but a
        // failure here must not block the rest of a create.
        if let Err(e) = apply_dynamic(
            client,
            "traefik.io",
            "v1alpha1",
            "ServersTransport",
            Some(dep.namespace()),
            &format!("{name}-opensearch"),
            &opensearch_transport_manifest(dep),
        )
        .await
        {
            tracing::warn!("opensearch route for {name}: ServersTransport not applied: {e:#}");
        }
    }
    let allow = ip_allow_list(dep).await;
    ensure_ip_allow_middleware(client, dep, &allow).await;
    let ing_name = format!("{name}-opensearch");

    if access.ingress_class == "traefik" {
        // Traefik path: its own route object, and no plain Ingress for the same
        // host — two routers on one host is an ambiguity nobody wants to debug.
        let _ = ingress_api(client, dep.namespace())
            .delete(&ing_name, &DeleteParams::default())
            .await;
        apply_dynamic(
            client,
            "traefik.io",
            "v1alpha1",
            "IngressRoute",
            Some(dep.namespace()),
            &ing_name,
            &opensearch_route_manifest(access, dep, &host, &allow),
        )
        .await
        .context("applying opensearch route")?;
        return Ok(());
    }

    let ingress = opensearch_ingress_manifest(access, dep, &host, &allow);
    ingress_api(client, dep.namespace())
        .patch(
            &ing_name,
            &PatchParams::apply("veloxsearch").force(),
            &Patch::Apply(&ingress),
        )
        .await
        .context("applying opensearch ingress")?;
    Ok(())
}

/// Name of the Mesh agent-face route of a deployment, in the Mesh's namespace.
fn mesh_route_name(dep: &Deployment) -> String {
    format!("{}-mesh", dep.name())
}

/// The annotation that says which deployment a Mesh route serves. The route
/// lives in the MESH's namespace (an Ingress backend must be a Service of
/// its own namespace), not the deployment's, so the owner is written down and
/// checked before a delete — two tenants' deployments may share a name.
const MESH_ROUTE_FOR: &str = "veloxsearch.ai/mesh-route-for";

fn mesh_route_owner(dep: &Deployment) -> String {
    format!("{}/{}", dep.namespace(), dep.name())
}

/// Render the deployment's **Velox Mesh agent face** route (pure): host
/// `<name>-mesh.<domain>` (ADR-072 amendment 4), only `/v1` (enrol + OpAMP)
/// and `/healthz` (the settings screen's probe) — the console face
/// `/api/mesh/*` is never routed, it is the core's alone (deploy/mesh/
/// mesh.yaml). HTTPS only: on Traefik the router binds to `websecure` and
/// nothing else, so a mistyped `http://` fails instead of sending a token in
/// clear; other controllers redirect to TLS when a Secret is set. A plain
/// Ingress, not an IngressRoute: the Mesh's backend is plain HTTP, which is
/// the case a plain Ingress handles on every controller.
fn mesh_ingress_manifest(
    access: &crate::access::AccessConfig,
    dep: &Deployment,
    host: &str,
    (service, namespace, port): (&str, &str, u16),
) -> serde_json::Value {
    let backend = serde_json::json!({ "service": { "name": service, "port": { "number": port } } });
    let mut spec = serde_json::json!({
        "ingressClassName": access.ingress_class,
        "rules": [{
            "host": host,
            "http": { "paths": [
                { "path": "/v1", "pathType": "Prefix", "backend": backend },
                { "path": "/healthz", "pathType": "Exact", "backend": backend },
            ]}
        }]
    });
    let tls_secret = access.tls_secret.trim();
    if !tls_secret.is_empty() {
        spec["tls"] = serde_json::json!([{ "hosts": [host], "secretName": tls_secret }]);
    }
    serde_json::json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "Ingress",
        "metadata": {
            "name": mesh_route_name(dep),
            "namespace": namespace,
            "labels": dep.owner_labels(),
            "annotations": {
                MESH_ROUTE_FOR: mesh_route_owner(dep),
                "traefik.ingress.kubernetes.io/router.entrypoints": "websecure",
                "traefik.ingress.kubernetes.io/router.tls": "true",
            },
        },
        "spec": spec
    })
}

/// Apply the deployment's Mesh route per the access config. A no-op on
/// port-forward, without a Mesh, or with a Mesh the core does not reach as
/// an in-cluster Service (`mesh::in_cluster_service`) — the settings screen
/// then offers no derived Mesh endpoint either, so nothing points at a route
/// that does not exist.
pub async fn ensure_mesh_ingress(
    client: &Client,
    access: &crate::access::AccessConfig,
    dep: &Deployment,
) -> Result<()> {
    let Some(host) = access.mesh_host(dep.name()) else {
        return Ok(());
    };
    let Some((svc, ns, port)) =
        crate::mesh::configured_url().and_then(|u| crate::mesh::in_cluster_service(&u))
    else {
        return Ok(());
    };
    let ingress = mesh_ingress_manifest(access, dep, &host, (&svc, &ns, port));
    ingress_api(client, &ns)
        .patch(
            &mesh_route_name(dep),
            &PatchParams::apply("veloxsearch").force(),
            &Patch::Apply(&ingress),
        )
        .await
        .context("applying the Velox Mesh route")?;
    Ok(())
}

/// Remove the deployment's Mesh route — only if it is this deployment's
/// (the owner annotation), since it lives in a namespace other deployments'
/// routes share.
async fn delete_mesh_ingress(client: &Client, dep: &Deployment) {
    let Some((_, ns, _)) =
        crate::mesh::configured_url().and_then(|u| crate::mesh::in_cluster_service(&u))
    else {
        return;
    };
    let api = ingress_api(client, &ns);
    let name = mesh_route_name(dep);
    let Ok(Some(obj)) = api.get_opt(&name).await else {
        return;
    };
    if annotation_value(&obj, MESH_ROUTE_FOR).as_deref() == Some(mesh_route_owner(dep).as_str()) {
        let _ = api.delete(&name, &DeleteParams::default()).await;
    }
}

/// The installed Mesh's service token (ADR-072 amendment 5): `Some` when the
/// Service and the Secret's `service-token` both exist in the Mesh's
/// namespace, `None` when either is missing, `Err` on an API failure.
pub async fn installed_mesh_token() -> Result<Option<String>> {
    use crate::mesh::{MESH_NAME, MESH_NAMESPACE};
    let client = client().await?;
    let svcs: Api<k8s_openapi::api::core::v1::Service> =
        Api::namespaced(client.clone(), MESH_NAMESPACE);
    if svcs.get_opt(MESH_NAME).await?.is_none() {
        return Ok(None);
    }
    let secrets: Api<Secret> = Api::namespaced(client, MESH_NAMESPACE);
    Ok(secrets.get_opt(MESH_NAME).await?.and_then(|s| {
        s.data
            .and_then(|d| {
                d.get("service-token")
                    .map(|b| String::from_utf8_lossy(&b.0).trim().to_string())
            })
            .filter(|t| !t.is_empty())
    }))
}

fn random_hex32() -> Result<String> {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf)
        .map_err(|e| anyhow::anyhow!("OS CSPRNG (getrandom) unavailable: {e}"))?;
    Ok(hex::encode(buf))
}

/// Install (or reapply) the Velox Mesh from the console (ADR-072 amendment
/// 5): deploy/mesh/mesh.yaml's steps, in order, done by the core.
///
/// 1. The namespace, from the manifest (`restricted`).
/// 2. Secret `velox-mesh`: an existing one is KEPT — its database password
///    and service token are what the running Mesh and its agents use — and
///    a missing key is generated.
/// 3. The role and database on the installation's Postgres, with the
///    Secret's password (`db::ensure_mesh_database`; never drops data).
/// 4. The ServiceAccount, Deployment and Service, server-side applied —
///    a reapply is an upgrade to the image this core names.
///
/// Then the caller rediscovers the Mesh and backfills each deployment's
/// route. Nothing outside `velox-mesh` is written except the database.
pub async fn install_mesh(image: Option<&str>) -> Result<()> {
    use crate::mesh::{MESH_NAME, MESH_NAMESPACE};
    let client = client().await?;
    let docs = crate::mesh::mesh_objects(image)?;
    let (ns_docs, rest): (Vec<_>, Vec<_>) =
        docs.into_iter().partition(|d| d["kind"] == "Namespace");
    for d in &ns_docs {
        apply_dynamic(&client, "", "v1", "Namespace", None, MESH_NAMESPACE, d)
            .await
            .context("applying the velox-mesh namespace")?;
    }

    let secrets: Api<Secret> = Api::namespaced(client.clone(), MESH_NAMESPACE);
    let existing = secrets.get_opt(MESH_NAME).await?;
    let key = |k: &str| {
        existing
            .as_ref()
            .and_then(|s| s.data.as_ref())
            .and_then(|d| d.get(k))
            .map(|b| String::from_utf8_lossy(&b.0).trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let password = match key("pg-url").and_then(|u| crate::mesh::password_of_pg_url(&u)) {
        Some(pw) => pw,
        None => random_hex32()?,
    };
    let token = match key("service-token") {
        Some(t) => t,
        None => random_hex32()?,
    };
    crate::db::ensure_mesh_database(&password)
        .await
        .context("provisioning the Mesh's database")?;
    let secret = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": MESH_NAME,
            "namespace": MESH_NAMESPACE,
            "labels": { "app": MESH_NAME, "app.kubernetes.io/managed-by": "veloxsearch" },
        },
        "type": "Opaque",
        "stringData": {
            "pg-url": crate::mesh::mesh_pg_url(ns(), &password),
            "service-token": token,
        }
    });
    secrets
        .patch(
            MESH_NAME,
            &PatchParams::apply("veloxsearch").force(),
            &Patch::Apply(&secret),
        )
        .await
        .context("writing Secret velox-mesh")?;

    for d in &rest {
        let kind = d["kind"].as_str().unwrap_or_default();
        let name = d["metadata"]["name"].as_str().unwrap_or_default();
        let (group, version) = match kind {
            "Deployment" => ("apps", "v1"),
            "ServiceAccount" | "Service" => ("", "v1"),
            other => anyhow::bail!(
                "deploy/mesh/mesh.yaml carries a {other} the installer does not apply"
            ),
        };
        apply_dynamic(&client, group, version, kind, Some(MESH_NAMESPACE), name, d).await?;
    }
    Ok(())
}

/// Uninstall the Velox Mesh (ADR-072 amendment 5): its workload and every
/// deployment's agent-face route go; the namespace stays (install.yaml owns
/// it). With `purge`, its data goes too — Secret, database and role, which
/// forgets every agent, policy and token; without it a later install picks
/// the same database back up with the same Secret. Agents in the field stop
/// checking in either way and keep the configuration they last applied.
pub async fn uninstall_mesh(purge: bool) -> Result<()> {
    use crate::mesh::{MESH_NAME, MESH_NAMESPACE};
    let client = client().await?;
    for (group, kind) in [
        ("apps", "Deployment"),
        ("", "Service"),
        ("", "ServiceAccount"),
    ] {
        delete_dynamic(&client, group, "v1", kind, Some(MESH_NAMESPACE), MESH_NAME).await;
    }
    let ingresses = ingress_api(&client, MESH_NAMESPACE);
    for ing in ingresses.list(&ListParams::default()).await?.items {
        if annotation_value(&ing, MESH_ROUTE_FOR).is_some() {
            if let Some(name) = ing.metadata.name.as_deref() {
                let _ = ingresses.delete(name, &DeleteParams::default()).await;
            }
        }
    }
    if purge {
        crate::db::drop_mesh_database()
            .await
            .context("dropping the Mesh's database")?;
        let secrets: Api<Secret> = Api::namespaced(client, MESH_NAMESPACE);
        match secrets.delete(MESH_NAME, &DeleteParams::default()).await {
            Ok(_) => {}
            Err(kube::Error::Api(ae)) if ae.code == 404 => {}
            Err(e) => return Err(e).context("deleting Secret velox-mesh"),
        }
    }
    Ok(())
}

/// Light PEM sanity check for a client-injected cert/key pair (issue #54):
/// both halves present and carrying the right PEM markers. Full chain/key
/// matching is the ingress controller's job — this only catches swapped or
/// truncated pastes before they land in a Secret.
pub fn validate_tls_pem(cert: &str, key: &str) -> Result<()> {
    if !cert.contains("-----BEGIN CERTIFICATE-----") {
        bail!("certificate is not PEM (missing BEGIN CERTIFICATE)");
    }
    if !key.contains("PRIVATE KEY-----") {
        bail!("key is not PEM (missing BEGIN [RSA/EC] PRIVATE KEY)");
    }
    Ok(())
}

/// Create-or-update a `kubernetes.io/tls` Secret in the app namespace from
/// client-provided PEM material (issue #54). Server-side apply so re-pasting
/// a renewed certificate rotates it in place.
pub async fn ensure_tls_secret(
    client: &Client,
    secret_name: &str,
    cert_pem: &str,
    key_pem: &str,
) -> Result<()> {
    validate_tls_pem(cert_pem, key_pem)?;
    let secrets: Api<Secret> = Api::namespaced(client.clone(), ns());
    let secret = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": { "name": secret_name, "namespace": ns() },
        "type": "kubernetes.io/tls",
        "stringData": { "tls.crt": cert_pem, "tls.key": key_pem }
    });
    secrets
        .patch(
            secret_name,
            &PatchParams::apply("veloxsearch").force(),
            &Patch::Apply(&secret),
        )
        .await
        .context("applying dashboards TLS secret")?;
    Ok(())
}

/// Every deployment a scope owns, as resolved handles (cheap — no per-
/// deployment status calls). Returns [`Deployment`]s rather than names so a
/// caller that iterates them (the access-settings backfill, the metrics
/// sampler) cannot lose the ownership proof on the way.
pub async fn scoped_deployments(scope: &Scope) -> Result<Vec<Deployment>> {
    Ok(list_clusters(scope)
        .await?
        .into_iter()
        .filter_map(|o| {
            let name = o.metadata.name.clone()?;
            let namespace = o
                .metadata
                .namespace
                .clone()
                .unwrap_or_else(|| scope.write_namespace());
            scope.adopt(&name, located(&o, &namespace))
        })
        .collect())
}

/// Binding state of one data-volume PVC backing a deployment node (ADR-031).
#[derive(Clone, Debug, Default)]
pub struct PvcInfo {
    /// `status.phase` — "Bound" / "Pending" (empty only on a brand-new claim).
    pub phase: String,
    /// `status.capacity.storage` when bound, else the requested size, in bytes.
    pub capacity_bytes: u64,
    /// `spec.storageClassName` the claim pins, or "" when it rides the cluster
    /// default — the signal for whether capacity is enforced (#95).
    pub storage_class: String,
}

/// A Kubernetes storage Quantity ("10Gi" / "512Mi" / plain bytes) → bytes.
/// Reuses the memory-quantity parser (which yields MiB). 0 when unparseable.
fn quantity_bytes(q: &Quantity) -> u64 {
    parse_mem_mib(&q.0)
        .map(|mib| mib.saturating_mul(1024 * 1024))
        .unwrap_or(0)
}

/// The data-volume PVCs backing a deployment, keyed by PVC name so a node can
/// find its own volume (`data-<node.name>` — the operator's StatefulSet
/// volumeClaimTemplate is `data`, and an OpenSearch node's name is its pod name).
///
/// Best-effort: any error (no kube client, RBAC, list failure) degrades to an
/// empty map so the Overview shows the data-path `fs.data` meter rather than
/// failing — callers treat a present-but-not-"Bound" entry as Pending.
pub async fn data_pvcs(dep: &Deployment) -> BTreeMap<String, PvcInfo> {
    data_pvcs_in(dep.namespace(), dep.name()).await
}

/// The same listing, addressed by namespace + name. Private, and only reachable
/// from a caller that already resolved the deployment (`data_pvcs` above, or
/// `status_from`, which is handed an object the scope layer just listed).
async fn data_pvcs_in(namespace: &str, name: &str) -> BTreeMap<String, PvcInfo> {
    let mut out = BTreeMap::new();
    let Ok(client) = client().await else {
        return out;
    };
    let api: Api<PersistentVolumeClaim> = Api::namespaced(client, namespace);
    let Ok(list) = api.list(&ListParams::default()).await else {
        return out;
    };
    // The operator names every node-pool volume `data-<cluster>-<pool>-<ord>`;
    // scope to this deployment by that prefix (exact per-node lookup downstream
    // keeps a longer-named sibling deployment's PVCs from being misattributed).
    let prefix = format!("data-{name}-");
    for pvc in list {
        let Some(pvc_name) = pvc.metadata.name.clone() else {
            continue;
        };
        if !pvc_name.starts_with(&prefix) {
            continue;
        }
        let status = pvc.status.as_ref();
        let phase = status.and_then(|s| s.phase.clone()).unwrap_or_default();
        // Bound: real provisioned capacity. Otherwise fall back to the request.
        let cap = status
            .and_then(|s| s.capacity.as_ref())
            .and_then(|c| c.get("storage"))
            .or_else(|| {
                pvc.spec
                    .as_ref()
                    .and_then(|sp| sp.resources.as_ref())
                    .and_then(|r| r.requests.as_ref())
                    .and_then(|req| req.get("storage"))
            })
            .map(quantity_bytes)
            .unwrap_or(0);
        out.insert(
            pvc_name,
            PvcInfo {
                phase,
                capacity_bytes: cap,
                storage_class: pvc
                    .spec
                    .as_ref()
                    .and_then(|sp| sp.storage_class_name.clone())
                    .unwrap_or_default(),
            },
        );
    }
    out
}

/// Provisioner per StorageClass name, cluster-wide. Best-effort like the PVC
/// listing above: any error (no kube client, RBAC, list failure) degrades to
/// an empty map, and callers read an unknown class as enforced (#95).
pub async fn storage_class_provisioners() -> BTreeMap<String, String> {
    use k8s_openapi::api::storage::v1::StorageClass;
    let mut out = BTreeMap::new();
    let Ok(client) = client().await else {
        return out;
    };
    let api: Api<StorageClass> = Api::all(client);
    let Ok(list) = api.list(&ListParams::default()).await else {
        return out;
    };
    for sc in list {
        if let Some(name) = sc.metadata.name {
            out.insert(name, sc.provisioner);
        }
    }
    out
}

/// Every Secret this app creates for one deployment. Named in ONE place so a
/// delete cannot forget one: the ADR-045 auth Secrets were added to the create
/// path and not to the delete path, which left an identity provider's bind
/// password and the whole securityconfig behind after the deployment was gone
/// (found 2026-08-06 on the local k3s).
fn owned_secret_names(name: &str) -> [String; 5] {
    [
        admin_secret_name(name),
        // ADR-045: kibanaserver credentials, the securityconfig file set, and
        // the saved provider spec + its client secret / bind password.
        dashboards_secret_name(name),
        securityconfig_secret_name(name),
        auth_state_secret_name(name),
        // ADR-049: the S3 access key / secret key the keystore is built from.
        snapshot_secret_name(name),
    ]
}

/// The label the operator stamps on every PVC it creates for a deployment —
/// both the per-node `data-<name>-<pool>-<n>` claims and the single
/// `<name>-bootstrap-data` one. Selecting by label instead of by name prefix
/// catches both shapes and cannot misfire on a sibling deployment whose name
/// merely starts with the same characters.
const LABEL_OS_CLUSTER: &str = "opensearch.org/opensearch-cluster";

/// How long to wait for the operator to tear the StatefulSet down before
/// sweeping the PVCs. Measured at ~15s for a 3-node cluster on the local k3s;
/// double it and give up rather than block a background task forever.
const STS_GONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Delete the data volumes a deployment leaves behind.
///
/// StatefulSet `volumeClaimTemplates` PVCs carry **no ownerReference**, so the
/// Kubernetes garbage collector never touches them: deleting the CR (and with
/// it the StatefulSet) leaves every data volume Bound forever. Under Longhorn
/// each orphan keeps its slice of the *scheduling budget* reserved even though
/// the bytes are free, so a handful of create/delete cycles exhausts the pool
/// and the NEXT deployment comes up with zero replicas — `faulted` volume,
/// "No available disk candidates to create a new replica", and the pod stuck on
/// `AttachVolume.Attach failed ... volume is not ready for workloads`.
///
/// Found live 2026-08-12: 27 orphans from 11 deleted deployments held 135 GiB
/// of a 157 GiB budget, which broke provisioning outright. Same class of bug as
/// the ADR-045 Secrets that `owned_secret_names` now guards against.
///
/// **Ordering is load-bearing**: the StatefulSet must be gone first, or its
/// controller recreates each PVC as fast as we delete it.
///
/// Returns how many PVCs were deleted.
pub async fn delete_data_pvcs(dep: &Deployment) -> Result<usize> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let sts: Api<StatefulSet> = Api::namespaced(client.clone(), dep.namespace());
    let deadline = std::time::Instant::now() + STS_GONE_TIMEOUT;
    loop {
        // A list (not a get) because a deployment may have several node pools,
        // and any surviving one would recreate its claims.
        let lp = ListParams::default().labels(&format!("{LABEL_OS_CLUSTER}={name}"));
        match sts.list(&lp).await {
            Ok(l) if l.items.is_empty() => break,
            // A list failure here is not fatal on its own, but deleting PVCs
            // while a StatefulSet might still exist is: bail instead.
            Err(e) if std::time::Instant::now() >= deadline => {
                return Err(e).context("listing statefulsets before the PVC sweep");
            }
            Ok(_) if std::time::Instant::now() >= deadline => {
                anyhow::bail!("statefulsets for {name} still present after {STS_GONE_TIMEOUT:?}");
            }
            _ => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
        }
    }

    let pvcs: Api<PersistentVolumeClaim> = Api::namespaced(client, dep.namespace());
    let lp = ListParams::default().labels(&format!("{LABEL_OS_CLUSTER}={name}"));
    let list = pvcs.list(&lp).await.context("listing PVCs to delete")?;
    let dp = DeleteParams::default();
    let mut deleted = 0;
    for pvc in list {
        let Some(pvc_name) = pvc.metadata.name.as_deref() else {
            continue;
        };
        match pvcs.delete(pvc_name, &dp).await {
            Ok(_) => deleted += 1,
            Err(e) => tracing::warn!("could not delete PVC {pvc_name}: {e:#}"),
        }
    }
    Ok(deleted)
}

/// Delete a deployment and everything it owns: CR, dashboards ingress, every
/// Secret we created for it (admin + the ADR-045 auth set), its data volumes,
/// and any collection agents shipping to it (otherwise DaemonSets keep tailing
/// logs into a dead endpoint forever).
///
/// The PVC sweep runs detached because it must first wait for the operator to
/// tear the StatefulSet down (see `delete_data_pvcs`) — up to a couple of
/// minutes, which is far too long to hold the HTTP response open.
pub async fn delete_cluster(dep: &Deployment) -> Result<()> {
    delete_created_objects(dep).await?;
    for recipe in crate::recipes::RECIPES {
        let _ = crate::agents::remove_agent(dep, recipe).await;
    }
    // The deployment's fleet goes with it (ADR-072 §4): policies and tokens
    // dropped, agents unenrolled. Best-effort — the data path is already gone
    // and a Mesh that is down must not keep a deleted deployment half-alive.
    match crate::mesh::forget(dep).await {
        Ok(Some(f)) => tracing::info!("mesh forgot deployment {}: {f}", dep.name()),
        Ok(None) => {}
        Err(e) => tracing::warn!("mesh could not forget deployment {}: {e:#}", dep.name()),
    }
    Ok(())
}

// ───────────── restart on demand ───────────────────────────────────────────
//
// A deployment restart is a STAMP, not a pod delete. The stamp lands in the
// node pool's and Dashboards' `annotations`, which the operator copies into
// the pod templates (opensearch-k8s-operator 3.0 builders: `node.Annotations`
// into the StatefulSet template, `Dashboards.Annotations` into the
// Deployment's). A new template revision is exactly what a config change
// produces, so the operator's own RollingRestart reconciler takes it from
// there: one pod at a time, never below the cluster-manager quorum, waiting
// for each pod to be ready before the next. The same activity ladder the UI
// already shows for a config-driven restart (`restarting`) reports it, and
// the #96 wedge watch guards it. Deleting pods ourselves would bypass all of
// that.

/// Where the restart stamp lives, on `spec.nodePools[*].annotations` and on
/// `spec.dashboards.annotations`. An RFC 3339 instant: a new value is a new pod
/// template, and the value says when the last restart was asked for.
const RESTART_ANNOTATION: &str = "veloxsearch.ai/restarted-at";

/// The merge patch that asks for a rolling restart: every node pool and
/// Dashboards get `stamp`. `nodePools` is an atomic list in the CRD, so a
/// merge patch replaces it whole — the pools are copied from the CR as read
/// and only the annotation changes. `resourceVersion` makes it a
/// compare-and-swap: a save that lands between our read and this write turns
/// it into a 409 rather than writing back pools that are no longer current.
/// Pure, so the shape is tested without a cluster.
fn restart_patch(
    data: &serde_json::Value,
    resource_version: &str,
    stamp: &str,
) -> Result<serde_json::Value> {
    let pools = data
        .pointer("/spec/nodePools")
        .and_then(|p| p.as_array())
        .filter(|p| !p.is_empty())
        .context("the deployment has no node pool to restart")?;
    let pools: Vec<serde_json::Value> = pools
        .iter()
        .map(|pool| {
            let mut pool = pool.clone();
            if !pool.get("annotations").is_some_and(|a| a.is_object()) {
                pool["annotations"] = serde_json::json!({});
            }
            pool["annotations"][RESTART_ANNOTATION] = serde_json::json!(stamp);
            pool
        })
        .collect();
    Ok(serde_json::json!({
        "metadata": { "resourceVersion": resource_version },
        "spec": {
            "nodePools": pools,
            "dashboards": { "annotations": { RESTART_ANNOTATION: stamp } },
        }
    }))
}

/// Carry the last restart stamp through a save. `create_cluster` is also the
/// save path and server-side applies its manifest whole, so a stamp it does
/// not re-state is pruned — and pruning it is a new pod template, i.e. a
/// second rolling restart nobody asked for on the next unrelated save. The
/// same trap ADR-062's carried annotations avoid. Pure over the CR as read.
fn carry_restart_stamps(spec: &mut serde_json::Value, existing: Option<&serde_json::Value>) {
    let read = |ptr: &str| {
        existing
            .and_then(|d| d.pointer(ptr))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let key = RESTART_ANNOTATION.replace('/', "~1");
    // Per pool, matched by component (ADR-077): each pool's stamp is its own
    // pod template, so carrying one pool's onto another would restart it.
    let stamps: Vec<(String, String)> = existing
        .and_then(|d| d.pointer("/spec/nodePools"))
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let component = p.get("component")?.as_str()?;
            let stamp = p.pointer(&format!("/annotations/{key}"))?.as_str()?;
            Some((component.to_string(), stamp.to_string()))
        })
        .collect();
    for pool in spec
        .get_mut("nodePools")
        .and_then(|p| p.as_array_mut())
        .into_iter()
        .flatten()
    {
        let component = pool.get("component").and_then(|c| c.as_str());
        if let Some((_, stamp)) = stamps.iter().find(|(c, _)| Some(c.as_str()) == component) {
            // Into the pool's annotations, beside whatever else it carries:
            // replacing them would drop the rest, a new pod template too.
            if !pool.get("annotations").is_some_and(|a| a.is_object()) {
                pool["annotations"] = serde_json::json!({});
            }
            pool["annotations"][RESTART_ANNOTATION] = serde_json::json!(stamp);
        }
    }
    if let Some(stamp) = read(&format!("/spec/dashboards/annotations/{key}")) {
        if let Some(dash) = spec.get_mut("dashboards").filter(|d| d.is_object()) {
            dash["annotations"] = serde_json::json!({ RESTART_ANNOTATION: stamp });
        }
    }
}

/// A restart stamped less than this long ago refuses another. Between the
/// stamp and the operator rendering the new StatefulSet revision the activity
/// ladder still reads `idle` (found live: two clicks a few seconds apart both
/// passed the lock), so the lock alone would let a double click start a
/// second wave. Two minutes is well past the operator's reaction time and far
/// below how often anyone restarts on purpose.
const RESTART_DEBOUNCE_SECS: i64 = 120;

/// Seconds to wait before another restart may be asked for, given the stamp
/// the CR already carries; `None` when it may go now. An unreadable stamp
/// (hand-edited) never blocks. Pure, so the window is tested without a cluster.
fn restart_wait_secs(
    data: &serde_json::Value,
    now: k8s_openapi::chrono::DateTime<k8s_openapi::chrono::Utc>,
) -> Option<i64> {
    let key = RESTART_ANNOTATION.replace('/', "~1");
    // The newest stamp on any pool: a restart stamps them all, but a pool
    // added since carries none, and order says nothing (ADR-077).
    let last = data
        .pointer("/spec/nodePools")
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| p.pointer(&format!("/annotations/{key}"))?.as_str())
        .filter_map(|s| k8s_openapi::chrono::DateTime::parse_from_rfc3339(s).ok())
        .max()?;
    let age = (now - last.with_timezone(&k8s_openapi::chrono::Utc)).num_seconds();
    (age < RESTART_DEBOUNCE_SECS).then(|| RESTART_DEBOUNCE_SECS - age.max(0))
}

/// What a restart request came to.
#[derive(Debug, PartialEq, Eq)]
pub enum RestartOutcome {
    /// The stamp is on the CR; the operator takes it from here.
    Requested,
    /// A restart was asked for moments ago: retry after this many seconds.
    TooSoon(i64),
}

/// Ask the operator for a rolling restart of every node and of Dashboards.
/// Returns once the stamp is on the CR; progress is the activity ladder's
/// (`restarting`). Whether the deployment may restart now is the caller's
/// question (the API refuses while edits are locked); this refuses only a
/// repeat inside [`RESTART_DEBOUNCE_SECS`], which the lock cannot see yet.
pub async fn restart_cluster(dep: &Deployment) -> Result<RestartOutcome> {
    const ATTEMPTS: u32 = 5;
    let client = client().await?;
    ensure_namespace_exists(&client, dep.namespace()).await?;
    let api = os_api(&client, dep);
    let stamp = k8s_openapi::chrono::Utc::now()
        .to_rfc3339_opts(k8s_openapi::chrono::SecondsFormat::Secs, true);
    for attempt in 1..=ATTEMPTS {
        let obj = api
            .get(dep.name())
            .await
            .context("fetching the deployment to restart")?;
        if let Some(wait) = restart_wait_secs(&obj.data, k8s_openapi::chrono::Utc::now()) {
            return Ok(RestartOutcome::TooSoon(wait));
        }
        let rv = obj.metadata.resource_version.clone().unwrap_or_default();
        let patch = restart_patch(&obj.data, &rv, &stamp)?;
        match api
            .patch(dep.name(), &PatchParams::default(), &Patch::Merge(&patch))
            .await
        {
            Ok(_) => {
                tracing::info!("restart requested for {} ({stamp})", dep.name());
                return Ok(RestartOutcome::Requested);
            }
            // A save raced us: re-read and stamp the pools as they are now.
            Err(kube::Error::Api(e)) if e.code == 409 && attempt < ATTEMPTS => {
                tokio::time::sleep(std::time::Duration::from_millis(50 * u64::from(attempt))).await;
            }
            Err(e) => return Err(e).context("stamping the restart on the deployment"),
        }
    }
    bail!("the deployment kept changing while the restart was being requested; try again")
}

/// The deployment's Mesh settings (ADR-072 §5, amendment 2): the named
/// OpenSearch and Mesh endpoints its policies bind to, as one JSON document.
/// One annotation rather than one per endpoint because the lists are edited
/// and validated as a whole, and a merge patch replaces the whole value.
const LABEL_MESH_SETTINGS: &str = "veloxsearch.ai/mesh-settings";
/// The pre-amendment scalars: one published OpenSearch host and one Mesh
/// URL. Read when the document is absent, so a deployment configured before
/// the lists existed keeps its addresses; cleared by the next save.
const LABEL_MESH_OS_HOST: &str = "veloxsearch.ai/mesh-os-host";
const LABEL_MESH_AGENT_URL: &str = "veloxsearch.ai/mesh-agent-url";

fn annotation_value(obj: &DynamicObject, key: &str) -> Option<String> {
    obj.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(key))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn annotation_patch_value(v: Option<&str>) -> serde_json::Value {
    match v.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => serde_json::Value::String(v.to_string()),
        None => serde_json::Value::Null,
    }
}

/// The deployment's Mesh settings, off its CR: the JSON document when there
/// is one, else the pre-amendment scalars read as one endpoint each. A
/// document that does not parse is an error, not an empty settings — an
/// empty answer would let a policy save fail with "no endpoint configured"
/// while the operator sees two on the screen.
pub async fn mesh_settings(dep: &Deployment) -> Result<crate::mesh::MeshSettings> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let obj = os_api(&client, dep)
        .get(name)
        .await
        .context("fetching cluster for mesh settings")?;
    let stored = match annotation_value(&obj, LABEL_MESH_SETTINGS) {
        Some(doc) => serde_json::from_str(&doc)
            .with_context(|| format!("the {LABEL_MESH_SETTINGS} annotation does not parse"))?,
        None => crate::mesh::MeshSettings::from_legacy(
            annotation_value(&obj, LABEL_MESH_OS_HOST),
            annotation_value(&obj, LABEL_MESH_AGENT_URL),
        ),
    };
    // The deployment's public routes, derived on every read (ADR-072
    // amendment 4). An access-config read failure is an error, not "no
    // routes": a policy bound to the route endpoint must not compile against
    // a list that silently lost it.
    let access = crate::access::get().await?;
    let mesh_routed = crate::mesh::configured_url()
        .and_then(|u| crate::mesh::in_cluster_service(&u))
        .is_some();
    Ok(crate::mesh::with_route_endpoints(
        stored,
        &access,
        name,
        mesh_routed,
    ))
}

/// The in-cluster address of the deployment's OpenSearch, in the shape an
/// endpoint takes — what the settings screen offers as a one-click endpoint
/// for hosts on a network that routes to the cluster. Not a default:
/// offered, never assumed (ADR-072 amendment 2).
pub fn in_cluster_os_host(dep: &Deployment) -> String {
    format!("{}.{}.svc", dep.name(), dep.namespace())
}

/// Write the deployment's Mesh settings: the document, and the two legacy
/// annotations removed so a later read cannot resurrect them. A merge patch
/// on `metadata` alone, like `set_otel_stack`, so it can never move a
/// version or clobber the spec.
pub async fn set_mesh_settings(dep: &Deployment, s: &crate::mesh::MeshSettings) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    // The derived route endpoints are never stored (ADR-072 amendment 4).
    let s = crate::mesh::without_route_endpoints(s.clone());
    let doc = serde_json::to_string(&s).context("serialising the Mesh settings")?;
    let patch = serde_json::json!({ "metadata": { "annotations": {
        LABEL_MESH_SETTINGS: doc,
        LABEL_MESH_OS_HOST: annotation_patch_value(None),
        LABEL_MESH_AGENT_URL: annotation_patch_value(None),
    } } });
    os_api(&client, dep)
        .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .context("patching mesh settings annotations")?;
    Ok(())
}

/// Everything `create_cluster` itself writes for a deployment — CR, routes,
/// Secrets — and the data volumes the operator claims for it. Not the
/// collection agents: those arrive later, from the deferred provisioning, and
/// `remove_agent` also sweeps the pre-ADR-044 shared agent names, which a
/// deployment that never finished creating must not take down.
///
/// Also the rollback of a failed create (#139), so a create is either whole or
/// gone. The namespace stays: it is the tenant's, not the deployment's.
pub async fn delete_created_objects(dep: &Deployment) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let dp = DeleteParams::default();
    // Not-found is fine (a create that failed before its CR, a second delete);
    // any other failure is not, because it leaves the deployment running.
    match os_api(&client, dep).delete(name, &dp).await {
        Ok(_) => {}
        Err(kube::Error::Api(ae)) if ae.code == 404 => {}
        Err(e) => return Err(e).context("deleting OpenSearchCluster CR"),
    }
    let _ = ingress_api(&client, dep.namespace())
        .delete(&format!("{name}-dashboards"), &dp)
        .await;
    // The OpenSearch API route and its Traefik transport die with the
    // deployment too — a dangling Ingress would keep answering for a service
    // that no longer exists.
    let _ = ingress_api(&client, dep.namespace())
        .delete(&format!("{name}-opensearch"), &dp)
        .await;
    for kind in ["ServersTransport", "IngressRoute"] {
        delete_dynamic(
            &client,
            "traefik.io",
            "v1alpha1",
            kind,
            Some(dep.namespace()),
            &format!("{name}-opensearch"),
        )
        .await;
    }
    delete_dynamic(
        &client,
        "traefik.io",
        "v1alpha1",
        "Middleware",
        Some(dep.namespace()),
        &format!("{name}-ipallow"),
    )
    .await;
    delete_mesh_ingress(&client, dep).await;
    let secrets: Api<Secret> = Api::namespaced(client.clone(), dep.namespace());
    for s in owned_secret_names(name) {
        let _ = secrets.delete(&s, &dp).await;
    }
    let owner = dep.clone();
    tokio::spawn(async move {
        match delete_data_pvcs(&owner).await {
            Ok(n) => tracing::info!("deleted {n} data volume(s) of {owner}"),
            Err(e) => tracing::warn!("data volumes of {owner} not reclaimed: {e:#}"),
        }
    });
    Ok(())
}

/// Add or remove a recipe from a deployment's `monitors` annotation so the
/// Status list and Overview reflect what is actually being collected. Patches
/// only the annotation (JSON merge) — leaves the operator-managed spec alone.
pub async fn set_monitor(dep: &Deployment, recipe: &str, enabled: bool) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let api = os_api(&client, dep);
    update_annotations(&api, name, "monitors", |obj| {
        let mut monitors = monitors_from(obj.metadata.annotations.as_ref());
        monitors.retain(|m| m != recipe);
        if enabled {
            monitors.push(recipe.to_string());
        }
        // null removes the annotation key in a merge patch when nothing is left.
        let value = if monitors.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::Value::String(monitors.join(","))
        };
        let mut annotations = serde_json::Map::new();
        annotations.insert(LABEL_MONITORS.to_string(), value);
        // Disabling drops the recorded package version along with the monitor,
        // so an uninstalled integration is never reported back as "installed
        // 1.0.0" (ADR-039 versioning state, #75).
        if !enabled {
            let mut versions = parse_integration_versions(obj);
            if versions.remove(recipe).is_some() {
                annotations.insert(
                    LABEL_INTEGRATION_VERSIONS.to_string(),
                    render_integration_versions(&versions),
                );
            }
            let mut inputs = parse_integration_inputs(obj);
            if inputs.remove(recipe).is_some() {
                annotations.insert(
                    LABEL_INTEGRATION_INPUTS.to_string(),
                    render_integration_inputs(&inputs),
                );
            }
        }
        annotations
    })
    .await
}

/// Read-modify-write of a deployment's annotations that cannot lose an update.
///
/// `monitors` and `integration-versions` are each ONE annotation holding a set,
/// so two writers that both read the old set and both patch it back each wipe
/// the other's change — and the catalog fires installs and uninstalls in
/// parallel. Found live with nine concurrent installs: an agent running but
/// absent from both annotations (invisible to the UI), and with nine concurrent
/// uninstalls, agents gone but still listed as installed — every call a 200.
///
/// The patch carries the `resourceVersion` it was computed from, so the API
/// server refuses it (409) if anything changed the object since the read; the
/// change is then recomputed on a fresh read. `change` gets the object and
/// returns the annotation values to merge (`null` removes a key).
async fn update_annotations(
    api: &Api<DynamicObject>,
    name: &str,
    what: &str,
    mut change: impl FnMut(&DynamicObject) -> serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    const ATTEMPTS: u32 = 12;
    for attempt in 1..=ATTEMPTS {
        let obj = api
            .get(name)
            .await
            .with_context(|| format!("fetching cluster for {what} update"))?;
        let patch = annotations_cas_patch(&obj, change(&obj));
        match api
            .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
        {
            Ok(_) => return Ok(()),
            Err(kube::Error::Api(e)) if e.code == 409 && attempt < ATTEMPTS => {
                // Lost the race: spread the retries a little so a burst of
                // writers does not collide again on the same tick.
                let jitter = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| u64::from(d.subsec_nanos() % 50))
                    .unwrap_or_default();
                let ms = 20 * u64::from(attempt) + jitter;
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("patching {what} annotation")),
        }
    }
    unreachable!("the last attempt returns")
}

/// The merge patch `update_annotations` sends: the annotation changes, pinned
/// to the `resourceVersion` they were computed from.
fn annotations_cas_patch(
    obj: &DynamicObject,
    annotations: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({ "metadata": {
        "resourceVersion": obj.metadata.resource_version,
        "annotations": annotations,
    } })
}

/// The installed package version per integration id, read off the deployment
/// (ADR-039 "Versioning": the core records installed id+version so the
/// Integrations tab can show installed vs available vs update-available).
/// Stored as `id=version` pairs in a sibling of the `monitors` annotation
/// rather than inside it, so every existing reader of `monitors` — the status
/// list, the wizard, the frontend — keeps parsing exactly what it always did.
fn parse_integration_versions(obj: &DynamicObject) -> BTreeMap<String, String> {
    obj.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(LABEL_INTEGRATION_VERSIONS))
        .map(|s| {
            s.split(',')
                .filter_map(|pair| pair.split_once('='))
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Serialize the map back, or null to remove the annotation when it is empty.
fn render_integration_versions(versions: &BTreeMap<String, String>) -> serde_json::Value {
    if versions.is_empty() {
        return serde_json::Value::Null;
    }
    serde_json::Value::String(
        versions
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// Installed integration id → version for one deployment.
pub async fn integration_versions(dep: &Deployment) -> Result<BTreeMap<String, String>> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let obj = os_api(&client, dep)
        .get(name)
        .await
        .context("fetching cluster for integration versions")?;
    Ok(parse_integration_versions(&obj))
}

/// Record (or clear) the installed version of one integration on a deployment.
pub async fn set_integration_version(
    dep: &Deployment,
    id: &str,
    version: Option<&str>,
) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let api = os_api(&client, dep);
    update_annotations(&api, name, "integration-versions", |obj| {
        let mut versions = parse_integration_versions(obj);
        match version {
            Some(v) => versions.insert(id.to_string(), v.to_string()),
            None => versions.remove(id),
        };
        let mut annotations = serde_json::Map::new();
        annotations.insert(
            LABEL_INTEGRATION_VERSIONS.to_string(),
            render_integration_versions(&versions),
        );
        annotations
    })
    .await
}

/// What the operator chose when they added each integration to THIS cluster
/// (ADR-073): the inputs turned on and their variable values, as JSON
/// `{ "<id>": { "inputs": { ... } } }`. A sibling of `integration-versions`
/// rather than a rewrite of it, for the same reason that one sits beside
/// `monitors`: every reader of the older annotation keeps parsing what it
/// always did. An integration recorded there but absent here was installed
/// before inputs existed and means "the package's defaults".
const LABEL_INTEGRATION_INPUTS: &str = "veloxsearch.ai/integration-inputs";

fn parse_integration_inputs(
    obj: &DynamicObject,
) -> BTreeMap<String, velox_integrations::InputSelection> {
    obj.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(LABEL_INTEGRATION_INPUTS))
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}

fn render_integration_inputs(
    inputs: &BTreeMap<String, velox_integrations::InputSelection>,
) -> serde_json::Value {
    if inputs.is_empty() {
        return serde_json::Value::Null;
    }
    serde_json::Value::String(serde_json::to_string(inputs).unwrap_or_default())
}

/// The recorded input selection of every integration on this cluster.
pub async fn integration_inputs(
    dep: &Deployment,
) -> Result<BTreeMap<String, velox_integrations::InputSelection>> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let obj = os_api(&client, dep)
        .get(name)
        .await
        .context("fetching cluster for integration inputs")?;
    Ok(parse_integration_inputs(&obj))
}

/// Record (or clear) one integration's input selection on this cluster.
pub async fn set_integration_inputs(
    dep: &Deployment,
    id: &str,
    selection: Option<&velox_integrations::InputSelection>,
) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let api = os_api(&client, dep);
    update_annotations(&api, name, "integration-inputs", |obj| {
        let mut all = parse_integration_inputs(obj);
        match selection {
            Some(s) => all.insert(id.to_string(), s.clone()),
            None => all.remove(id),
        };
        let mut annotations = serde_json::Map::new();
        annotations.insert(
            LABEL_INTEGRATION_INPUTS.to_string(),
            render_integration_inputs(&all),
        );
        annotations
    })
    .await
}

/// Record (or clear) the OTel observability stack marker on a deployment
/// (ADR-053). `None` removes the annotation.
///
/// A dedicated annotation rather than an entry in `monitors`, for two reasons
/// that are both load-bearing:
///
///  * `monitors` is the enabled-**recipe** set. `recipes::recipe_index` falls
///    through to the nginx index for an unknown id, so a stack marker parked
///    there would make the Integrations tab report nginx's doc count as the
///    stack's, and `views_status` would count it as an integration.
///  * `monitors` is **round-tripped by the Edit form**, which posts the list it
///    was rendered with straight back into `save_cluster` → `create_cluster`,
///    where it is written by *server-side apply*. A stale browser tab would
///    therefore silently unset a marker whose 17 objects are still running —
///    exactly the shape of the ADR-048 `save_cluster`-clobbers-version bug
///    (#110). Nothing round-trips this annotation, and like `set_monitor` it is
///    a merge patch on `metadata` alone, so it can never move a version.
pub async fn set_otel_stack(dep: &Deployment, version: Option<&str>) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let api = os_api(&client, dep);
    let value = match version {
        Some(v) => serde_json::Value::String(v.to_string()),
        None => serde_json::Value::Null,
    };
    let patch = serde_json::json!({ "metadata": { "annotations": { LABEL_OTEL_STACK: value } } });
    api.patch(name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .context("patching otel-stack annotation")?;
    Ok(())
}

/// CIDRs allowed to reach this deployment's public routes. Absent = open.
const LABEL_IP_ALLOW: &str = "veloxsearch.ai/ip-allow-list";

/// Read the deployment's IP allow-list.
pub async fn ip_allow_list(dep: &Deployment) -> Vec<String> {
    get_deployment(dep)
        .await
        .ok()
        .flatten()
        .map(|s| s.ip_allow_list)
        .unwrap_or_default()
}

/// Set (or clear) the allow-list. An empty list removes the annotation and the
/// middleware with it, which is the **default**: routes are open unless the
/// customer chooses otherwise.
///
/// Merge patch on `metadata` only — like `set_monitor` and `set_otel_stack`, so
/// it can never move a version (ADR-048).
pub async fn set_ip_allow_list(dep: &Deployment, cidrs: &[String]) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    for c in cidrs {
        validate_cidr(c)?;
    }
    let client = client().await?;
    let value = if cidrs.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(cidrs.join(","))
    };
    let patch = serde_json::json!({ "metadata": { "annotations": { LABEL_IP_ALLOW: value } } });
    os_api(&client, dep)
        .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .context("patching ip allow-list annotation")?;

    // Re-apply the routes so the middleware appears or disappears with it.
    let access = crate::access::get().await.unwrap_or_default();
    ensure_dashboards_ingress(&client, &access, dep).await?;
    ensure_opensearch_ingress(&client, &access, dep).await?;
    Ok(())
}

/// Reject anything that is not an IPv4/IPv6 CIDR or bare address.
///
/// Validated here rather than left to Traefik: a typo in a *security* control
/// must fail loudly at the moment it is saved, not silently widen or narrow
/// access later.
pub fn validate_cidr(s: &str) -> Result<()> {
    let s = s.trim();
    if s.is_empty() {
        bail!("empty entry in the allow-list");
    }
    let (addr, prefix) = match s.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (s, None),
    };
    let ip: std::net::IpAddr = addr
        .parse()
        .with_context(|| format!("{s} is not an IP address or CIDR"))?;
    if let Some(p) = prefix {
        let bits: u8 = p
            .parse()
            .with_context(|| format!("{s} has a non-numeric prefix"))?;
        let max = if ip.is_ipv4() { 32 } else { 128 };
        if bits > max {
            bail!("{s} has a prefix wider than /{max}");
        }
    }
    Ok(())
}

/// Traefik middleware restricting a route to the allow-list.
fn ip_allow_middleware_manifest(dep: &Deployment, cidrs: &[String]) -> serde_json::Value {
    let name = dep.name();
    serde_json::json!({
        "apiVersion": "traefik.io/v1alpha1",
        "kind": "Middleware",
        "metadata": { "name": format!("{name}-ipallow"), "namespace": dep.namespace() },
        // `ipStrategy.depth: 1` reads the client from the last hop recorded in
        // X-Forwarded-For. Without it Traefik matches on the immediate peer,
        // which behind HAProxy is HAProxy — and the list would match nothing.
        "spec": { "ipAllowList": { "sourceRange": cidrs, "ipStrategy": { "depth": 1 } } }
    })
}

/// Field manager for the OTel stack's slice of the CR. A manager of its own, in
/// the same pattern as `AUTH_FIELD_MANAGER` and `SNAPSHOT_FIELD_MANAGER`: the
/// keys below live under `spec.dashboards.additionalConfig`, a granular map, so
/// this manager owns exactly its own keys and `create_cluster`'s apply (which
/// never mentions them) cannot strip them.
const OTEL_FIELD_MANAGER: &str = "veloxsearch-otel";

/// Field manager for the next-generation UI's slice of the same map.
///
/// A **separate** manager from `OTEL_FIELD_MANAGER`, and that separation is the
/// whole design: `additionalConfig` is a granular map, so server-side apply
/// tracks ownership per key. Uninstalling the observability stack removes the
/// stack's keys and cannot touch the UI's — which is what lets the new UI be a
/// deployment-level choice that outlives the feature that first required it.
const UI_FIELD_MANAGER: &str = "veloxsearch-ui";

/// Marks the new UI as the *user's* choice rather than the stack's requirement.
///
/// Without this, "on" is ambiguous: the observability stack turns the new UI on
/// because it cannot work without workspaces, and on uninstall we would have no
/// way to tell a deployment that wanted the new UI from one that merely
/// tolerated it. Present = the user asked; absent = only the stack did, and
/// uninstall takes it back down.
const LABEL_NEXT_UI: &str = "veloxsearch.ai/next-ui";

/// The Dashboards keys that make up the next-generation UI.
///
/// `workspace.enabled` is what produces the new navigation, the new home and
/// the Observability nav group. `home:useNewHomePage` is what makes that
/// navigation the actual chrome rather than a feature nobody can reach — and it
/// is also what `chrome.navGroup.getNavGroupEnabled()` reads, which gates
/// Datasets.
///
/// `opensearch_security.multitenancy.enabled: false` belongs to this group, not
/// to the stack's: it is a consequence of workspaces, and upstream states it as
/// a prerequisite ("you must disable multi-tenancy to prevent conflicts").
/// Keeping it here is what makes `recipes::tenant_scope` correct for a
/// deployment that enables the new UI without ever installing the stack.
///
/// Not included: `theme:version`. The theme default is already `v8`, whose
/// label is "Next (preview)" — the Next theme ships on by default and pinning
/// it would only take the choice away from the user.
pub fn next_ui_config() -> [(&'static str, &'static str); 3] {
    [
        ("workspace.enabled", "true"),
        ("opensearch_security.multitenancy.enabled", "false"),
        ("uiSettings.overrides.home:useNewHomePage", "true"),
    ]
}

/// OpenSearch Dashboards config keys the observability stack needs.
///
/// The whole reason the Observability screens looked "missing" before ADR-053
/// rev. 2: the Dashboards image the operator pulls is the SAME `3.8.0` the
/// upstream observability-stack chart uses — `explore`, `data_source` and
/// `dataset_management` ship in it but are **disabled by default**, so
///
///  * `/app/explore/{metrics,traces,logs}` do not exist,
///  * the `explore` saved-object type is rejected (no PromQL panels),
///  * the `data-connection` saved-object type is unregistered, which is what
///    the APM `APM-Config-*` correlation references — without it the APM
///    services / service-map screens have nothing to read.
///
/// `workspace.enabled` is the key that produces the *shape* of the upstream
/// playground rather than a plain Dashboards with extra apps. The Observability
/// nav group — and with it **Agent Monitoring** (agentTraces registers "Traces"
/// and "Spans" under `DEFAULT_APP_CATEGORIES.agentMonitoring`) and
/// **Application performance** (APM services, topology map) — only renders
/// *inside a workspace whose use case is observability*. Read straight out of
/// `agentTraces.plugin.js` in the shipped image, then confirmed by creating one:
/// with workspaces off, those apps exist and are simply never listed.
///
/// `uiSettings.overrides.home:useNewHomePage` is what makes `/app/workspace_initial`
/// the landing page, the way the playground opens. It is also load-bearing for
/// **Datasets**: `dataset_management` registers its app as
/// `AppStatus.accessible` only when `chrome.navGroup.getNavGroupEnabled()` is
/// true, and that reads this exact setting.
///
/// `opensearch_security.multitenancy.enabled: false` is **required, not
/// optional**, and is the one key the upstream docs state as a hard
/// prerequisite: "If your deployment includes the Security plugin, you must
/// disable multi-tenancy to prevent conflicts." Workspaces and tenants are two
/// different scoping mechanisms for the same saved objects, and with both on,
/// an object written under one tenant is invisible to a session resolving a
/// different one — the failure looks exactly like the screens being empty.
///
/// Verified live against 3.8.0. One upstream key is deliberately **not** copied:
/// `query_enhancements.ppl.lint.enabled`, which **this build rejects at boot** —
/// an unknown key is a fatal `InvalidConfigurationError` and exit 64, so this
/// list stays to what was actually observed booting, never to what upstream's
/// values.yaml happens to contain.
pub fn otel_dashboards_config() -> [(&'static str, &'static str); 7] {
    [
        ("data_source.enabled", "true"),
        ("data_source.ssl.verificationMode", "none"),
        ("datasetManagement.enabled", "true"),
        ("explore.enabled", "true"),
        ("explore.discoverTraces.enabled", "true"),
        ("explore.discoverMetrics.enabled", "true"),
        ("observability.alertManager.enabled", "true"),
    ]
}

/// Turn the next-generation UI on or off for a deployment.
///
/// `chosen` records *why*: `true` when the user asked for it (the annotation is
/// set and the stack's uninstall will leave it alone), `false` when the
/// observability stack is turning it on because it cannot work without
/// workspaces. Disabling always clears the annotation.
///
/// ADR-048: patches `spec.dashboards.additionalConfig` and `metadata`, never
/// `spec.general` or `spec.dashboards.version`, so it cannot move a version.
///
/// Turning this OFF hands saved-object scoping back to tenants; turning it ON
/// hands it to workspaces. `recipes::tenant_scope` reads the resulting config,
/// so the two stay consistent without a second source of truth.
pub async fn set_next_ui(dep: &Deployment, enable: bool, chosen: bool) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let keys = next_ui_config();
    if enable {
        os_api(&client, dep)
            .patch(
                name,
                &PatchParams::apply(UI_FIELD_MANAGER).force(),
                &Patch::Apply(&dashboards_config_apply(name, &keys)),
            )
            .await
            .context("patching dashboards additionalConfig for the next-gen UI")?;
    } else {
        os_api(&client, dep)
            .patch(
                name,
                &PatchParams::default(),
                &Patch::Merge(&dashboards_config_removal(keys.iter().map(|(k, _)| *k))),
            )
            .await
            .context("removing the next-gen UI keys from dashboards additionalConfig")?;
    }

    let marker = if enable && chosen {
        serde_json::Value::String("1".to_string())
    } else {
        serde_json::Value::Null
    };
    let patch = serde_json::json!({ "metadata": { "annotations": { LABEL_NEXT_UI: marker } } });
    os_api(&client, dep)
        .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .context("patching the next-ui annotation")?;
    Ok(())
}

/// Is the next-generation UI on, and did the user ask for it?
///
/// Read from the CR's own config rather than from a marker: the config is what
/// the Dashboards pod actually boots with, and a marker can drift from it.
pub async fn next_ui_state(dep: &Deployment) -> (bool, bool) {
    let Ok(client) = client().await else {
        return (false, false);
    };
    let Ok(Some(obj)) = os_api(&client, dep).get_opt(dep.name()).await else {
        return (false, false);
    };
    let enabled = obj
        .data
        .pointer("/spec/dashboards/additionalConfig/workspace.enabled")
        .and_then(|v| v.as_str())
        == Some("true");
    let chosen = obj
        .metadata
        .annotations
        .as_ref()
        .is_some_and(|a| a.contains_key(LABEL_NEXT_UI));
    (enabled, chosen)
}

/// Whether saved objects on this deployment are scoped by workspace.
///
/// The gate `recipes::tenant_scope` asks. Fails closed to `false` — a read
/// error must never silently drop the `securitytenant` header on a deployment
/// whose objects live in a tenant.
pub async fn workspaces_enabled(dep: &Deployment) -> bool {
    next_ui_state(dep).await.0
}

/// Turn the ADR-053 Dashboards config keys on or off.
///
/// On: server-side apply under `OTEL_FIELD_MANAGER`. Off: a merge patch that
/// deletes exactly [`otel_dashboards_config`]'s keys, and leaves anyone else's
/// (an SSO deployment's `opensearch_security.*`, the next-gen UI's) alone —
/// see [`dashboards_config_removal`] for why it is not an apply of `{}`.
///
/// ADR-048: touches `spec.dashboards.additionalConfig` only. It never
/// constructs `spec.general` or `spec.dashboards.version`, so it cannot move a
/// version.
pub async fn set_dashboards_otel_config(dep: &Deployment, enable: bool) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let keys = otel_dashboards_config();
    if enable {
        os_api(&client, dep)
            .patch(
                name,
                &PatchParams::apply(OTEL_FIELD_MANAGER).force(),
                &Patch::Apply(&dashboards_config_apply(name, &keys)),
            )
            .await
            .context("patching dashboards additionalConfig")?;
    } else {
        os_api(&client, dep)
            .patch(
                name,
                &PatchParams::default(),
                &Patch::Merge(&dashboards_config_removal(keys.iter().map(|(k, _)| *k))),
            )
            .await
            .context("removing the observability keys from dashboards additionalConfig")?;
    }
    Ok(())
}

/// The server-side-apply body that sets `keys` under
/// `spec.dashboards.additionalConfig`, and nothing else.
fn dashboards_config_apply(name: &str, keys: &[(&str, &str)]) -> serde_json::Value {
    let cfg: serde_json::Map<String, serde_json::Value> = keys
        .iter()
        .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
        .collect();
    serde_json::json!({
        "apiVersion": "opensearch.org/v1",
        "kind": "OpenSearchCluster",
        "metadata": { "name": name },
        "spec": { "dashboards": { "additionalConfig": cfg } },
    })
}

/// The merge patch that deletes `keys` from `spec.dashboards.additionalConfig`.
///
/// Not a server-side apply of an empty map, which is what this used to be:
/// when the removed keys were the last ones in the map, the apply left
/// `additionalConfig: null`, which the CRD rejects (`must be of type object`,
/// 422), so every uninstall failed at this step (#126). In a JSON merge patch
/// (RFC 7386) a `null` *member* deletes that key and an emptied map stays
/// `{}`, so the map itself is never null.
fn dashboards_config_removal<'a>(keys: impl IntoIterator<Item = &'a str>) -> serde_json::Value {
    let cfg: serde_json::Map<String, serde_json::Value> = keys
        .into_iter()
        .map(|k| (k.to_string(), serde_json::Value::Null))
        .collect();
    serde_json::json!({ "spec": { "dashboards": { "additionalConfig": cfg } } })
}

/// The address the ingress controller answers on.
///
/// Two sources, in the order that is right rather than the order that is easy:
/// the ingress controller's own `LoadBalancer` address first, because that is
/// what DNS would point at; a node's InternalIP only as a fallback, for the
/// bare-metal/NodePort case where no LoadBalancer address is ever assigned.
/// Returns `None` rather than guessing when neither is available.
pub async fn ingress_endpoint_ip() -> Option<String> {
    use k8s_openapi::api::core::v1::{Node, Service};
    let client = client().await.ok()?;

    let services: Api<Service> = Api::all(client.clone());
    if let Ok(list) = services.list(&kube::api::ListParams::default()).await {
        for svc in list.items {
            let is_lb = svc
                .spec
                .as_ref()
                .and_then(|s| s.type_.as_deref())
                .map(|t| t == "LoadBalancer")
                .unwrap_or(false);
            if !is_lb {
                continue;
            }
            let addr = svc
                .status
                .and_then(|s| s.load_balancer)
                .and_then(|lb| lb.ingress)
                .and_then(|ing| ing.into_iter().next())
                // A hostname here (AWS-style) is already a working DNS name, so
                // it is not something to prefix — only an IP can be.
                .and_then(|i| i.ip);
            if let Some(ip) = addr.filter(|s| !s.is_empty()) {
                return Some(ip);
            }
        }
    }

    let nodes: Api<Node> = Api::all(client);
    let list = nodes.list(&kube::api::ListParams::default()).await.ok()?;
    list.items.into_iter().find_map(|n| {
        n.status?
            .addresses?
            .into_iter()
            .find(|a| a.type_ == "InternalIP")
            .map(|a| a.address)
    })
}

/// Whether this deployment even has a Dashboards Deployment to configure.
///
/// `dashboards.enable: false` is a legal CR; the caller skips the whole
/// config-and-wait dance rather than timing out on something that will never
/// exist.
pub async fn has_dashboards(dep: &Deployment) -> bool {
    let name = dep.name();
    use k8s_openapi::api::apps::v1::Deployment;
    let Ok(client) = client().await else {
        return false;
    };
    let api: Api<Deployment> = Api::namespaced(client, dep.namespace());
    matches!(
        api.get_opt(&format!("{name}-dashboards")).await,
        Ok(Some(_))
    )
}

/// Full status + config of one deployment (drives the list and the edit page).
pub struct Status {
    pub name: String,
    pub phase: String,
    pub health: String,
    /// **The one node pair**, and the same one `activity` carries: nodes ready
    /// (clamped) over the number the CR asks for (issue #131).
    ///
    /// `nodes_desired` used to be the StatefulSet's `.status.replicas` — a
    /// count of live pods — while the SPA's NODES tile divided by the CR's
    /// `replicas`. Two denominators for one fact, and a mid-roll deployment
    /// could show `3/3 — all ready` beside `0/3` and, when the operator refused
    /// to shrink a pool it could not safely touch, a numerator larger than its
    /// total (`6/3`, then `8/3`). Both now come from the same place.
    pub nodes_ready: i32,
    pub nodes_desired: i32,
    pub size: String,
    pub purpose: String,
    pub monitors: Vec<String>,
    /// `otel_stack::STACK_VERSION` when the OTel stack is installed, else empty
    /// (ADR-053). Separate from `monitors` — see `set_otel_stack`.
    pub otel_stack: String,
    /// The next-generation UI (workspaces + new navigation) is on. Read from
    /// the CR's own Dashboards config, not from a marker, because that is what
    /// the pod boots with.
    pub next_ui: bool,
    /// The user asked for the new UI, as opposed to the observability stack
    /// having required it. Decides whether uninstalling the stack takes it back
    /// down.
    pub next_ui_chosen: bool,
    /// CIDRs allowed to reach the public routes. Empty = open, the default.
    pub ip_allow_list: Vec<String>,
    pub replicas: i64,
    /// The JVM heap in effect: derived (half the memory — what the operator
    /// sets, ADR-035) or, on pre-ADR-035 CRs, the explicit `jvm` string.
    pub heap: String,
    /// Node memory (request = limit, e.g. "4Gi"); the operator halves it for
    /// the heap.
    pub memory: String,
    pub disk: String,
    /// `spec.general.additionalConfig` rendered back as "key: value" lines.
    pub extra_config: String,
    pub dashboard_url: Option<String>,
    /// Public address of the OpenSearch API, when the platform is in ingress
    /// mode and the cluster is up.
    pub opensearch_url: Option<String>,
    /// Portforward-mode alternative to `dashboard_url` (ADR-027).
    pub dashboard_portforward: Option<String>,
    /// Identity provider in effect (`internal` when none is configured).
    pub auth_kind: String,
    /// OpenSearch version actually running (`status.version`, falling back to
    /// the spec while the operator has not reported yet) — ADR-048.
    pub version: String,
    /// `spec.general.version` when it differs from `version` (an upgrade in
    /// flight or refused); empty otherwise.
    pub target_version: String,
    /// `spec.dashboards.version` — phase 2 of an upgrade lags the nodes.
    pub dashboards_version: String,
    /// Where an upgrade is, reduced from the CR's own reporting.
    pub upgrade: crate::upgrade::UpgradeState,
    /// Pods already rolled onto the current StatefulSet revision. With the
    /// desired count this is the "nó N de 3" the upgrade progress shows.
    pub nodes_updated: i32,
    /// Version the hourly upstream check found, when it is a legal upgrade for
    /// THIS deployment (ADR-048 rev. 2). Empty otherwise — including when the
    /// check is disabled or has never succeeded.
    pub suggested_version: String,
    /// The CR's `metadata.creationTimestamp` (RFC 3339), so the list can say
    /// how old a deployment is. Empty when the API server did not report one.
    pub created_at: String,
    /// Snapshot repository + scheduled policy state (ADR-049). `configured:
    /// false` — no repository on the CR — is the default and a valid state.
    pub snapshot: SnapshotState,
    /// What this deployment is doing right now, and whether it has settled
    /// (ADR-050). Replaces `health == "green"` as the readiness answer for the
    /// UI, the control locks and `wait_settled`.
    pub activity: crate::activity::Activity,
    /// Whether the purpose profile and the selected monitors have actually been
    /// applied (ADR-052). `complete` for every deployment that carries no
    /// record — which is all of them until something defers work. Derived from
    /// the CR we already read, so it costs no extra call.
    pub provisioning: crate::provisioning::ProvisioningState,
    /// Every pool the CR has, with its CPU ([`pool_status`], ADR-077 am. 3).
    pub pools: Vec<crate::api::PoolStatus>,
    /// `spec.dashboards`' CPU request / limit, "" when it carries none.
    pub dashboards_cpu: String,
    pub dashboards_cpu_limit: String,
    /// `spec.dashboards`' memory limit (what the person set: request = limit
    /// once edited), "" when the CR has none (ADR-077 amendment 4).
    pub dashboards_memory: String,
    /// The Dashboards replicas asked for (`LABEL_DASHBOARDS_REPLICAS`, 1 when
    /// unset) — not the stored count, which a hold keeps at 0.
    pub dashboards_replicas: u32,
}

/// The pools a CR has, as the Config tab lists them (ADR-077 amendment 3),
/// in render order. Empty when the pools cannot be read — a status reader
/// shows what it can and never fails; the save path refuses such a CR itself.
fn pool_status(data: &serde_json::Value) -> Vec<crate::api::PoolStatus> {
    let Ok(Some(t)) = crate::topology::Topology::from_cr(data) else {
        return Vec::new();
    };
    t.pools()
        .iter()
        .map(|p| crate::api::PoolStatus {
            name: p.kind.component().to_string(),
            replicas: p.replicas,
            memory: p.memory.clone(),
            disk: p.disk.clone(),
            cpu: p.cpu_request.clone(),
            cpu_limit: p.cpu_limit.clone(),
        })
        .collect()
}

/// The node pair's three counts summed over every pool's StatefulSet:
/// `(ready, replicas, updated)`, `None` for a StatefulSet that does not exist
/// (yet), which counts zero. Pure (ADR-077).
fn sum_pool_status(per_pool: &[Option<(i32, i32, i32)>]) -> (i32, i32, i32) {
    per_pool
        .iter()
        .flatten()
        .fold((0, 0, 0), |(r, d, u), (pr, pd, pu)| {
            (r + pr, d + pd, u + pu)
        })
}

async fn status_from(
    client: &Client,
    access: &crate::access::AccessConfig,
    obj: &DynamicObject,
) -> Status {
    let name = obj.metadata.name.clone().unwrap_or_default();
    let labels = obj.metadata.labels.clone().unwrap_or_default();
    let annotations = obj.metadata.annotations.clone().unwrap_or_default();
    let status = obj.data.get("status");
    let phase = status
        .and_then(|s| s.get("phase"))
        .and_then(|v| v.as_str())
        .unwrap_or("Pending")
        .to_string();
    let health = status
        .and_then(|s| s.get("health"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    // Read the configured spec (for the edit form). The form sizes the hot
    // pool, wherever it sits in the list (ADR-077).
    let spec = obj.data.get("spec");
    let pool = crate::topology::hot_pool(&obj.data);
    let replicas = pool
        .and_then(|p| p.get("replicas"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let disk = pool
        .and_then(|p| p.get("diskSize"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let memory = pool
        .and_then(|p| p.get("resources"))
        .and_then(|r| r.get("limits"))
        .and_then(|l| l.get("memory"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // ADR-035: new CRs carry no `jvm` — the operator derives the heap as half
    // the memory (request = limit), so display that. CRs from before the
    // delegation still hold an explicit `jvm` string until their next save;
    // show it verbatim since it is what actually runs.
    let heap = pool
        .and_then(|p| p.get("jvm"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| heap_short(&memory));
    let extra_config = spec
        .and_then(|s| s.get("general"))
        .and_then(|g| g.get("additionalConfig"))
        .and_then(|c| c.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or("")))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();

    let monitors = monitors_from(Some(&annotations));
    // Whether the deferred half of a create/save actually happened (ADR-052).
    // Derived from this same read — the purpose label and the monitors
    // annotation are the intent, the record annotation is what has been
    // applied — so a deployment nobody deferred work for costs nothing.
    let provisioning = crate::provisioning::state_from(
        labels
            .get(LABEL_PURPOSE)
            .map(String::as_str)
            .unwrap_or_default(),
        &monitors,
        annotations
            .get(crate::provisioning::ANNOTATION)
            .map(String::as_str),
    );

    // ADR-053. Empty = not installed; it rides the existing SSE stream, so the
    // Integrations tab needs no extra request to know which panel to render.
    let otel_stack = annotations
        .get(LABEL_OTEL_STACK)
        .cloned()
        .unwrap_or_default();

    // The config is the truth: it is what the Dashboards pod boots with. The
    // annotation only records who asked for it.
    let next_ui = obj
        .data
        .pointer("/spec/dashboards/additionalConfig/workspace.enabled")
        .and_then(|v| v.as_str())
        == Some("true");
    let next_ui_chosen = annotations.contains_key(LABEL_NEXT_UI);

    // Absent annotation = open, which is the default posture: a customer opts
    // IN to restriction, never out of it by accident.
    let ip_allow_list: Vec<String> = annotations
        .get(LABEL_IP_ALLOW)
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    // The object's OWN namespace, never the app namespace: with per-tenant
    // namespaces the StatefulSet sits beside its CR, not beside us.
    let obj_ns = obj
        .metadata
        .namespace
        .clone()
        .unwrap_or_else(|| ns().to_string());
    let sts: Api<StatefulSet> = Api::namespaced(client.clone(), &obj_ns);
    // Every pool is its own StatefulSet `<name>-<component>` (ADR-077); the
    // node pair is over all of them. A CR whose pools could not be read
    // still looks for the one pool every deployment has.
    let spec_pools = crate::topology::spec_pools(&obj.data);
    let components: Vec<String> = if spec_pools.is_empty() {
        vec![crate::topology::PoolKind::Hot.component().to_string()]
    } else {
        spec_pools.iter().map(|(c, _)| c.clone()).collect()
    };
    let mut per_pool = Vec::with_capacity(components.len());
    for component in &components {
        per_pool.push(match sts.get_opt(&format!("{name}-{component}")).await {
            Ok(Some(s)) => {
                let st = s.status.unwrap_or_default();
                Some((
                    st.ready_replicas.unwrap_or(0),
                    st.replicas,
                    st.updated_replicas.unwrap_or(0),
                ))
            }
            _ => None,
        });
    }
    let (nodes_ready, nodes_desired, nodes_updated) = sum_pool_status(&per_pool);

    // Version + upgrade state (ADR-048). `status.version` is what the operator
    // considers running; the spec is what we asked for. They diverge exactly
    // while an upgrade is pending, rolling, or was refused.
    let (spec_nodes_version, dashboards_version) = versions_of(Some(&obj.data));
    let status_version = status
        .and_then(|s| s.get("version"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&spec_nodes_version)
        .to_string();
    let components = status
        .and_then(|s| s.get("componentsStatus"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    // The operator records a REFUSED upgrade only as a Warning Event — never in
    // componentsStatus (verified in its `upgrade.go`), so a bad target would
    // otherwise fail silently. Only paid for when the versions disagree.
    let warning = if status_version != spec_nodes_version {
        last_upgrade_warning(client, &name).await
    } else {
        None
    };
    let upgrade = crate::upgrade::upgrade_state(
        &spec_nodes_version,
        &status_version,
        &components,
        warning.as_deref(),
    );
    let target_version = if status_version != spec_nodes_version {
        spec_nodes_version.clone()
    } else {
        String::new()
    };

    // Activity + settledness (ADR-050). Gathering the full signal set costs a
    // PVC list and a Deployment GET per deployment, and the SSE stream runs
    // every 3s — so a deployment that is plainly stable short-circuits and pays
    // nothing (invariant 5). The fast check must stay STRICTLY STRONGER than
    // the predicate it stands in for: every clause below is also a clause of
    // `activity::settled_of`, so a deployment can never take this exit and
    // report settled without the checks that define settled.
    let components: Vec<(String, String)> = components
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    Some((
                        r.get("component")?.as_str()?.to_string(),
                        r.get("status")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let initialized = status
        .and_then(|s| s.get("initialized"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // How many nodes the deployment is SUPPOSED to have. The operator creates
    // the StatefulSet with one replica and scales it up, so `.status.replicas`
    // reports 1 for a 3-node cluster during a create (measured 2026-08-08) —
    // using it as the target would call a one-node cluster complete. The spec
    // is the authority — summed over every pool (ADR-077); the StatefulSets
    // are the fallback for a CR we could not read the pools from.
    let spec_nodes: u32 = spec_pools.iter().map(|(_, r)| r).sum();
    let target_nodes = if spec_nodes > 0 {
        i32::try_from(spec_nodes).unwrap_or(i32::MAX)
    } else {
        nodes_desired
    };
    // #96: a raise from a past episode still owes its hand-back, and the
    // fast path below would skip the watch that performs it — so an entry in
    // the remediation log (one HashMap probe) keeps this deployment on the
    // slow path until the restore confirms.
    let dep_key = format!("{obj_ns}/{name}");
    let plainly_stable = health == "green"
        && target_nodes > 0
        && nodes_ready == target_nodes
        && nodes_updated == target_nodes
        && initialized
        && !upgrade.in_flight()
        && !throttle_still_raised(&dep_key);
    let activity = if plainly_stable
        && components
            .iter()
            .all(|(_, s)| crate::activity::component_is_terminal(s))
    {
        // Confirm the last clause cheaply: a settled cluster's Dashboards
        // Deployment is up, and this is the one call the fast path still makes.
        // The namespace is the CR's (`obj_ns`), not the app's own — the
        // pre-#46 version looked in `ns()` and so could never see a
        // per-tenant Dashboards Deployment at all.
        if dashboards_ready_in(client, &obj_ns, &name).await {
            crate::activity::Activity {
                // Even the fast path carries the node pair, so the tile has ONE
                // source in the steady state as well (issue #131).
                nodes_ready: nodes_ready.min(target_nodes),
                nodes_total: target_nodes,
                ..crate::activity::Activity::idle()
            }
        } else {
            let mut input = crate::activity::ActivityInput {
                phase: phase.clone(),
                health: health.clone(),
                initialized,
                nodes_ready,
                nodes_desired: target_nodes,
                nodes_updated,
                pvcs_bound: 0,
                pvcs_total: 0,
                dashboards_ready: false,
                upgrade: upgrade.clone(),
                components: components.clone(),
                // Everything but Dashboards is settled, so the clock that
                // matters is the Dashboards pod's own: a fresh boot is young
                // and never a stall, a boot the kubelet keeps restarting in
                // the same pod ages into one (#46). No pod — a held
                // Dashboards (ADR-063) — measures nothing and is never
                // accused.
                since_secs: dashboards_pod_age_secs(client, &obj_ns, &name).await,
                cluster: None,
                dashboards: None,
                nodes: None,
            };
            let first = crate::activity::evaluate(&input);
            // #46: this is the path a Dashboards deadlock on an otherwise
            // settled cluster takes, so the rung's diagnosis — and the
            // remediation it arms — must be reachable from here too. Before,
            // `since_secs: 0` kept it unreachable (observed live 2026-09-27:
            // five probe-kill restarts, zero arms).
            if first.stalled && first.stage == "dashboards" {
                input.dashboards = Some(dashboards_block_in(&obj_ns, &name).await);
                crate::activity::evaluate(&input)
            } else {
                first
            }
        }
    } else {
        let pvcs = data_pvcs_in(&obj_ns, &name).await;
        let pvcs_total = pvcs.len() as i32;
        let pvcs_bound = pvcs.values().filter(|p| p.phase == "Bound").count() as i32;
        // #96: while a restart wave walks (or until a raised throttle is
        // handed back), watch its recoveries directly — the #27 detector
        // below only arms once the deployment reads *stalled*, and a wave
        // resets that clock at every pod the operator replaces. Arming
        // happens inside the watch, through the same remediation log; the
        // returned facts join the stall diagnosis on the stalled branch.
        // Borrowed `components` before the ActivityInput below moves it.
        let wave_block = restart_wave_watch(
            &obj_ns,
            &name,
            initialized,
            nodes_updated,
            target_nodes,
            &components,
        )
        .await;
        let mut input = crate::activity::ActivityInput {
            phase: phase.clone(),
            health: health.clone(),
            initialized,
            nodes_ready,
            nodes_desired: target_nodes,
            nodes_updated,
            pvcs_bound,
            pvcs_total,
            dashboards_ready: dashboards_ready_in(client, &obj_ns, &name).await,
            upgrade: upgrade.clone(),
            components,
            since_secs: node_pool_age_secs(
                client,
                &obj_ns,
                &name,
                obj.metadata.creation_timestamp.as_ref(),
            )
            .await,
            cluster: None,
            dashboards: None,
            nodes: None,
        };
        // Two passes, on purpose (issue #131). The first is the pure verdict
        // from Kubernetes alone; only if THAT says the deployment has been
        // going nowhere for `STALL_AFTER_SECS` is it worth asking OpenSearch
        // why, and then the verdict is recomputed with the answer. So the cost
        // of the diagnosis is paid by deployments that are actually stuck, and
        // by nobody else — the rule the short-circuit above exists to protect
        // (ADR-050 invariant 5).
        let first = crate::activity::evaluate(&input);
        if !first.stalled {
            first
        } else {
            let diagnosis = stall_diagnosis_in(&obj_ns, &name).await;
            input.cluster = Some(merge_cluster_facts(diagnosis, wave_block));
            // #97: the node-pool pods' own account of the same stall — the
            // worst container's restart count and last terminated reason.
            // One `pods` read per cache window, gated on the stall like every
            // other diagnosis, so it changes nothing for a healthy cluster.
            input.nodes = Some(node_pod_block_in(&obj_ns, &name).await);
            // #46: a stall that landed exactly on the dashboards rung (nodes
            // green, security done, Dashboards never ready) has its own
            // question to ask — and its own remediation to arm. The fetch is
            // stage-gated so a nodes-side stall still costs exactly what it
            // always did.
            if first.stage == "dashboards" {
                input.dashboards = Some(dashboards_block_in(&obj_ns, &name).await);
            }
            crate::activity::evaluate(&input)
        }
    };

    // #115: a reset still in its window gets its backstop looked at. The
    // marker is on the CR we already hold, so every other deployment pays
    // nothing for this.
    if let Some(pending) = annotations.get(crate::admin_reset::PENDING_ANNOTATION) {
        reset_backstop_in(client, &obj_ns, &name, pending).await;
    }

    // Snapshot state (ADR-049). The repository lives on the CR we already have,
    // so the policy CR is only fetched for a deployment that actually
    // configured snapshots — a deployment without them costs no extra call.
    let snap_cfg = snapshot_config_from(&obj.data, None);
    let snapshot = if snap_cfg.enabled {
        let policy = policy_api_in(client, &obj_ns)
            .get_opt(&crate::snapshot::policy_name(&name))
            .await
            .ok()
            .flatten()
            .map(|o| o.data)
            .or_else(|| pending_policy_from(Some(&annotations)).map(|p| p.1));
        let cfg = snapshot_config_from(&obj.data, policy.as_ref());
        snapshot_state_from(&cfg, policy.as_ref(), phase.eq_ignore_ascii_case("running"))
    } else {
        SnapshotState::default()
    };

    let (dashboard_url, dashboard_portforward) = if health == "green" {
        match access.dashboard_url(&name) {
            Some(u) => (Some(u), None),
            None => (
                None,
                Some(crate::access::AccessConfig::portforward_cmd(&obj_ns, &name)),
            ),
        }
    } else {
        (None, None)
    };
    // The API's public address, when there is one. Same gate as the dashboards
    // URL: an address for a cluster that is not up yet is a link to a 502.
    let opensearch_url = if health == "green" {
        access.opensearch_url(&name)
    } else {
        None
    };

    let dashboards_cpu = dashboards_cpu_of(&obj.data).unwrap_or_default();
    Status {
        name,
        phase,
        health,
        // One source, and the activity verdict is it — so nothing downstream
        // can arrive at a different pair (issue #131).
        nodes_ready: activity.nodes_ready,
        nodes_desired: activity.nodes_total,
        size: labels.get(LABEL_SIZE).cloned().unwrap_or_default(),
        purpose: labels.get(LABEL_PURPOSE).cloned().unwrap_or_default(),
        monitors,
        otel_stack,
        next_ui,
        next_ui_chosen,
        ip_allow_list,
        replicas,
        heap,
        memory,
        disk,
        extra_config,
        dashboard_url,
        opensearch_url,
        dashboard_portforward,
        auth_kind: labels
            .get(LABEL_AUTH_KIND)
            .cloned()
            .unwrap_or_else(|| "internal".into()),
        suggested_version: crate::version_feed::suggestion_for(&status_version),
        created_at: obj
            .metadata
            .creation_timestamp
            .as_ref()
            .map(|t| t.0.to_rfc3339())
            .unwrap_or_default(),
        version: status_version,
        target_version,
        dashboards_version,
        upgrade,
        nodes_updated,
        snapshot,
        activity,
        provisioning,
        pools: pool_status(&obj.data),
        dashboards_cpu: dashboards_cpu.0,
        dashboards_cpu_limit: dashboards_cpu.1,
        dashboards_memory: dashboards_memory_of(&obj.data)
            .map(|m| m.1)
            .unwrap_or_default(),
        dashboards_replicas: dashboards_desired_of(obj.metadata.annotations.as_ref()),
    }
}

/// One line of the activity accordion (ADR-050).
pub struct ActivityLine {
    pub at: String,
    pub severity: &'static str,
    pub source: &'static str,
    pub object: String,
    pub title: String,
    pub detail: String,
}

/// Everything the cluster is saying about one deployment right now: Kubernetes
/// Events, per-pod container state, and the operator's own `componentsStatus`.
///
/// This is what the "Detalhes" accordion shows, and deliberately **not**
/// container logs: reading those needs `pods/log`, which is cluster-wide and
/// crosses the tenant boundary (ADR-044), and a provisioning pod is usually
/// `Pending` or in `ImagePullBackOff` and has no log at all. What explains a
/// stuck provision is exactly these three sources, and the runtime ClusterRole
/// already grants `get/list/watch` on events and pods.
///
/// Best-effort per source: a failure in one contributes a warning line rather
/// than failing the call — the same discipline as `last_upgrade_warning`.
pub async fn activity_log(dep: &Deployment, limit: usize) -> Result<Vec<ActivityLine>> {
    use k8s_openapi::api::core::v1::{Event, Pod};

    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let mut out: Vec<ActivityLine> = Vec::new();

    // 1. Kubernetes Events for everything this deployment owns. One list call,
    //    filtered client-side by name prefix: a field selector can only match
    //    one object at a time, and we want the CR, its pods, its PVCs and the
    //    Dashboards Deployment together in one timeline.
    let events: Api<Event> = Api::namespaced(client.clone(), dep.namespace());
    match events.list(&ListParams::default()).await {
        Ok(list) => {
            for e in list {
                let obj = e.involved_object.name.clone().unwrap_or_default();
                if !(obj == name || obj.starts_with(&format!("{name}-"))) {
                    continue;
                }
                let at = e
                    .last_timestamp
                    .as_ref()
                    .map(|t| t.0.to_rfc3339())
                    .or_else(|| e.event_time.as_ref().map(|t| t.0.to_rfc3339()))
                    .unwrap_or_default();
                out.push(ActivityLine {
                    at,
                    severity: if e.type_.as_deref() == Some("Warning") {
                        "warn"
                    } else {
                        "info"
                    },
                    source: "event",
                    object: obj,
                    title: e.reason.clone().unwrap_or_default(),
                    detail: e.message.clone().unwrap_or_default(),
                });
            }
        }
        Err(e) => out.push(ActivityLine {
            at: String::new(),
            severity: "warn",
            source: "event",
            object: dep.namespace().to_string(),
            title: "events unavailable".into(),
            detail: format!("{e}"),
        }),
    }

    // 2. Per-pod state. This is the half that names the actual blocker —
    //    `ImagePullBackOff`, `CrashLoopBackOff`, an unbound volume — because a
    //    pod stuck before start emits little and logs nothing.
    let pods: Api<Pod> = Api::namespaced(client.clone(), dep.namespace());
    match pods.list(&ListParams::default()).await {
        Ok(list) => {
            for p in list {
                let pod_name = p.metadata.name.clone().unwrap_or_default();
                if !pod_name.starts_with(&format!("{name}-")) {
                    continue;
                }
                let Some(st) = p.status else { continue };
                let phase = st.phase.clone().unwrap_or_default();
                let waiting: Vec<String> = st
                    .container_statuses
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|c| {
                        let w = c.state?.waiting?;
                        let reason = w.reason.unwrap_or_default();
                        if reason.is_empty() {
                            return None;
                        }
                        Some(match w.message {
                            Some(m) if !m.is_empty() => format!("{}: {reason} — {m}", c.name),
                            _ => format!("{}: {reason}", c.name),
                        })
                    })
                    .collect();
                let unmet: Vec<String> = st
                    .conditions
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|c| c.status != "True")
                    .map(|c| match c.message {
                        Some(m) if !m.is_empty() => format!("{}: {m}", c.type_),
                        _ => c.type_,
                    })
                    .collect();
                // A running pod with nothing unmet is not news.
                if phase == "Running" && waiting.is_empty() && unmet.is_empty() {
                    continue;
                }
                let mut detail = waiting;
                detail.extend(unmet);
                out.push(ActivityLine {
                    at: st
                        .start_time
                        .as_ref()
                        .map(|t| t.0.to_rfc3339())
                        .unwrap_or_default(),
                    severity: if phase == "Failed" { "error" } else { "info" },
                    source: "pod",
                    object: pod_name,
                    title: phase,
                    detail: detail.join("\n"),
                });
            }
        }
        Err(e) => out.push(ActivityLine {
            at: String::new(),
            severity: "warn",
            source: "pod",
            object: name.to_string(),
            title: "pods unavailable".into(),
            detail: format!("{e}"),
        }),
    }

    // 3. The operator's own reporting. `upgrade_state` reads exactly one row of
    //    this array and discards the rest (`component != "Upgrader"`); here the
    //    whole thing is shown, which is the only place those rows surface.
    if let Ok(Some(cr)) = os_api(&client, dep).get_opt(name).await {
        if let Some(rows) = cr
            .data
            .pointer("/status/componentsStatus")
            .and_then(|v| v.as_array())
        {
            for r in rows {
                let status = r.get("status").and_then(|v| v.as_str()).unwrap_or("");
                out.push(ActivityLine {
                    at: String::new(),
                    severity: if crate::activity::component_is_terminal(status) {
                        "info"
                    } else {
                        "warn"
                    },
                    source: "operator",
                    object: r
                        .get("component")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                        .to_string(),
                    title: status.to_string(),
                    detail: r
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                });
            }
        }
    }

    // Newest first. RFC 3339 in UTC sorts lexicographically; lines without a
    // timestamp (operator rows) sort last, which is where they belong — they
    // are a current state, not an event.
    out.sort_by(|a, b| b.at.cmp(&a.at));
    out.truncate(limit);
    Ok(out)
}

/// `k=v,…` for a `matchLabels` map: the label selector a list takes.
fn selector_of(labels: &BTreeMap<String, String>) -> String {
    labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// What each pod uses now, from `metrics.k8s.io` `PodMetrics`, summed over its
/// containers: `(cpu millicores, memory bytes)` by pod name.
fn pod_usage(items: &[DynamicObject]) -> BTreeMap<String, (u64, u64)> {
    let mut out = BTreeMap::new();
    for item in items {
        let Some(name) = item.metadata.name.clone() else {
            continue;
        };
        let mut sum = (0u64, 0u64);
        for c in item
            .data
            .get("containers")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let at = |k: &str| c.pointer(&format!("/usage/{k}")).and_then(|v| v.as_str());
            sum.0 += at("cpu").map_or(0, crate::capacity::parse_cpu_millis);
            sum.1 += at("memory").map_or(0, crate::capacity::parse_qty_bytes);
        }
        out.insert(name, sum);
    }
    out
}

/// The Overview's Dashboards rows (ADR-077 amendment 4), by pod name: ready,
/// phase, usage when sampled, limits summed over the containers. Pure.
fn dashboards_pod_stats(
    pods: &[Pod],
    usage: &BTreeMap<String, (u64, u64)>,
) -> Vec<crate::api::DashboardsPodStat> {
    let mut rows: Vec<_> = pods
        .iter()
        .map(|pod| {
            let name = pod.metadata.name.clone().unwrap_or_default();
            let status = pod.status.as_ref();
            let ready = status
                .and_then(|s| s.conditions.as_ref())
                .is_some_and(|cs| cs.iter().any(|c| c.type_ == "Ready" && c.status == "True"));
            let (mut cpu, mut mem) = (0u64, 0u64);
            for c in pod.spec.iter().flat_map(|s| s.containers.iter()) {
                let limits = c.resources.as_ref().and_then(|r| r.limits.as_ref());
                let q = |k: &str| limits.and_then(|l| l.get(k)).map(|q| q.0.clone());
                cpu += q("cpu").map_or(0, |v| crate::capacity::parse_cpu_millis(&v));
                mem += q("memory").map_or(0, |v| crate::capacity::parse_qty_bytes(&v));
            }
            let used = usage.get(&name);
            crate::api::DashboardsPodStat {
                ready,
                phase: status.and_then(|s| s.phase.clone()).unwrap_or_default(),
                cpu_used_millis: used.map(|u| u.0),
                mem_used_bytes: used.map(|u| u.1),
                cpu_limit_millis: cpu,
                mem_limit_bytes: mem,
                name,
            }
        })
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows
}

/// The deployment's Dashboards pods for the Overview, found through its
/// Deployment's own selector (a name prefix would take a neighbour named
/// `<name>-dashboards…`'s pods). Best-effort: any failure is an empty list,
/// and metrics off leaves usage unknown.
pub async fn dashboards_pods(dep: &Deployment) -> Vec<crate::api::DashboardsPodStat> {
    use k8s_openapi::api::apps::v1::Deployment as Apps;
    let Ok(client) = client().await else {
        return Vec::new();
    };
    let apps: Api<Apps> = Api::namespaced(client.clone(), dep.namespace());
    let Ok(Some(d)) = apps.get_opt(&format!("{}-dashboards", dep.name())).await else {
        return Vec::new();
    };
    let Some(labels) = d.spec.and_then(|s| s.selector.match_labels) else {
        return Vec::new();
    };
    let lp = ListParams::default().labels(&selector_of(&labels));
    let pods: Api<Pod> = Api::namespaced(client.clone(), dep.namespace());
    let Ok(pods) = pods.list(&lp).await else {
        return Vec::new();
    };
    let gvk = GroupVersionKind::gvk("metrics.k8s.io", "v1beta1", "PodMetrics");
    let metrics: Api<DynamicObject> =
        Api::namespaced_with(client, dep.namespace(), &ApiResource::from_gvk(&gvk));
    let usage = match metrics.list(&lp).await {
        Ok(list) => pod_usage(&list.items),
        Err(_) => BTreeMap::new(),
    };
    dashboards_pod_stats(&pods.items, &usage)
}

/// Is the deployment's Dashboards Deployment serving? (ADR-050.)
///
/// A cluster whose UI is down has not finished coming up — the wizard hands the
/// user a dashboard link, so "ready" has to include the thing the link points
/// at. Best-effort: any lookup failure reads as not-ready, which keeps the
/// deployment in an activity state rather than declaring it settled on a
/// missing answer.
async fn dashboards_ready_in(client: &Client, namespace: &str, name: &str) -> bool {
    use k8s_openapi::api::apps::v1::Deployment;
    let api: Api<Deployment> = Api::namespaced(client.clone(), namespace);
    match api.get_opt(&format!("{name}-dashboards")).await {
        Ok(Some(d)) => d
            .status
            .and_then(|s| s.ready_replicas)
            .map(|r| r >= 1)
            .unwrap_or(false),
        // No Dashboards Deployment at all: nothing to wait for. A deployment
        // created with `dashboards.enable: false` would sit unsettled forever
        // otherwise.
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Seconds since anything in the deployment's node pool last moved — the clock
/// the activity panel renders (issue #131).
///
/// The anchor is the newest node pod's `creationTimestamp`, falling back to the
/// CR's when no pod exists yet, and `0` when neither is readable.
///
/// **Why a pod timestamp is the right anchor.** A roll advances by replacing a
/// pod, so the newest pod's age is exactly "how long since the last real
/// advance". The two events that corrupted the old clock leave it alone: an
/// operator reconcile writes CR status and creates no pod, and a tab switch
/// remounts a component and touches nothing in the cluster at all. It is also
/// stateless, which is the constraint — ADR-050 invariant 6 forbids keeping
/// provisioning state in memory, so the duration has to be readable from the
/// cluster or not exist.
///
/// Best-effort: a failed list degrades to the CR's own age rather than an
/// error, and an unmeasurable age is reported as `0`, which `activity::evaluate`
/// treats as "never claim a stall".
async fn node_pool_age_secs(
    client: &Client,
    namespace: &str,
    name: &str,
    cr_created: Option<&k8s_openapi::apimachinery::pkg::apis::meta::v1::Time>,
) -> i64 {
    use k8s_openapi::api::core::v1::Pod;
    use k8s_openapi::chrono::{DateTime, Utc};

    // Every pool's pods (ADR-077), by their whole name.
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let newest: Option<DateTime<Utc>> = match pods.list(&ListParams::default()).await {
        Ok(list) => list
            .into_iter()
            .filter(|p| {
                p.metadata
                    .name
                    .as_deref()
                    .is_some_and(|n| crate::topology::pool_of_pod(name, n).is_some())
            })
            .filter_map(|p| p.metadata.creation_timestamp.map(|t| t.0))
            .max(),
        Err(_) => None,
    };
    let anchor = newest.or_else(|| cr_created.map(|t| t.0));
    anchor
        .map(|t| (Utc::now() - t).num_seconds().max(0))
        .unwrap_or(0)
}

/// How long a memoized stall diagnosis stays fresh.
const DIAGNOSIS_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// A hung OpenSearch must not hang a status frame. The SSE stream builds every
/// deployment's `Status` serially, so an unbounded request here would stop the
/// whole screen updating — the exact failure mode the panel is being taught to
/// report on.
const DIAGNOSIS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

type DiagnosisCache = std::sync::Mutex<
    std::collections::HashMap<String, (std::time::Instant, crate::activity::ClusterBlock)>,
>;

fn diagnosis_cache() -> &'static DiagnosisCache {
    static CACHE: std::sync::OnceLock<DiagnosisCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Why a stalled deployment is not converging, asked of OpenSearch itself.
///
/// Two GETs. `_cluster/health` gives the unassigned-shard count; the incident
/// (#131) had **7** behind a single blocked recovery, and nothing the app read
/// mentioned them. `_recovery?active_only=true` gives the recovery that is
/// holding green back, with its stage and its age — at any minute of those
/// sixteen hours it would have answered `.opendistro_security`, stage `init`,
/// 15.9 hours old. That is the sentence the user needed and never got.
///
/// **Only called for a deployment `activity::evaluate` already called stalled**,
/// and memoized for [`DIAGNOSIS_TTL`] on top of that: the SSE stream re-renders
/// every 3 seconds and a stall lasts hours, so asking on every frame would be
/// two round-trips per frame for as long as the problem lasts. The cache is an
/// optimisation and never an authority — it holds no verdict, only a reading;
/// a restart re-asks, and every verdict is still recomputed from the cluster on
/// every tick (ADR-050 invariant 6).
///
/// Each half is independent and best-effort: a cluster that answers health but
/// not `_recovery` still contributes its shard count, and a cluster that
/// answers neither leaves the defaults ("unknown", not "zero") for the UI to
/// degrade against.
async fn stall_diagnosis_in(namespace: &str, name: &str) -> crate::activity::ClusterBlock {
    let key = format!("{namespace}/{name}");
    if let Ok(cache) = diagnosis_cache().lock() {
        if let Some((at, hit)) = cache.get(&key) {
            if at.elapsed() < DIAGNOSIS_TTL {
                return hit.clone();
            }
        }
    }

    let mut out = crate::activity::ClusterBlock::default();
    let base = crate::recipes::os_base_in(name, namespace);
    if let Ok(http) = crate::recipes::http() {
        let (user, pass) = admin_creds_in(namespace, name).await;
        let get = |path: &str| {
            http.get(format!("{base}{path}"))
                .basic_auth(&user, Some(&pass))
                .timeout(DIAGNOSIS_TIMEOUT)
                .send()
        };

        // Half one: the colour's arithmetic. `unassigned_shards` is the number
        // that turns "yellow" from a colour into a cause.
        if let Ok(resp) = get("/_cluster/health").await {
            if let Ok(v) = resp.json::<serde_json::Value>().await {
                if let Some(n) = v.get("unassigned_shards").and_then(|x| x.as_i64()) {
                    out.unassigned_shards = n as i32;
                }
            }
        }

        // Half two: the recovery that is not finishing. `active_only=true`
        // keeps the response to what is in flight, so this is small even on a
        // cluster with thousands of shards.
        if let Ok(resp) = get("/_recovery?active_only=true").await {
            if let Ok(v) = resp.json::<serde_json::Value>().await {
                if let Some(indices) = v.as_object() {
                    for (index, body) in indices {
                        let Some(shards) = body.get("shards").and_then(|s| s.as_array()) else {
                            continue;
                        };
                        for s in shards {
                            let ms = s
                                .get("total_time_in_millis")
                                .and_then(|x| x.as_i64())
                                .unwrap_or(0);
                            // The OLDEST active recovery is the one to name:
                            // the rest are usually queued behind it (the
                            // incident's peers were refused with "reached the
                            // limit of outgoing shard recoveries [2]").
                            if ms / 1000 <= out.recovery_secs {
                                continue;
                            }
                            out.recovery_secs = ms / 1000;
                            out.recovery_index = index.clone();
                            // `_recovery` shouts its stages (`INIT`) where
                            // `_cat/recovery` whispers them (`init`); the
                            // lower-case spelling is the one operators read in
                            // the logs, so normalise to it.
                            out.recovery_stage = s
                                .get("stage")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_ascii_lowercase();
                        }
                    }
                }
            }
        }
    }

    // #27: a recovery this old is not slow, it is wedged. Arm the proven
    // remediation (throttle + bounce, cooldown-guarded) and surface the pod a
    // PREVIOUS pass bounced so the activity panel can say what was done.
    let last = remediation_log()
        .lock()
        .ok()
        .and_then(|m| m.get(&key).cloned());
    let has_index = !out.recovery_index.is_empty();
    if claim_remediation(remediation_log(), &key, |ago| {
        should_remediate(out.recovery_secs, has_index, ago).then_some(())
    })
    .is_some()
    {
        let (ns, nm, idx) = (
            namespace.to_string(),
            name.to_string(),
            out.recovery_index.clone(),
        );
        tracing::warn!(
            "#27 stall remediation armed for {ns}/{nm}: recovery of {idx} held {}s",
            out.recovery_secs
        );
        tokio::spawn(async move {
            let pod = remediate_wedged_recovery(&ns, &nm, &idx).await;
            if let Ok(mut log) = remediation_log().lock() {
                log.insert(format!("{ns}/{nm}"), (std::time::Instant::now(), pod));
            }
        });
    }
    if let Some((_, Some(pod))) = last {
        out.remediated_node = Some(pod);
    }

    if let Ok(mut cache) = diagnosis_cache().lock() {
        // Deleted deployments would otherwise leak an entry each. Nothing here
        // is state worth keeping, so anything long stale simply goes.
        cache.retain(|_, (at, _)| at.elapsed() < DIAGNOSIS_TTL * 20);
        cache.insert(key, (std::time::Instant::now(), out.clone()));
    }
    out
}

// ───────────────── stall remediation (#27, live-validated on the fleet) ────

/// #27: once the SAME recovery has held this long, reporting is no longer
/// enough — the wedge does not clear on its own. 10 minutes is ~2 orders of
/// magnitude past a legitimate small-index recovery (seconds) and well under
/// the incident's 30 hours.
const REMEDIATE_AFTER_SECS: i64 = 600;

/// One remediation pass per episode: firing the bounce again within this
/// window adds churn, not progress. If the stall is STILL the same after the
/// cooldown, a second pass is legitimately a new attempt.
const REMEDIATE_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(1800);

/// Last remediation per deployment: when it fired, and the pod it bounced
/// (`None` while in flight, or when the pass could not name a node — the
/// diagnosis still reports, the panel just has nothing extra to say).
type RemediationLog =
    std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Option<String>)>>;

fn remediation_log() -> &'static RemediationLog {
    static LOG: std::sync::OnceLock<RemediationLog> = std::sync::OnceLock::new();
    LOG.get_or_init(Default::default)
}

/// Decide and claim a remediation slot under ONE lock guard. `decide` sees how
/// long ago this key last fired and returns what to arm; when it arms, the
/// placeholder entry is written before the guard drops. Reading the log, then
/// deciding, then re-locking to insert let every status pass that read in
/// between arm its own bounce: one stall armed four remediations within 90 ms,
/// because the sampler and each API reader run these diagnoses concurrently.
/// A poisoned lock arms nothing.
fn claim_remediation<V, T>(
    log: &std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Option<V>)>>,
    key: &str,
    decide: impl FnOnce(Option<std::time::Duration>) -> Option<T>,
) -> Option<T> {
    let mut map = log.lock().ok()?;
    let ago = map.get(key).map(|(at, _)| at.elapsed());
    let armed = decide(ago)?;
    map.insert(key.to_string(), (std::time::Instant::now(), None));
    Some(armed)
}

/// The pure decision — budget elapsed, something nameable, cooldown respected
/// — split out so the policy is testable without a cluster.
fn should_remediate(
    recovery_secs: i64,
    has_index: bool,
    last_fired_ago: Option<std::time::Duration>,
) -> bool {
    has_index
        && recovery_secs >= REMEDIATE_AFTER_SECS
        && last_fired_ago.is_none_or(|ago| ago >= REMEDIATE_COOLDOWN)
}

/// Read a `_cat/recovery` byte cell. With `bytes=b` it is a plain number
/// (`208`, sometimes as a JSON number); without it OpenSearch renders a size
/// (`208b`, `12kb`). A plain byte count is read either way; anything else is
/// `None` — an unknown count, never the zero a wedged `init` row reports.
fn byte_cell(x: &serde_json::Value) -> Option<i64> {
    x.as_i64().or_else(|| {
        let s = x.as_str()?.trim();
        s.strip_suffix('b').unwrap_or(s).parse().ok()
    })
}

/// Why [`choose_bounce_pod`] refused to name a pod. Refusing is the safe
/// answer: a bounce of the wrong node costs a JVM restart and fixes nothing
/// (bouncing the TARGET only moves the stall), so no guess is ever made.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BounceRefusal {
    /// No active peer recovery sits in `init` at zero bytes with a source.
    NoWedgedPeerRecovery,
    /// Two or more sources serve the same, highest number of wedged
    /// recoveries; the counts do not say which one holds the dead sessions.
    AmbiguousSource(Vec<(String, usize)>),
    /// The winning source node name is not the name of any node pod of this
    /// deployment, so there is no pod to delete that is known to be it.
    UnmappedSource(String),
}

/// The pod to bounce for a wedged peer recovery, and the tally that chose it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BounceChoice {
    pod: String,
    /// Wedged recoveries per source node, most first.
    by_source: Vec<(String, usize)>,
    /// How many wedged recoveries were counted in all.
    wedged: usize,
}

/// Pick the node to bounce from a CLUSTER-WIDE
/// `_cat/recovery?active_only=true&format=json&bytes=b` payload (#27/#96).
///
/// The wedge's signature is a PEER recovery in `init` with nothing
/// transferred. Its SOURCE is the node whose dead outgoing sessions hold the
/// recovery slots, so the pick is the source of the most such rows. A node
/// that only receives is never a candidate: it has no count. Store, snapshot
/// and empty-store recoveries have no source and are not counted.
///
/// The winner must be the name of one of `node_pods`. The operator names
/// each OpenSearch node after its pod, but that is checked here, never
/// assumed: an unknown name, a tie, or no wedge at all is a refusal.
fn choose_bounce_pod(
    v: &serde_json::Value,
    node_pods: &[String],
) -> Result<BounceChoice, BounceRefusal> {
    let text = |r: &serde_json::Value, k: &str| {
        r.get(k)
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for r in v.as_array().map(Vec::as_slice).unwrap_or_default() {
        // `bytes=b` renders the cell as a plain number; without it the cell
        // reads `0b`, `12kb`. A cell that is neither is not evidence of a
        // wedge, so it does not count.
        let bytes = r.get("bytes_recovered").and_then(byte_cell);
        let source = text(r, "source_node");
        let is_peer = text(r, "type").is_empty() || text(r, "type").eq_ignore_ascii_case("peer");
        if is_peer
            && text(r, "stage").eq_ignore_ascii_case("init")
            && bytes == Some(0)
            && !source.is_empty()
            && source != "n/a"
            && source != "-"
        {
            *counts.entry(source).or_default() += 1;
        }
    }
    let wedged = counts.values().sum();
    let mut by_source: Vec<(String, usize)> = counts.into_iter().collect();
    // Most first; the BTreeMap already ordered equal counts by name.
    by_source.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let Some((top, n)) = by_source.first().cloned() else {
        return Err(BounceRefusal::NoWedgedPeerRecovery);
    };
    if by_source.get(1).is_some_and(|(_, m)| *m == n) {
        return Err(BounceRefusal::AmbiguousSource(by_source));
    }
    if !node_pods.contains(&top) {
        return Err(BounceRefusal::UnmappedSource(top));
    }
    Ok(BounceChoice {
        pod: top,
        by_source,
        wedged,
    })
}

/// Render a per-source tally for the logs: `d-nodes-1=5, d-nodes-2=1`.
fn fmt_source_counts(by_source: &[(String, usize)]) -> String {
    by_source
        .iter()
        .map(|(node, n)| format!("{node}={n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Break a wedged rolling restart, the sequence proven live on the
/// conformance fleet's 30-hour stall (#27): the operator's node restart leaves
/// dead peer-recovery sessions behind, they occupy OpenSearch's default TWO
/// `node_concurrent_recoveries` slots forever, and every later recovery —
/// including the one blocking green — queues behind them for eternity.
///
/// 1. Raise the recovery throttle transiently: the queued recoveries flow.
/// 2. Bounce the recovery's SOURCE node (the one serving the primary): its
///    dead outgoing sessions are what hold the slots, and a fresh JVM
///    releases them; the operator tolerates the pod coming back. Bouncing the
///    TARGET only moves the stall — proven live 2026-09-24 on v0.10.5: target
///    `nodes-0` bounced, every recovery re-wedged in `init` from source
///    `nodes-1` for 15 min; bouncing `nodes-1` went green in 60 s (the same
///    remedy the 2026-08 prod incidents needed, by hand).
///
/// Both actions were validated by hand against the live stalled deployment
/// (the restart walked 25% → 40% seconds later, first motion in a day and a
/// half); this function is that exact sequence, automated.
async fn remediate_wedged_recovery(namespace: &str, name: &str, index: &str) -> Option<String> {
    let base = crate::recipes::os_base_in(name, namespace);
    let http = crate::recipes::http().ok()?;
    let (user, pass) = admin_creds_in(namespace, name).await;
    let auth =
        |rb: reqwest::RequestBuilder| rb.basic_auth(&user, Some(&pass)).timeout(DIAGNOSIS_TIMEOUT);

    // 1. Transient throttle raise — enough slots for the queue to drain past
    //    the two dead sessions.
    if let Err(e) = auth(
        http.put(format!("{base}/_cluster/settings"))
            .json(&serde_json::json!({
                "transient": { "cluster.routing.allocation.node_concurrent_recoveries": 8 }
            })),
    )
    .send()
    .await
    {
        tracing::warn!("#27 throttle raise for {namespace}/{name} failed: {e:#}");
    }

    // 2. Name the SOURCE of the wedged recoveries (see step 2 above). The
    //    question is asked of the WHOLE cluster, not of the one index that
    //    armed the pass: the wedge holds a node's outgoing slots, so every
    //    recovery queued behind it — whatever its index — votes for the same
    //    source. `bytes=b` keeps the byte cell a plain number.
    let recovery = auth(http.get(format!(
        "{base}/_cat/recovery?active_only=true&format=json&bytes=b\
         &h=index,shard,type,stage,bytes_recovered,source_node,target_node"
    )))
    .send()
    .await;
    let rows = match recovery {
        Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    "#27 remediation for {namespace}/{name}: unreadable _cat/recovery: {e:#}; \
                     not bouncing anything"
                );
                return None;
            }
        },
        Ok(r) => {
            tracing::warn!(
                "#27 remediation for {namespace}/{name}: _cat/recovery answered {}; \
                 not bouncing anything",
                r.status()
            );
            return None;
        }
        Err(e) => {
            tracing::warn!(
                "#27 remediation for {namespace}/{name}: _cat/recovery failed: {e:#}; \
                 not bouncing anything"
            );
            return None;
        }
    };

    //    Node names must be pod names for the delete to hit the right JVM.
    //    The operator sets `node.name` from the pod name; checked against
    //    the live pod list, never assumed.
    let client = client().await.ok()?;
    let pods: Api<Pod> = Api::namespaced(client, namespace);
    //    Node pods of every pool (ADR-077), matched by their whole name.
    let node_pods: Vec<String> = match pods.list(&ListParams::default()).await {
        Ok(list) => list
            .into_iter()
            .filter_map(|p| p.metadata.name)
            .filter(|n| crate::topology::pool_of_pod(name, n).is_some())
            .collect(),
        Err(e) => {
            tracing::warn!(
                "#27 remediation for {namespace}/{name}: cannot list node pods: {e:#}; \
                 not bouncing anything"
            );
            return None;
        }
    };
    let node = match choose_bounce_pod(&rows, &node_pods) {
        Ok(c) => {
            tracing::info!(
                "#27 remediation for {namespace}/{name}: bouncing {}, the source of {} of \
                 {} wedged peer recoveries (by source: {})",
                c.pod,
                c.by_source.first().map_or(0, |(_, n)| *n),
                c.wedged,
                fmt_source_counts(&c.by_source)
            );
            c.pod
        }
        Err(refusal) => {
            let why = match refusal {
                BounceRefusal::NoWedgedPeerRecovery => {
                    "no active peer recovery is in init at 0 bytes".to_string()
                }
                BounceRefusal::AmbiguousSource(by) => format!(
                    "no single source holds the most wedged recoveries ({})",
                    fmt_source_counts(&by)
                ),
                BounceRefusal::UnmappedSource(node) => format!(
                    "source node {node} is not a node pod of this deployment \
                     (pods: {})",
                    node_pods.join(", ")
                ),
            };
            tracing::warn!("#27 remediation for {namespace}/{name}: not bouncing anything: {why}");
            return None;
        }
    };

    // 3. The bounce. Best-effort by design: the operator owns the pod's
    //    lifecycle and will recreate it; our job was to clear the dead
    //    sessions, and a failed delete is loud, logged, and retried only
    //    after the cooldown.
    match pods.delete(&node, &DeleteParams::default()).await {
        Ok(_) => {
            tracing::warn!(
                "#27 remediation for {namespace}/{name}: throttled recoveries and bounced \
                 pod {node} to clear the wedged {index} recovery"
            );
            Some(node)
        }
        Err(e) => {
            tracing::warn!("#27 bounce of {node} in {namespace} failed: {e:#}");
            None
        }
    }
}

// ───────────── restart-wave wedge watch (#96) ──────────────────────────────
//
// The remediation above only arms after `activity::evaluate` calls a
// deployment *stalled* — and the stall clock is the newest node pod's age,
// which a rolling restart resets on every pod the operator replaces. A wave
// that keeps walking can wedge the security index's peer recovery for the
// whole roll without the #27 detector ever waking: observed live 2026-09-21
// (issue #96), two peer recoveries of the 208-byte `.opendistro_security`
// index in stage `init` at 0 bytes for 46.8m and 36.8m while a third
// recovery of the same index completed in 1.6s — cluster yellow, CR
// `RollingRestart InProgress`, remediation silent. So while a restart wave
// is in progress — and until any throttle a fire raised is handed back — the
// wave is watched directly: the same `_cat/recovery` question, the same
// proven remediation, one more trigger.

/// #96: a recovery sitting in `init` with ZERO bytes transferred for this
/// long is not slow, it is wedged — the incident's exact signature, against
/// a healthy recovery of the same index finishing in 1.6s. Same order of
/// magnitude as [`REMEDIATE_AFTER_SECS`]; an independent const so the two
/// policies can tune separately.
const RESTART_WEDGE_AFTER_SECS: i64 = 600;

/// One `_cat/recovery` row, narrowed to what the wedge detector reads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecoveryRow {
    index: String,
    stage: String,
    /// Bytes already moved by this recovery. `init` at 0 is the wedge.
    bytes_recovered: i64,
    /// Seconds the recovery has been running (the row's `time` cell).
    secs: i64,
}

/// Parse a `_cat/recovery` `time` cell into seconds. The column renders in
/// whatever unit fits (`1.6s`, `46.8m`, `13h`); `?time=s` pins seconds, but
/// the parser accepts the rest so the detector never silently depends on
/// the cluster honouring the parameter.
fn parse_cat_duration(s: &str) -> Option<i64> {
    let s = s.trim();
    let (value, mult) = if let Some(n) = s.strip_suffix("ms") {
        (n, 0.001)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86_400.0)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3_600.0)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60.0)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1.0)
    } else {
        (s, 1.0)
    };
    value.trim().parse::<f64>().ok().map(|v| (v * mult) as i64)
}

/// Narrow a `_cat/recovery?format=json` payload to [`RecoveryRow`]s. Cells
/// the cluster renders oddly (absent, `-`, stringified numbers) degrade
/// toward "not evidence": a row without a readable stage, duration or byte
/// count can neither arm a bounce nor hold the throttle back. An unreadable
/// byte count used to read as zero, so a moving recovery rendered as `208b`
/// looked wedged; the query now asks for `bytes=b` and [`byte_cell`] reads
/// both spellings.
fn parse_recovery_rows(v: &serde_json::Value) -> Vec<RecoveryRow> {
    let cell = |row: &serde_json::Value, name: &str| {
        row.get(name).map(|x| {
            x.as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| x.to_string())
        })
    };
    v.as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let stage = cell(row, "stage")?;
                    let secs = cell(row, "time").and_then(|t| parse_cat_duration(&t))?;
                    let bytes_recovered = row.get("bytes_recovered").and_then(byte_cell)?;
                    Some(RecoveryRow {
                        index: cell(row, "index").unwrap_or_default(),
                        stage,
                        bytes_recovered,
                        secs,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The wedge signature, ranked worst-first: in `init`, nothing transferred,
/// past the budget. The OLDEST such row is the one to name — the session
/// that queued everything else behind it.
fn worst_wedged_init(rows: &[RecoveryRow]) -> Option<&RecoveryRow> {
    rows.iter()
        .filter(|r| {
            r.stage.eq_ignore_ascii_case("init")
                && r.bytes_recovered == 0
                && r.secs >= RESTART_WEDGE_AFTER_SECS
        })
        .max_by_key(|r| r.secs)
}

/// The pure #96 decision, same contract as [`should_remediate`]: a wedged
/// row past the budget, the shared cooldown respected. Returns the index to
/// remediate and the wedge's age — which [`remediate_wedged_recovery`]
/// already knows how to act on.
fn restart_wave_should_remediate(
    rows: &[RecoveryRow],
    last_fired_ago: Option<std::time::Duration>,
) -> Option<(String, i64)> {
    // Under cooldown (a recent pass, from EITHER trigger — one shared log,
    // one bounce episode at a time) nothing new arms.
    if last_fired_ago.is_some_and(|ago| ago < REMEDIATE_COOLDOWN) {
        return None;
    }
    worst_wedged_init(rows).map(|r| (r.index.clone(), r.secs))
}

/// Has every recovery actually started moving (or finished)? The restore
/// half of the #96 contract: the throttle raise exists to let queued
/// recoveries flow past dead sessions, so it is handed back only once
/// nothing sits in `init` at zero bytes — a fresh recovery that has not yet
/// moved its first byte counts as still settling.
fn wave_settled(rows: &[RecoveryRow]) -> bool {
    !rows
        .iter()
        .any(|r| r.stage.eq_ignore_ascii_case("init") && r.bytes_recovered == 0)
}

/// The longest a throttle raise outlives its episode. The raise is handed
/// back as soon as the recoveries settle; if they never do, it is handed
/// back anyway once the episode's cooldown has run out, so no raise is
/// permanent. A wedge still there by then is a new episode: the next pass
/// may fire again, and that fire raises (and later hands back) its own.
const THROTTLE_HANDBACK_AFTER: std::time::Duration = REMEDIATE_COOLDOWN;

/// The pure hand-back decision for a raise fired `fired_ago` ago: the
/// recoveries have settled, or the episode is over. Never in the same pass
/// that just armed a new fire, whose raise would otherwise be undone at once.
fn should_hand_back_throttle(
    fired_ago: std::time::Duration,
    settled: bool,
    armed_this_pass: bool,
) -> bool {
    !armed_this_pass && (settled || fired_ago >= THROTTLE_HANDBACK_AFTER)
}

/// Is a restart wave walking right now? The operator's own account: a
/// non-terminal `RollingRestart` row in `componentsStatus` (the CR's
/// `InProgress`), or node pods still converging on the current revision.
/// `initialized` keeps the watch off first-boot creates, where slow
/// security recoveries are the normal price of a bootstrap.
fn restart_wave_in_progress(
    initialized: bool,
    nodes_updated: i32,
    nodes_desired: i32,
    components: &[(String, String)],
) -> bool {
    initialized
        && (nodes_updated < nodes_desired
            || components.iter().any(|(c, s)| {
                c.eq_ignore_ascii_case("RollingRestart")
                    && !crate::activity::component_is_terminal(s)
            }))
}

/// Does this deployment still owe a throttle hand-back? One HashMap probe;
/// true only between a remediation fire and the confirmed restore. The fast
/// status path checks it so a raise can never outlive its episode by
/// slipping behind the short-circuit.
fn throttle_still_raised(key: &str) -> bool {
    remediation_log()
        .lock()
        .ok()
        .is_some_and(|m| m.contains_key(key))
}

/// #96: the wave watch and the stall diagnosis read overlapping facts
/// through different cache windows (one holds rows, the other a whole
/// block). Merge into the diagnosis, never over it: the diagnosis ran for
/// the stall verdict and its answers win; the wave watch only fills a gap.
fn merge_cluster_facts(
    mut d: crate::activity::ClusterBlock,
    w: Option<crate::activity::ClusterBlock>,
) -> crate::activity::ClusterBlock {
    let Some(w) = w else { return d };
    if d.recovery_index.is_empty() {
        d.recovery_index = w.recovery_index;
        d.recovery_stage = w.recovery_stage;
        d.recovery_secs = w.recovery_secs;
    }
    if d.remediated_node.is_none() {
        d.remediated_node = w.remediated_node;
    }
    d
}

/// TTL cache for the wave watch's `_cat/recovery` reading, same contract as
/// [`diagnosis_cache`]: the SSE stream re-renders every 3s and a wedge lasts
/// minutes, so the question is asked at most once per [`DIAGNOSIS_TTL`].
/// `None` = the cluster did not answer — cached as its own fact, never as
/// healthy emptiness, because the restore half must not mistake a dark
/// cluster for a drained one.
type WaveCache = std::sync::Mutex<
    std::collections::HashMap<String, (std::time::Instant, Option<Vec<RecoveryRow>>)>,
>;

fn wave_cache() -> &'static WaveCache {
    static CACHE: std::sync::OnceLock<WaveCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Ask the cluster for its active recoveries, narrowed to what the wave
/// watch reads. `?time=s` pins the duration column to seconds; the parser
/// tolerates anything else the cluster decides to render.
async fn cat_recovery_rows(namespace: &str, name: &str) -> Option<Vec<RecoveryRow>> {
    let key = format!("{namespace}/{name}");
    if let Ok(cache) = wave_cache().lock() {
        if let Some((at, hit)) = cache.get(&key) {
            if at.elapsed() < DIAGNOSIS_TTL {
                return hit.clone();
            }
        }
    }
    let rows = async {
        let base = crate::recipes::os_base_in(name, namespace);
        let http = crate::recipes::http().ok()?;
        let (user, pass) = admin_creds_in(namespace, name).await;
        let resp = http
            .get(format!(
                "{base}/_cat/recovery?format=json&h=index,stage,time,bytes_recovered&time=s&bytes=b"
            ))
            .basic_auth(&user, Some(&pass))
            .timeout(DIAGNOSIS_TIMEOUT)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let v = resp.json::<serde_json::Value>().await.ok()?;
        Some(parse_recovery_rows(&v))
    }
    .await;
    if let Ok(mut cache) = wave_cache().lock() {
        cache.insert(key, (std::time::Instant::now(), rows.clone()));
    }
    rows
}

/// The transient-settings body that hands `node_concurrent_recoveries`
/// back: updating the setting to `null` removes the override, which is the
/// honest opposite of the #27 raise (the operator default is two).
fn restore_throttle_payload() -> serde_json::Value {
    serde_json::json!({
        "transient": { "cluster.routing.allocation.node_concurrent_recoveries": null }
    })
}

/// PUT the reset. Best-effort like every half of the remediation: a failure
/// is loud, logged, and retried on the next watch pass — the log entry that
/// tracks the raise is only removed once the cluster confirms, so the
/// restore can never be forgotten, only delayed.
async fn restore_throttle(namespace: &str, name: &str) -> bool {
    let ok = async {
        let base = crate::recipes::os_base_in(name, namespace);
        let http = crate::recipes::http().ok()?;
        let (user, pass) = admin_creds_in(namespace, name).await;
        let resp = http
            .put(format!("{base}/_cluster/settings"))
            .basic_auth(&user, Some(&pass))
            .timeout(DIAGNOSIS_TIMEOUT)
            .json(&restore_throttle_payload())
            .send()
            .await
            .ok()?;
        Some(resp.status().is_success())
    }
    .await;
    matches!(ok, Some(true))
}

/// The #96 extension of the #27 machinery: while a restart wave walks (or
/// until a throttle this machinery raised is handed back), watch the wave's
/// recoveries directly and arm the proven remediation on the incident's
/// signature. Returns the facts the stalled banner should carry — the worst
/// wedged row and the pod a previous pass bounced — or `None` when the wave
/// has nothing to say.
///
/// The hook sits in `status_from`'s slow path, BEFORE the stalled branch:
/// arming through the SAME [`remediation_log`] the #27 half uses means one
/// pass can never double-fire — the placeholder this inserts makes
/// `should_remediate` see a just-fired entry. A wave that wedges hard
/// eventually also reads stalled, and the existing banner then names the
/// recovery and the bounced pod through the fields the SPA already renders;
/// nothing new crosses the wire.
async fn restart_wave_watch(
    namespace: &str,
    name: &str,
    initialized: bool,
    nodes_updated: i32,
    nodes_desired: i32,
    components: &[(String, String)],
) -> Option<crate::activity::ClusterBlock> {
    let key = format!("{namespace}/{name}");
    let last = remediation_log()
        .lock()
        .ok()
        .and_then(|m| m.get(&key).cloned());
    let in_progress =
        restart_wave_in_progress(initialized, nodes_updated, nodes_desired, components);
    // Watch while the wave walks — and keep watching after it ends until the
    // raised throttle is confirmed handed back, which is what makes the
    // restore survive the wave finishing between two passes.
    if !in_progress && last.is_none() {
        return None;
    }
    let Some(rows) = cat_recovery_rows(namespace, name).await else {
        // The cluster did not answer. While the wave walks that is a fact to
        // retry on the next pass; with the wave over, the entry stands and
        // the restore keeps retrying against it. A dead cluster takes its
        // transient settings with it, so there is nothing to clean up on the
        // far side.
        return None;
    };

    // Arm the #27 remediation on the wave's trigger — same dance as the
    // stalled path: placeholder first (so a concurrent pass sees a
    // just-fired entry), then the bounce updates the log with the pod.
    // The hand-back below reasons about the episode this pass started from.
    let fired_ago = last.as_ref().map(|(at, _)| at.elapsed());
    // Arming, though, is decided against the log as it is NOW, not as it was
    // before the `_cat/recovery` round trip: a concurrent pass may have armed
    // meanwhile.
    let armed = claim_remediation(remediation_log(), &key, |ago| {
        restart_wave_should_remediate(&rows, ago)
    });
    let armed_this_pass = armed.is_some();
    if let Some((index, secs)) = armed {
        let (ns, nm, idx) = (namespace.to_string(), name.to_string(), index);
        tracing::warn!(
            "#96 restart-wave remediation armed for {ns}/{nm}: recovery of {idx} wedged in \
             init at 0 bytes for {secs}s"
        );
        tokio::spawn(async move {
            let pod = remediate_wedged_recovery(&ns, &nm, &idx).await;
            if let Ok(mut log) = remediation_log().lock() {
                log.insert(format!("{ns}/{nm}"), (std::time::Instant::now(), pod));
            }
        });
    }

    // Hand the throttle back once nothing sits in init at zero bytes, or
    // once the episode is over (THROTTLE_HANDBACK_AFTER). This covers a
    // raise from EITHER trigger: a #27 fire leaves its entry in the same
    // log, and `throttle_still_raised` keeps the deployment on the slow path
    // that runs this watch until the entry is gone. The guard reads the
    // entry fetched before arming, and never restores in a pass that armed.
    let settled = wave_settled(&rows);
    if fired_ago.is_some_and(|ago| should_hand_back_throttle(ago, settled, armed_this_pass))
        && restore_throttle(namespace, name).await
    {
        if let Ok(mut log) = remediation_log().lock() {
            log.remove(&key);
        }
        let why = if settled {
            "recoveries drained"
        } else {
            "episode ended with recoveries still in init"
        };
        tracing::info!(
            "#27/#96 remediation for {namespace}/{name}: {why}, \
             node_concurrent_recoveries handed back"
        );
    }

    // Facts for the stalled banner: the worst wedged row, whatever its age,
    // and the pod a previous pass bounced. Absent rows leave the defaults —
    // the SPA says only what it knows.
    let wedged = rows
        .iter()
        .filter(|r| r.stage.eq_ignore_ascii_case("init") && r.bytes_recovered == 0)
        .max_by_key(|r| r.secs);
    let remediated_node = last.and_then(|(_, pod)| pod);
    if wedged.is_none() && remediated_node.is_none() {
        return None;
    }
    Some(crate::activity::ClusterBlock {
        // The watch never asks `_cluster/health` — "unknown", never zero.
        unassigned_shards: -1,
        recovery_index: wedged.map(|r| r.index.clone()).unwrap_or_default(),
        recovery_stage: wedged.map(|r| r.stage.clone()).unwrap_or_default(),
        recovery_secs: wedged.map(|r| r.secs).unwrap_or_default(),
        remediated_node,
    })
}

// ───────────── dashboards stall diagnosis + remediation (#46) ───────────────
//
// The incident: a first Dashboards boot that starts its saved-objects
// migration while the cluster is still settling gets killed by the operator's
// hardcoded ~210s startup probe, leaving `.kibana_1` half-migrated. Every
// later boot then hits `resource_already_exists_exception`, interprets it as
// "another instance is migrating", waits forever, and is killed again — a
// self-sustaining crash-loop that only ever ends by hand. Observed live:
// 235 restarts over 17 hours on a cluster that was green in every other
// respect. The fix has two halves: hold the first boot until the cluster has
// settled (the Dashboards hold below, ADR-063) and self-heal the deadlock if
// it happens anyway (`remediate_kibana_deadlock`).

/// #46: three full crash cycles is a pattern, not a flake. One restart is a
/// slow cluster; three means the boot is deterministically dying, which is
/// the deadlock's signature (and harmless to treat even when the cause is
/// something else — see the safety note on `remediate_kibana_deadlock`).
const DASHBOARDS_REMEDIATE_AFTER_RESTARTS: i32 = 3;

/// One remediation pass per episode, same contract as `REMEDIATE_COOLDOWN`.
const DASHBOARDS_REMEDIATE_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(1800);

/// Last dashboards remediation per deployment: when it fired, and whether the
/// pass completed (`None` while in flight — a fact, not an intention).
type DashboardsRemediationLog =
    std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Option<bool>)>>;

fn dashboards_remediation_log() -> &'static DashboardsRemediationLog {
    static LOG: std::sync::OnceLock<DashboardsRemediationLog> = std::sync::OnceLock::new();
    LOG.get_or_init(Default::default)
}

/// TTL cache for the dashboards half, same contract as `diagnosis_cache`: the
/// SSE loop asks every 3s, and the answer is only paid for by deployments
/// that are actually stalled on the rung.
type DashboardsCache = std::sync::Mutex<
    std::collections::HashMap<String, (std::time::Instant, crate::activity::DashboardsBlock)>,
>;

fn dashboards_cache() -> &'static DashboardsCache {
    static CACHE: std::sync::OnceLock<DashboardsCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// #46: the restart budget only counts while the container is still dying —
/// its last termination is at most this old. A deadlocked boot is killed
/// every ~210s by the startup probe and, under `CrashLoopBackOff`, waits at
/// most 5 minutes between tries, so a live loop always has a death well
/// inside the window; three restarts from long ago do not.
const DASHBOARDS_RESTART_WINDOW: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// How long ago a container last terminated, from `lastState.terminated`;
/// `None` when the cluster does not say.
fn last_terminated_ago_of(
    cs: &k8s_openapi::api::core::v1::ContainerStatus,
    now: k8s_openapi::chrono::DateTime<k8s_openapi::chrono::Utc>,
) -> Option<std::time::Duration> {
    cs.last_state
        .as_ref()
        .and_then(|s| s.terminated.as_ref())
        .and_then(|t| t.finished_at.as_ref())
        .and_then(|t| (now - t.0).to_std().ok())
}

/// The pure decision — a restart budget spent recently, cooldown respected —
/// split out so the policy is testable without a cluster, exactly like
/// `should_remediate`.
///
/// The waiting reason is NOT required. The deadlock's own shape (observed
/// live 2026-09-27, k8s 1.34): Dashboards logs "another instance appears to
/// be migrating", the startup probe kills it, it exits 0 (`Completed`) on the
/// SIGTERM and is restarted at once — `Running` with a growing restartCount,
/// never `CrashLoopBackOff`. Requiring that reason armed zero times in five
/// restarts. `CrashLoopBackOff` still counts as "dying now" when the last
/// termination time is unreadable.
fn should_remediate_dashboards(
    restarts: i32,
    waiting_reason: &str,
    last_terminated_ago: Option<std::time::Duration>,
    last_fired_ago: Option<std::time::Duration>,
) -> bool {
    let dying_now = last_terminated_ago.map_or(waiting_reason == "CrashLoopBackOff", |ago| {
        ago <= DASHBOARDS_RESTART_WINDOW
    });
    restarts >= DASHBOARDS_REMEDIATE_AFTER_RESTARTS
        && dying_now
        && last_fired_ago.is_none_or(|ago| ago >= DASHBOARDS_REMEDIATE_COOLDOWN)
}

/// The Kubernetes half of a dashboards-rung stall (#46): restarts and waiting
/// reason of the worst Dashboards container, from the same `pods` read the
/// runtime grant already allows — NOT the container logs (see
/// `DashboardsBlock` for why that refusal stands). Memoized, best-effort per
/// pod, and arms the one-shot remediation when the crash-loop budget is met.
async fn dashboards_block_in(namespace: &str, name: &str) -> crate::activity::DashboardsBlock {
    let key = format!("{namespace}/{name}");
    if let Ok(cache) = dashboards_cache().lock() {
        if let Some((at, hit)) = cache.get(&key) {
            if at.elapsed() < DIAGNOSIS_TTL {
                return hit.clone();
            }
        }
    }

    let mut out = crate::activity::DashboardsBlock::default();
    let mut last_terminated_ago: Option<std::time::Duration> = None;
    let prefix = format!("{name}-dashboards");
    if let Ok(client) = client().await {
        use k8s_openapi::api::core::v1::Pod;
        let pods: Api<Pod> = Api::namespaced(client, namespace);
        if let Ok(list) = pods.list(&ListParams::default()).await {
            for pod in list {
                if !pod
                    .metadata
                    .name
                    .as_deref()
                    .is_some_and(|n| n.starts_with(&prefix))
                {
                    continue;
                }
                let Some(status) = pod.status else { continue };
                for cs in status.container_statuses.unwrap_or_default() {
                    // The worst container is the story; a healthy sibling
                    // replica must not soften it.
                    if cs.restart_count > out.restarts {
                        out.restarts = cs.restart_count;
                        // When it last died — the budget's window.
                        last_terminated_ago =
                            last_terminated_ago_of(&cs, k8s_openapi::chrono::Utc::now());
                    }
                    // The waiting reason of the crash-looping container, kept
                    // verbatim — the panel words it, the wire never does.
                    if let Some(waiting) = cs.state.and_then(|s| s.waiting) {
                        if let Some(reason) = waiting.reason.filter(|r| !r.is_empty()) {
                            out.waiting_reason = reason;
                        }
                    }
                }
            }
        }
    }

    // #46: arm the one-shot remediation and surface what a PREVIOUS pass did,
    // the same contract as the #27 half above.
    let last = dashboards_remediation_log()
        .lock()
        .ok()
        .and_then(|m| m.get(&key).cloned());
    if claim_remediation(dashboards_remediation_log(), &key, |ago| {
        should_remediate_dashboards(out.restarts, &out.waiting_reason, last_terminated_ago, ago)
            .then_some(())
    })
    .is_some()
    {
        let (ns, nm) = (namespace.to_string(), name.to_string());
        tracing::warn!(
            "#46 dashboards remediation armed for {ns}/{nm}: {} restarts ({})",
            out.restarts,
            out.waiting_reason
        );
        tokio::spawn(async move {
            let ok = remediate_kibana_deadlock(&ns, &nm).await;
            if let Ok(mut log) = dashboards_remediation_log().lock() {
                log.insert(format!("{ns}/{nm}"), (std::time::Instant::now(), Some(ok)));
            }
        });
    }
    if let Some((_, Some(_))) = last {
        out.remediated = true;
    }

    if let Ok(mut cache) = dashboards_cache().lock() {
        cache.retain(|_, (at, _)| at.elapsed() < DIAGNOSIS_TTL * 20);
        cache.insert(key, (std::time::Instant::now(), out.clone()));
    }
    out
}

/// Container restarts of a deployment's node-pool pods and of its Dashboards
/// pods, each summed across containers — for the ADR-060 cluster profile.
/// Cumulative since each pod was created, so a roll resets it. The same `pods`
/// read `dashboards_block_in`/`node_pod_block_in` make, but side-effect free:
/// those two arm remediations, and a read-only export must never do that.
/// `None` when the pods could not be listed.
pub async fn pod_restarts(dep: &Deployment) -> Option<(i64, i64)> {
    use k8s_openapi::api::core::v1::Pod;
    let client = client().await.ok()?;
    let pods: Api<Pod> = Api::namespaced(client, dep.namespace());
    let list = pods.list(&ListParams::default()).await.ok()?;
    let dash_prefix = format!("{}-dashboards", dep.name());
    let (mut nodes, mut dashboards) = (0i64, 0i64);
    for pod in list {
        let name = pod.metadata.name.as_deref().unwrap_or_default();
        // A node of any pool (ADR-077), matched by its whole name.
        let slot = if crate::topology::pool_of_pod(dep.name(), name).is_some() {
            &mut nodes
        } else if name.starts_with(&dash_prefix) {
            &mut dashboards
        } else {
            continue;
        };
        let statuses = pod.status.and_then(|s| s.container_statuses);
        *slot += statuses
            .unwrap_or_default()
            .iter()
            .map(|cs| i64::from(cs.restart_count))
            .sum::<i64>();
    }
    Some((nodes, dashboards))
}

/// TTL cache for the node-pod half (#97), same contract as `diagnosis_cache`:
/// the SSE loop asks every 3s, and the answer is only paid for by deployments
/// that are actually stalled.
type NodePodCache = std::sync::Mutex<
    std::collections::HashMap<String, (std::time::Instant, crate::activity::NodesBlock)>,
>;

fn node_pod_cache() -> &'static NodePodCache {
    static CACHE: std::sync::OnceLock<NodePodCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The node-pool pods' half of a stall (#97): the worst container's restart
/// count, `lastState.terminated` (reason, exit code) and waiting reason, from
/// the same `pods` read `node_pool_age_secs` already makes — NOT the container
/// logs (see [`crate::activity::NodesBlock`] for why that refusal stands, and
/// ADR-044 for the grant it would need). Memoized per [`DIAGNOSIS_TTL`], and
/// only ever called for a deployment `activity::evaluate` already called
/// stalled, so an unstalled deployment pays nothing.
///
/// "Worst" is the most-restarted container across the pool — the one whose
/// death is the story; a healthy sibling must not soften it, the same rule
/// `dashboards_block_in` applies. Whether the loop is a probe-kill loop is
/// [`crate::activity::is_probe_kill_loop`]'s call, fed with the "probe"
/// spelling from the waiting/terminated reason chain when the cluster says it.
async fn node_pod_block_in(namespace: &str, name: &str) -> crate::activity::NodesBlock {
    let key = format!("{namespace}/{name}");
    if let Ok(cache) = node_pod_cache().lock() {
        if let Some((at, hit)) = cache.get(&key) {
            if at.elapsed() < DIAGNOSIS_TTL {
                return hit.clone();
            }
        }
    }

    let mut out = crate::activity::NodesBlock::default();
    if let Ok(client) = client().await {
        use k8s_openapi::api::core::v1::Pod;
        let pods: Api<Pod> = Api::namespaced(client, namespace);
        if let Ok(list) = pods.list(&ListParams::default()).await {
            for pod in list {
                // A node of any pool (ADR-077), matched by its whole name.
                let pool = pod
                    .metadata
                    .name
                    .as_deref()
                    .and_then(|n| crate::topology::pool_of_pod(name, n));
                if pool.is_none() {
                    continue;
                }
                let Some(status) = pod.status else { continue };
                let pod_name = pod.metadata.name.clone().unwrap_or_default();
                for cs in status.container_statuses.unwrap_or_default() {
                    // The worst container is the story; a healthy sibling
                    // replica must not soften it (same rule as the
                    // Dashboards half).
                    if cs.restart_count <= out.restarts {
                        continue;
                    }
                    let waiting = cs.state.and_then(|s| s.waiting);
                    let terminated = cs.last_state.and_then(|s| s.terminated);
                    // "Startup probe failed" / "failed startup probe" —
                    // wherever the waiting/terminated reason chain says it,
                    // the loop is a probe's. Borrowed first, moved after.
                    let chain = [
                        waiting.as_ref().and_then(|w| w.reason.as_deref()),
                        waiting.as_ref().and_then(|w| w.message.as_deref()),
                        terminated.as_ref().and_then(|t| t.reason.as_deref()),
                        terminated.as_ref().and_then(|t| t.message.as_deref()),
                    ];
                    let probe_named = chain
                        .iter()
                        .flatten()
                        .any(|s| s.to_ascii_lowercase().contains("probe"));
                    out.restarts = cs.restart_count;
                    out.pod = pod_name.clone();
                    out.container = cs.name.clone();
                    // The cluster's own vocabulary, kept verbatim — the
                    // panel words it, the wire never does.
                    out.waiting_reason = waiting
                        .and_then(|w| w.reason)
                        .filter(|r| !r.is_empty())
                        .unwrap_or_default();
                    if let Some(term) = terminated {
                        out.last_reason = term.reason.filter(|r| !r.is_empty()).unwrap_or_default();
                        // 143 = the kubelet's SIGTERM — the probe-kill
                        // signature `is_probe_kill_loop` looks for.
                        out.last_exit_code = term.exit_code;
                    }
                    out.probe_kill = crate::activity::is_probe_kill_loop(
                        out.restarts,
                        &out.last_reason,
                        out.last_exit_code,
                        probe_named,
                    );
                }
            }
        }
    }

    if let Ok(mut cache) = node_pod_cache().lock() {
        // Deleted deployments would otherwise leak an entry each (same
        // retention as the other two halves).
        cache.retain(|_, (at, _)| at.elapsed() < DIAGNOSIS_TTL * 20);
        cache.insert(key, (std::time::Instant::now(), out.clone()));
    }
    out
}

/// Break the `.kibana_1` migration deadlock (#46): hold Dashboards at zero
/// replicas, delete the dead index, release the hold. The same sequence that
/// recovered the incident cluster by hand (65 seconds after 17 hours of
/// crash-looping), expressed through the CR (ADR-063): the operator renders
/// the Dashboards Deployment from `spec.dashboards.replicas` and reverts any
/// direct edit of the Deployment within a second, so a scale written to the
/// Deployment itself would never quiesce anything.
///
/// **Why deleting `.kibana_1` is always safe here.** The remediation only
/// ever arms from `dashboards_block_in`, which `status_from` only calls on
/// the `dashboards` rung — meaning the Deployment has never had a ready
/// replica, so Dashboards has never served a request, so the index cannot
/// hold anything but aborted migration state. It must never be reachable for
/// a deployment past the rung.
///
/// Best-effort by design: a failed step is loud, logged, and retried only
/// after the cooldown. A backend that dies between the hold and the release
/// leaves the hold annotation on the CR, and the sampler's
/// `reconcile_dashboards_hold` releases it — the in-flight guard there only
/// defers to a pass this process is still running.
async fn remediate_kibana_deadlock(namespace: &str, name: &str) -> bool {
    let Ok(client) = client().await else {
        return false;
    };
    let api = cluster_api_in(&client, namespace);

    // 1. Quiesce: no Dashboards pod may be mid-boot against the index we are
    //    about to delete.
    if let Err(e) = api
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(&dashboards_hold_patch(Some(DASHBOARDS_HOLD_REMEDIATION), 1)),
        )
        .await
    {
        tracing::warn!("#46 dashboards hold on {namespace}/{name} failed: {e:#}");
        return false;
    }
    for _ in 0..20 {
        let pods_gone = match dashboards_pod_count(&client, namespace, name).await {
            Some(n) => n == 0,
            None => false,
        };
        if pods_gone {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }

    // 2. Delete the dead index with the admin credentials the deployment
    //    already carries for exactly this class of call.
    let base = crate::recipes::os_base_in(name, namespace);
    let deleted = async {
        let http = crate::recipes::http().ok()?;
        let (user, pass) = admin_creds_in(namespace, name).await;
        let resp = http
            .delete(format!("{base}/.kibana_1"))
            .basic_auth(&user, Some(&pass))
            .timeout(DIAGNOSIS_TIMEOUT)
            .send()
            .await
            .ok()?;
        resp.status().is_success().then_some(true)
    }
    .await
    .unwrap_or(false);

    // 3. Let it boot fresh: a clean migration on a settled cluster completes
    //    in seconds, well inside the operator's probe budget — at the replicas
    //    the person asked for (ADR-077 amendment 4).
    let desired = api
        .get(name)
        .await
        .map(|o| dashboards_desired_of(o.metadata.annotations.as_ref()))
        .unwrap_or(1);
    if let Err(e) = api
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(&dashboards_hold_patch(None, desired)),
        )
        .await
    {
        tracing::warn!(
            "#46 dashboards release on {namespace}/{name} failed: {e:#} \
             (the sampler releases the hold on its next tick)"
        );
        return false;
    }
    if deleted {
        tracing::warn!(
            "#46 remediation for {namespace}/{name}: deleted the dead .kibana_1 and \
             restarted Dashboards"
        );
    } else {
        tracing::warn!(
            "#46 index delete for {namespace}/{name} failed; Dashboards was restarted anyway"
        );
    }
    deleted
}

/// Seconds since the newest Dashboards pod was created; `0` when there is no
/// pod or the list failed — the same "unmeasured is never a stall" contract
/// as `node_pool_age_secs`.
async fn dashboards_pod_age_secs(client: &Client, namespace: &str, name: &str) -> i64 {
    use k8s_openapi::api::core::v1::Pod;
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let Ok(list) = pods.list(&ListParams::default()).await else {
        return 0;
    };
    let prefix = format!("{name}-dashboards-");
    let now = k8s_openapi::chrono::Utc::now();
    list.into_iter()
        .filter(|p| {
            p.metadata
                .name
                .as_deref()
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .filter_map(|p| {
            p.metadata
                .creation_timestamp
                .map(|t| (now - t.0).num_seconds())
        })
        .min()
        .unwrap_or(0)
        .max(0)
}

/// Dashboards pods currently existing for a deployment, `None` when the list
/// failed (which must read as "cannot proceed", not "zero").
async fn dashboards_pod_count(client: &Client, namespace: &str, name: &str) -> Option<i32> {
    use k8s_openapi::api::core::v1::Pod;
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let list = pods.list(&ListParams::default()).await.ok()?;
    let prefix = format!("{name}-dashboards");
    Some(
        list.into_iter()
            .filter(|p| {
                p.metadata
                    .name
                    .as_deref()
                    .is_some_and(|n| n.starts_with(&prefix))
            })
            .count() as i32,
    )
}

// ───────────── Dashboards first-boot hold (#46, ADR-063) ────────────────────
//
// What the Dashboards Deployment needs to survive its first boot — a longer
// startup budget, a `Recreate` strategy — is not ours to set: operator
// 3.0.x renders both as constants (probe 10s + 10 × 20s, `RollingUpdate`),
// exposes neither on `spec.dashboards`, and reverts a patch of either within
// a second of it landing. What the CR does expose is `spec.dashboards.replicas`,
// so the intent is expressed there instead: the first boot does not happen
// until the cluster has settled, where the migration takes seconds and the
// fixed budget is ample. The `.kibana_1` remediation uses the same hold.
//
// A zero is not stored as sent. The operator's first write to a new CR (the
// full-object update that adds its finalizers) serializes its Go type, where
// `replicas` is `int32` with `omitempty` — so 0 is dropped, and the CRD's
// `default: 1` puts a one back (observed live 2026-09-26, 3 of 3 creates).
// The hold is therefore ENFORCED, not just written: a short watch right after
// create re-asserts it once the operator has made that write, and the sampler
// re-asserts it on every tick as the backstop for any later full update.

/// Annotation carrying an active Dashboards hold; its value is the reason
/// (`first-boot` or `remediation`), for whoever reads the CR by hand. Present
/// means `spec.dashboards.replicas` should be 0 and is enforced to be.
const LABEL_DASHBOARDS_HOLD: &str = "veloxsearch.ai/dashboards-hold";
const DASHBOARDS_HOLD_FIRST_BOOT: &str = "first-boot";
const DASHBOARDS_HOLD_REMEDIATION: &str = "remediation";

/// Past this CR age an initialized cluster whose nodes have stopped moving
/// gets its Dashboards even if it is not green. The hold exists to wait out
/// settling, and a cluster that stays yellow (a replica that cannot be
/// placed, e.g. single-copy storage) must not be left without Dashboards
/// forever — booting on a yellow cluster is what happened before the hold,
/// with the remediation as the backstop. It is NOT an escape from a roll:
/// see [`should_release_dashboards`].
const DASHBOARDS_HOLD_MAX_SECS: i64 = 20 * 60;

/// The finalizer the operator adds in its first full update of a new CR —
/// the write that drops a zero `replicas`. Once it is on the CR and the hold
/// still reads 0, the post-create watch has done its job.
const OPERATOR_FINALIZER: &str = "Opensearch";

/// Post-create watch: poll this often, for at most this many polls. The
/// operator's first write lands within seconds of the apply; the bound only
/// covers a slow operator, and the sampler takes over after it.
const HOLD_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
const HOLD_WATCH_POLLS: u32 = 90;

/// The pools an apply writes (ADR-077). A save — a topology read off the CR —
/// edits the hot pool's size and nothing else, every other pool restated as
/// read. A new deployment gets its tiers, or the one-pool legacy topology up
/// to 5 nodes (dedicated masters above, decision 6). Then the CPU the request
/// names (amendment 3), applied last so it wins over a tier's or a preset's.
#[allow(clippy::too_many_arguments)]
fn topology_for_apply(
    existing: Option<crate::topology::Topology>,
    new_tiers: Option<&crate::topology::TierSet>,
    replicas: u32,
    disk: &str,
    mem: &str,
    sizing_cpu: (&str, &str),
    zones: u32,
    name: &str,
    cpu: &crate::tiers::CpuMap,
    dedicated: &BTreeMap<crate::topology::PoolKind, Option<crate::topology::TierSize>>,
) -> Result<crate::topology::Topology> {
    use crate::topology::PoolKind;
    let new_size = |kind: PoolKind| dedicated.get(&kind).and_then(Option::as_ref);
    let topology = match (existing, new_tiers) {
        // A save never rewrites a CPU it was not given (amendment 3): the
        // Config form sends the hot CPU in `cpu` when it changes — following
        // the preset or the memory there — so the size preset (all the form
        // otherwise knows) cannot restart every hot node on a no-change save.
        // Its dedicated pools (amendment 4) are added, resized or removed as
        // named, a new one spread over the zones the CR already has.
        (Some(t), _) => {
            let mut t = t.with_hot(replicas, disk, mem, None);
            for (kind, size) in dedicated {
                t = match size {
                    Some(size) => t.with_dedicated(*kind, size, zones, name)?,
                    None => t.without(*kind)?,
                };
            }
            t
        }
        (None, Some(set)) => crate::topology::Topology::tiered(set)
            .with_new_dedicated(new_size(PoolKind::Ml), new_size(PoolKind::Coord))
            .with_zones(zones, name),
        (None, None) => {
            crate::topology::Topology::untiered(replicas, disk, mem, sizing_cpu.0, sizing_cpu.1)
                .with_new_dedicated(new_size(PoolKind::Ml), new_size(PoolKind::Coord))
                .with_zones(zones, name)
        }
    };
    topology.with_cpu(cpu)
}

/// A save's early refusal, before anything is written: the dedicated pools
/// it edits are applied first, then the CPU it names — so a CPU named for a
/// pool the same save adds is that pool's (the Config tab sends one when it
/// is typed), and one for a pool neither held nor added is a 400
/// ([`crate::topology::PoolEditError`]). Zones do not matter to the check.
fn save_pool_check(
    existing: &crate::topology::Topology,
    dedicated: &BTreeMap<crate::topology::PoolKind, Option<crate::topology::TierSize>>,
    cpu: &crate::tiers::CpuMap,
) -> Result<()> {
    let mut t = existing.clone();
    for (kind, size) in dedicated {
        t = match size {
            Some(size) => t.with_dedicated(*kind, size, 1, "")?,
            None => t.without(*kind)?,
        };
    }
    t.with_cpu(cpu).map(|_| ())
}

/// Whether a save grows a dedicated pool's disk — the only case that needs
/// the StorageClass asked whether volumes expand.
fn dedicated_disk_grows(
    before: Option<&crate::topology::Topology>,
    dedicated: &BTreeMap<crate::topology::PoolKind, Option<crate::topology::TierSize>>,
) -> bool {
    let Some(before) = before else {
        return false;
    };
    dedicated.iter().any(|(kind, size)| {
        let was = before.pools().iter().find(|p| p.kind == *kind);
        match (was, size) {
            (Some(p), Some(s)) => {
                crate::capacity::parse_qty_bytes(&s.disk)
                    > crate::capacity::parse_qty_bytes(&p.disk)
            }
            _ => false,
        }
    })
}

/// The resize guard (#16) on every dedicated pool a save resizes: a disk
/// never shrinks, and grows only where volumes expand. A refusal is the
/// request's ([`crate::topology::PoolEditError`], a 400).
fn dedicated_disk_check(
    before: Option<&crate::topology::Topology>,
    dedicated: &BTreeMap<crate::topology::PoolKind, Option<crate::topology::TierSize>>,
    sc_allows_expansion: Option<bool>,
) -> Result<()> {
    let Some(before) = before else {
        return Ok(());
    };
    for (kind, size) in dedicated {
        let (Some(was), Some(size)) = (before.pools().iter().find(|p| p.kind == *kind), size)
        else {
            continue;
        };
        disk_resize_check(&was.disk, &size.disk, sc_allows_expansion).map_err(|e| {
            crate::topology::PoolEditError(format!("{} pool: {e:#}", kind.component()))
        })?;
    }
    Ok(())
}

/// `spec.dashboards` as `create_cluster` applies it. Pure, so the rendering
/// is testable without a cluster.
fn dashboards_spec(
    version: &str,
    replicas: i64,
    cpu: (&str, &str),
    memory: (&str, &str),
) -> serde_json::Value {
    serde_json::json!({
        "enable": true,
        "version": version,
        "replicas": replicas,
        "resources": {
            "requests": { "memory": memory.0, "cpu": cpu.0 },
            "limits": { "memory": memory.1, "cpu": cpu.1 }
        }
    })
}

/// `spec.dashboards`' memory `(request, limit)` as stored, when both are there.
fn dashboards_memory_of(data: &serde_json::Value) -> Option<(String, String)> {
    let at = |side: &str| {
        data.pointer(&format!("/spec/dashboards/resources/{side}/memory"))
            .and_then(|v| v.as_str())
            .map(String::from)
    };
    Some((at("requests")?, at("limits")?))
}

/// The Dashboards memory an apply writes (ADR-077 amendment 4): the one the
/// request names, as one number (request = limit, ADR-035); else what the CR
/// carries — a save never moves it — else, on a CR without any, the
/// `512Mi`/`1Gi` every earlier version wrote; on a new deployment
/// [`crate::tiers::DASHBOARDS_MEMORY`].
fn dashboards_memory_for_apply(
    existing: Option<&serde_json::Value>,
    named: Option<&str>,
) -> (String, String) {
    if let Some(m) = named {
        return (m.to_string(), m.to_string());
    }
    match existing {
        Some(cr) => dashboards_memory_of(cr).unwrap_or_else(|| ("512Mi".into(), "1Gi".into())),
        None => (
            crate::tiers::DASHBOARDS_MEMORY.into(),
            crate::tiers::DASHBOARDS_MEMORY.into(),
        ),
    }
}

/// Annotation carrying the Dashboards replica count the person asked for
/// (ADR-077 amendment 4). `spec.dashboards.replicas` cannot hold it: it is 0
/// while a hold is on, and the hold's release must know what to start.
const LABEL_DASHBOARDS_REPLICAS: &str = "veloxsearch.ai/dashboards-replicas";

/// The Dashboards replicas the CR records having been asked for
/// (`LABEL_DASHBOARDS_REPLICAS`); absent, unparseable or 0 = nobody asked.
fn dashboards_recorded_of(annotations: Option<&BTreeMap<String, String>>) -> Option<u32> {
    annotations
        .and_then(|a| a.get(LABEL_DASHBOARDS_REPLICAS))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| *n > 0)
}

/// The desired Dashboards replicas a CR records; absent, unparseable or 0
/// reads as 1 — what every deployment before the annotation runs.
fn dashboards_desired_of(annotations: Option<&BTreeMap<String, String>>) -> u32 {
    dashboards_recorded_of(annotations).unwrap_or(1)
}

/// `spec.dashboards.replicas` for an apply: while a hold is on the stored
/// value stays (0 — the release starts Dashboards, a save never does), else
/// the desired count — when someone asked for one (the request or the
/// annotation). A CR nobody sized keeps what it runs: a legacy Dashboards
/// scaled by hand is not reset to 1 by an unrelated save.
fn dashboards_replicas_for_apply(stored: i64, held: bool, desired: Option<u32>) -> i64 {
    match desired {
        Some(desired) if !held => i64::from(desired),
        _ => stored,
    }
}

/// `spec.dashboards`' CPU `(request, limit)` as stored, when both are there.
fn dashboards_cpu_of(data: &serde_json::Value) -> Option<(String, String)> {
    let at = |side: &str| {
        data.pointer(&format!("/spec/dashboards/resources/{side}/cpu"))
            .and_then(|v| v.as_str())
            .map(String::from)
    };
    Some((at("requests")?, at("limits")?))
}

/// What Dashboards runs with, for the fit: its CPU and memory requests and
/// its desired replicas.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DashboardsRes {
    cpu: String,
    memory: String,
    replicas: u32,
}

/// Dashboards' pods for the fit (ADR-077 amendments 3 and 4): every desired
/// replica on a create (`before` = `None`), and again when its CPU or memory
/// changes — its Deployment surges a new pod before the old one goes, so
/// nothing is given back. A replica change at the same size rolls nothing:
/// more replicas start only the added ones, fewer start none.
fn dashboards_demand(
    now: &DashboardsRes,
    before: Option<&DashboardsRes>,
) -> Vec<crate::capacity::PodDemand> {
    let millis = |q: &str| crate::tiers::parse_cpu_millis(q).unwrap_or(0);
    let bytes = crate::capacity::parse_qty_bytes;
    let same_size = |b: &DashboardsRes| {
        millis(&b.cpu) == millis(&now.cpu) && bytes(&b.memory) == bytes(&now.memory)
    };
    let starts = match before {
        Some(b) if same_size(b) => now.replicas.saturating_sub(b.replicas),
        _ => now.replicas,
    };
    (0..starts)
        .map(|_| crate::capacity::PodDemand {
            pool: "dashboards".into(),
            cpu_millis: millis(&now.cpu),
            mem_bytes: bytes(&now.memory),
            spread: false,
        })
        .collect()
}

/// What the running pods of `kinds` request, by the server they run on: a
/// save's give-back to the fit ([`crate::capacity::with_give_back`]).
async fn own_requests(
    client: &Client,
    dep: &Deployment,
    kinds: &[crate::topology::PoolKind],
) -> Result<BTreeMap<String, (u64, u64)>> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), dep.namespace());
    let mut out: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for pod in pods.list(&ListParams::default()).await? {
        let name = pod.metadata.name.clone().unwrap_or_default();
        let Some(kind) = crate::topology::pool_of_pod(dep.name(), &name) else {
            continue;
        };
        let Some(spec) = pod.spec.as_ref().filter(|_| kinds.contains(&kind)) else {
            continue;
        };
        let Some(node) = spec.node_name.clone() else {
            continue;
        };
        let (cpu, mem) = crate::capacity::pod_request(spec);
        let e = out.entry(node).or_default();
        e.0 += cpu;
        e.1 += mem;
    }
    Ok(out)
}

/// The Dashboards CPU an apply writes (ADR-077 amendment 3): the one the
/// request names, else what the CR carries — a save never moves it — else,
/// on a CR written before Dashboards had any, the `200m`/`500m` every
/// earlier version wrote, and on a new deployment [`crate::tiers::DASHBOARDS_CPU`].
fn dashboards_cpu_for_apply(
    existing: Option<&serde_json::Value>,
    cpu: &crate::tiers::CpuMap,
) -> (String, String) {
    if let Some(named) = cpu.get(&crate::tiers::CpuPool::Dashboards) {
        return named.clone();
    }
    match existing {
        Some(cr) => dashboards_cpu_of(cr).unwrap_or_else(|| ("200m".into(), "500m".into())),
        None => (crate::tiers::DASHBOARDS_CPU.into(), "500m".into()),
    }
}

/// `spec.dashboards.replicas` as stored. Absent reads as the CRD default
/// (1), which is exactly what the API server would store for it.
fn dashboards_replicas_of(data: &serde_json::Value) -> i64 {
    data.pointer("/spec/dashboards/replicas")
        .and_then(|v| v.as_i64())
        .unwrap_or(1)
}

/// The hold reason a CR carries, if any.
fn dashboards_hold_of(
    annotations: Option<&std::collections::BTreeMap<String, String>>,
) -> Option<String> {
    annotations
        .and_then(|a| a.get(LABEL_DASHBOARDS_HOLD))
        .filter(|r| !r.is_empty())
        .cloned()
}

/// JSON merge patch that places (`Some(reason)`) or releases (`None`) the
/// hold. Replicas and annotation move in ONE request, so a CR can never say
/// "released" while still at zero. Merge rather than apply: the same idiom
/// as the version bump (`patch_version`) — it touches exactly these fields.
fn dashboards_hold_patch(reason: Option<&str>, desired: u32) -> serde_json::Value {
    serde_json::json!({
        "metadata": { "annotations": { LABEL_DASHBOARDS_HOLD: reason } },
        "spec": { "dashboards": { "replicas": if reason.is_some() { 0 } else { desired } } }
    })
}

/// How long the node pool must have been still — no node pod created — before
/// a settled verdict is trusted for the release. The operator restarts a node
/// right after the security bootstrap, and the CR's `health` lags that
/// restart: observed live 2026-09-27, a release on a CR "green" 18s after
/// nodes-0 was re-created, while the real health went unknown → red →
/// yellow. Two minutes covers the node's boot and its replica recovery on
/// the sizes velox creates.
const DASHBOARDS_RELEASE_QUIET_SECS: i64 = 120;

/// The release decision. Normally: velox's own verdict says everything but
/// Dashboards has settled (`activity::nodes_settled_of` — nodes ready and on
/// their revision, security initialized, green, nothing rolling) AND the node
/// pool has been still for [`DASHBOARDS_RELEASE_QUIET_SECS`].
///
/// As a ceiling: an initialized cluster past [`DASHBOARDS_HOLD_MAX_SECS`]
/// gets Dashboards even if it never turns green — but only once its nodes
/// have stopped moving (`nodes_steady`: every node ready and on the current
/// revision) and have been still for the same quiet period. The ceiling is
/// the escape for a cluster that is up and stays yellow, not for one that is
/// still rolling: observed live 2026-09-27, a post-bootstrap rolling restart
/// ran past 20 minutes and the age-only ceiling released 19s after a node
/// pod was re-created, so Dashboards migrated on a red cluster (2/3 nodes).
fn should_release_dashboards(
    nodes_settled: bool,
    nodes_steady: bool,
    nodes_quiet_secs: i64,
    initialized: bool,
    cr_age_secs: i64,
) -> bool {
    let quiet = nodes_quiet_secs >= DASHBOARDS_RELEASE_QUIET_SECS;
    (nodes_settled && quiet)
        || (initialized && nodes_steady && quiet && cr_age_secs >= DASHBOARDS_HOLD_MAX_SECS)
}

/// No node is rolling: every node the CR asks for is ready and on the
/// StatefulSet's current revision — [`should_release_dashboards`]'s ceiling
/// precondition, read off the same `Status` the settled verdict comes from.
fn nodes_steady(ready: i32, updated: i32, desired: i32) -> bool {
    desired > 0 && ready == desired && updated == desired
}

/// One step of the hold, decided from what the cluster says now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldStep {
    /// No hold, or a hold already in force.
    Nothing,
    /// The hold is on the CR but the stored replicas are not 0 (the
    /// operator's full update dropped the zero): write 0 again.
    Enforce,
    /// The reason for the hold has passed: replicas 1, annotation removed.
    Release,
    /// A Dashboards replica is already Ready — the hold was lost and the
    /// first boot happened anyway. Scaling a serving Dashboards to zero
    /// would be an outage that protects nothing, so the annotation goes —
    /// and replicas below the desired count are raised to it, never lowered.
    /// Only when the CR already asks for replicas: one still at 0 is a
    /// [`HoldStep::Release`], or the operator scales the serving replica
    /// away and nothing is left to bring it back (#160).
    ClearStale,
}

/// The pure decision behind every hold write. Order matters: a serving
/// Dashboards is never scaled down, a released hold is never re-enforced.
fn dashboards_hold_step(
    held: bool,
    stored_replicas: i64,
    dashboards_serving: bool,
    release_due: bool,
) -> HoldStep {
    if !held {
        HoldStep::Nothing
    } else if dashboards_serving && stored_replicas != 0 {
        HoldStep::ClearStale
    } else if dashboards_serving || release_due {
        HoldStep::Release
    } else if stored_replicas != 0 {
        HoldStep::Enforce
    } else {
        HoldStep::Nothing
    }
}

/// The merge patch for one step, pinned to the `resourceVersion` the step was
/// decided on: a concurrent write (a release by the sampler, a save) makes the
/// API server refuse it with a conflict instead of letting a stale decision
/// land — an `Enforce` racing a `Release` must never leave a zero behind
/// without the annotation that gets it released.
fn hold_step_patch(
    step: HoldStep,
    resource_version: &str,
    desired: u32,
    stored: i64,
) -> Option<serde_json::Value> {
    let mut patch = match step {
        HoldStep::Nothing => return None,
        HoldStep::Enforce => serde_json::json!({ "spec": { "dashboards": { "replicas": 0 } } }),
        HoldStep::Release => dashboards_hold_patch(None, desired),
        // ADR-077 amendment 4: a create that asked for more replicas than
        // the operator stored (#160) is brought up to them — scaling a
        // serving Dashboards UP loses nothing; it is never scaled down here.
        HoldStep::ClearStale if stored < i64::from(desired) => serde_json::json!({
            "metadata": { "annotations": { LABEL_DASHBOARDS_HOLD: null } },
            "spec": { "dashboards": { "replicas": desired } }
        }),
        HoldStep::ClearStale => serde_json::json!({
            "metadata": { "annotations": { LABEL_DASHBOARDS_HOLD: null } }
        }),
    };
    patch["metadata"]["resourceVersion"] = serde_json::Value::String(resource_version.into());
    Some(patch)
}

/// A Dashboards replica is Ready right now. Unlike `dashboards_ready_in`, a
/// missing Deployment reads as NOT serving: right after create it simply has
/// not been rendered yet.
async fn dashboards_serving_in(client: &Client, namespace: &str, name: &str) -> bool {
    use k8s_openapi::api::apps::v1::Deployment;
    let api: Api<Deployment> = Api::namespaced(client.clone(), namespace);
    matches!(
        api.get_opt(&format!("{name}-dashboards")).await,
        Ok(Some(d)) if d.status.as_ref().and_then(|s| s.ready_replicas).unwrap_or(0) >= 1
    )
}

/// Decide and write one hold step for a CR just read, given whether the
/// release is due (`release_due` — the caller's call, see
/// [`reconcile_dashboards_hold`]). Returns the step taken (`Nothing` when the
/// write was refused — the next poll decides again).
async fn apply_hold_step(
    client: &Client,
    namespace: &str,
    obj: &DynamicObject,
    release_due: bool,
) -> HoldStep {
    let name = obj.metadata.name.clone().unwrap_or_default();
    let held = dashboards_hold_of(obj.metadata.annotations.as_ref()).is_some();
    if !held {
        return HoldStep::Nothing;
    }
    let step = dashboards_hold_step(
        held,
        dashboards_replicas_of(&obj.data),
        dashboards_serving_in(client, namespace, &name).await,
        release_due,
    );
    let rv = obj.metadata.resource_version.clone().unwrap_or_default();
    let desired = dashboards_desired_of(obj.metadata.annotations.as_ref());
    let Some(patch) = hold_step_patch(step, &rv, desired, dashboards_replicas_of(&obj.data)) else {
        return HoldStep::Nothing;
    };
    match cluster_api_in(client, namespace)
        .patch(&name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
    {
        Ok(_) => {
            tracing::info!("#46 Dashboards hold of {namespace}/{name}: {step:?}");
            step
        }
        Err(e) => {
            tracing::debug!("#46 Dashboards hold step {step:?} on {namespace}/{name}: {e:#}");
            HoldStep::Nothing
        }
    }
}

/// Keep a new deployment's hold in force through the operator's first write
/// (see the section note): poll the CR, re-assert the zero it drops, and stop
/// once the operator's finalizer is on a CR that still reads 0 — or the hold
/// is gone (released, or cleared because Dashboards is already serving).
/// Spawned from `create_cluster`, never awaited; the sampler's
/// [`reconcile_dashboards_hold`] is the backstop if this task dies with the
/// backend or outlives its bound.
async fn watch_new_dashboards_hold(namespace: String, name: String) {
    for _ in 0..HOLD_WATCH_POLLS {
        if let Ok(client) = client().await {
            if let Ok(Some(obj)) = cluster_api_in(&client, &namespace).get_opt(&name).await {
                if dashboards_hold_of(obj.metadata.annotations.as_ref()).is_none() {
                    tracing::info!(
                        "#46 post-create Dashboards hold watch of {namespace}/{name} stopped: \
                         the hold is gone"
                    );
                    return;
                }
                let operator_wrote = obj
                    .metadata
                    .finalizers
                    .as_ref()
                    .is_some_and(|f| f.iter().any(|x| x == OPERATOR_FINALIZER));
                if operator_wrote && dashboards_replicas_of(&obj.data) == 0 {
                    tracing::info!(
                        "#46 post-create Dashboards hold watch of {namespace}/{name} stopped: \
                         the operator's first write is in and the hold reads 0"
                    );
                    return;
                }
                // Enforce only: releasing is the sampler's call, on velox's
                // own settled verdict.
                apply_hold_step(&client, &namespace, &obj, false).await;
            }
        }
        tokio::time::sleep(HOLD_WATCH_INTERVAL).await;
    }
    tracing::info!(
        "#46 post-create Dashboards hold watch of {namespace}/{name} stopped at its \
         bound; the sampler keeps enforcing the hold"
    );
}

/// Enforce or release a Dashboards hold — called by the sampler every tick
/// for every deployment (the #47 re-arm is the precedent), so the state lives
/// on the CR and a backend restart resumes it; a CR without the annotation
/// costs one GET and nothing else.
pub async fn reconcile_dashboards_hold(dep: &Deployment) {
    // A remediation this process is still running owns its own hold; the
    // sampler only picks up a hold whose remediation died with a backend.
    let key = format!("{}/{}", dep.namespace(), dep.name());
    let in_flight = dashboards_remediation_log()
        .lock()
        .ok()
        .is_some_and(|m| matches!(m.get(&key), Some((_, None))));
    if in_flight {
        return;
    }
    let Ok(client) = client().await else {
        return;
    };
    let Ok(Some(obj)) = os_api(&client, dep).get_opt(dep.name()).await else {
        return;
    };
    if dashboards_hold_of(obj.metadata.annotations.as_ref()).is_none() {
        return;
    }
    // Only a held deployment pays for the full evaluation: the release waits
    // on velox's own verdict, not the CR's lagging `health`.
    // An unreadable status is neither settled nor steady: the hold stays,
    // and the next tick asks again.
    let (nodes_settled, nodes_steady) = match get_deployment(dep).await {
        Ok(Some(st)) => (
            st.activity.nodes_settled,
            nodes_steady(st.nodes_ready, st.nodes_updated, st.nodes_desired),
        ),
        _ => (false, false),
    };
    let created = obj.metadata.creation_timestamp.as_ref();
    let quiet = node_pool_age_secs(&client, dep.namespace(), dep.name(), created).await;
    let initialized = obj
        .data
        .pointer("/status/initialized")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let age = created
        .map(|t| (k8s_openapi::chrono::Utc::now() - t.0).num_seconds())
        .unwrap_or(0);
    let release_due =
        should_release_dashboards(nodes_settled, nodes_steady, quiet, initialized, age);
    // Re-read so the write is pinned to a fresh resourceVersion: the
    // evaluation above takes long enough for an operator status write to
    // land, which would otherwise turn every release into a conflict.
    let Ok(Some(obj)) = os_api(&client, dep).get_opt(dep.name()).await else {
        return;
    };
    apply_hold_step(&client, dep.namespace(), &obj, release_due).await;
}

/// Message of the most recent `Warning`/`Upgrade` Event on a deployment's CR.
///
/// This is the operator's ONLY record of a rejected version: its upgrade
/// reconciler emits the event and returns a terminal error that leaves the
/// other reconcilers running, so nothing on the CR's status changes. Read-only
/// and best-effort — an events lookup that fails must never break a status
/// read (the `events` verb is already in the runtime ClusterRole).
async fn last_upgrade_warning(client: &Client, name: &str) -> Option<String> {
    use k8s_openapi::api::core::v1::Event;
    let events: Api<Event> = Api::namespaced(client.clone(), ns());
    let lp = ListParams::default().fields(&format!(
        "involvedObject.name={name},involvedObject.kind=OpenSearchCluster,type=Warning"
    ));
    let list = events.list(&lp).await.ok()?;
    let mut best: Option<(String, String)> = None;
    for e in list {
        if e.reason.as_deref() != Some("Upgrade") {
            continue;
        }
        let Some(msg) = e.message.clone().filter(|m| !m.trim().is_empty()) else {
            continue;
        };
        let ts = e
            .last_timestamp
            .as_ref()
            .map(|t| t.0.to_rfc3339())
            .or_else(|| e.event_time.as_ref().map(|t| t.0.to_rfc3339()))
            .unwrap_or_default();
        // RFC3339 in UTC sorts lexicographically — newest wins.
        if best.as_ref().is_none_or(|(b, _)| ts >= *b) {
            best = Some((ts, msg));
        }
    }
    best.map(|(_, m)| m)
}

/// The OpenSearch admin login for one deployment, read from its credentials
/// Secret — the single source of truth for authenticating to a deployment's
/// OpenSearch: `recipes`, `profiles`, `metrics` and the collection `agents` all
/// use it so a reset password (which rewrites the Secret) is honored everywhere
/// without a hardcoded constant.
///
/// Infallible — any lookup error degrades to `(admin, "")`. There is deliberately
/// NO password fallback: the per-cluster password lives only in the Secret, so if
/// it can't be read no literal could authenticate anyway; an empty password fails
/// closed with a clean 401 instead of leaking or guessing a default.
pub async fn admin_creds(dep: &Deployment) -> (String, String) {
    admin_creds_in(dep.namespace(), dep.name()).await
}

/// The same read, addressed by namespace + name. Private, and only reachable
/// from a caller that already resolved the deployment — the `data_pvcs_in`
/// arrangement, for the same caller: `status_from`'s stall diagnosis, which
/// holds a CR the scope layer just listed and no [`Deployment`] token.
async fn admin_creds_in(namespace: &str, name: &str) -> (String, String) {
    if let Ok(client) = client().await {
        let secrets: Api<Secret> = Api::namespaced(client, namespace);
        if let Ok(Some(s)) = secrets.get_opt(&admin_secret_name(name)).await {
            let get = |k: &str| {
                s.data
                    .as_ref()
                    .and_then(|d| d.get(k))
                    .and_then(|b| String::from_utf8(b.0.clone()).ok())
            };
            if let (Some(u), Some(p)) = (get("username"), get("password")) {
                return (u, p);
            }
        }
    }
    // Secret unreadable — fail closed (empty password → 401), never a default.
    (ADMIN_USER.to_string(), String::new())
}

/// The OpenSearch admin login for one deployment. Shown on the Overview page so
/// users can actually log into Dashboards.
pub async fn dashboard_credentials(dep: &Deployment) -> Result<(String, String)> {
    validate_name(dep.name())?;
    Ok(admin_creds(dep).await)
}

/// Reset the OpenSearch admin password for one deployment.
///
/// The admin user is `is_reserved: true` in the operator-seeded security config,
/// so it CANNOT be changed via the security REST API (verified live on a single-node k3s cluster —
/// both `/api/account` and `/api/internalusers/admin` return 403 "reserved").
/// The operator seeds the admin hash from the `adminCredentialsSecret`, so the
/// reset path is: rewrite that Secret, then force the operator to reconcile and
/// re-run its securityconfig update job so the new hash is applied to the
/// running cluster. `admin_creds` immediately reflects the new password for the
/// app's own calls.
///
/// That Job runs once and its failure is permanent, so a reset is refused
/// unless the deployment has settled, is rolled back if the nudge fails, and
/// is undone by the status backstop if the Job fails (#115, ADR-064,
/// `crate::admin_reset`).
/// Reset the cluster admin password to a freshly generated one and return it.
///
/// The caller never chooses the value. A human-chosen password for a machine
/// account is the weakest link in the deployment — it is typed once, reused,
/// and never rotated — and nothing here needs it to be memorable: the app hands
/// it back through the UI and it is stored in the deployment's Secret. Same
/// generator as the one that seeds the account at creation, so the strength
/// rules live in exactly one place.
pub async fn reset_admin_password_random(dep: &Deployment) -> Result<String> {
    let pw = gen_admin_password()?;
    reset_admin_password(dep, &pw).await?;
    Ok(pw)
}

pub async fn reset_admin_password(dep: &Deployment, new_password: &str) -> Result<()> {
    use crate::admin_reset::{self, ResetError};

    let name = dep.name();
    validate_name(name)?;
    password_check(new_password)?;
    let client = client().await?;
    // Existence-first (#52): patching the Secret of a deployment that doesn't
    // exist would either 404 cryptically or, worse, leave an orphan Secret a
    // later create would silently adopt. Refuse with the actual situation.
    ensure_namespace_exists(&client, dep.namespace()).await?;
    let Some(cr) = os_api(&client, dep).get_opt(name).await? else {
        bail!(
            "no deployment named '{name}' in namespace '{}' — cannot reset \
             its admin password",
            dep.namespace()
        );
    };

    // #115: only a settled deployment (ADR-050) can take a reset. The
    // operator's securityconfig Job reaches the cluster through its Service
    // and runs once; a reset landing mid-roll left every node unready for
    // good. An unconfirmed earlier reset is refused too — this one would
    // overwrite the only copy of the password that one replaced.
    let pending = cr
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(admin_reset::PENDING_ANNOTATION));
    let settled = is_settled(dep).await?;
    admin_reset::gate(settled, pending.map(String::as_str)).map_err(ResetError::Refused)?;

    // 1. Update the credentials Secret — the source of truth the operator seeds
    //    the admin hash from, and what `admin_creds` reads — keeping the
    //    password it replaces for the backstop (`reset_backstop_in`). Read
    //    with errors propagated: without the old value there is no way back.
    let secrets: Api<Secret> = Api::namespaced(client.clone(), dep.namespace());
    let secret_name = admin_secret_name(name);
    let previous = secrets
        .get(&secret_name)
        .await
        .context("reading admin credentials Secret")?
        .data
        .and_then(|d| d.get("password").map(|b| b.0.clone()))
        .and_then(|b| String::from_utf8(b).ok())
        .filter(|p| !p.is_empty())
        .context(
            "admin credentials Secret has no password — refusing to reset without a way back",
        )?;
    let patch = admin_reset::start_patch(ADMIN_USER, new_password, &previous);
    secrets
        .patch(&secret_name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .context("updating admin credentials Secret")?;

    // 2. Force a reconcile so the operator re-applies the security config with
    //    the new hash, and mark the reset pending in the same apply.
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
        .to_string();
    let Err(nudge_err) =
        apply_reset_annotations(&client, dep.namespace(), name, &ts, Some(&ts)).await
    else {
        return Ok(());
    };

    // 3. The nudge failed after the Secret was rewritten (#115: the operator's
    //    webhook refusing with a 500). Put the old password back, so the
    //    answer is "nothing changed" rather than a 500 over a changed password.
    let rollback = admin_reset::restore_patch(&previous, true);
    let rolled = secrets
        .patch(
            &secret_name,
            &PatchParams::default(),
            &Patch::Merge(&rollback),
        )
        .await;
    let cause = format!("{nudge_err:#}");
    let err = match admin_reset::outcome(false, Some(rolled.is_ok())) {
        admin_reset::Outcome::NotApplied => ResetError::NotApplied { cause },
        _ => ResetError::Partial {
            cause,
            rollback: rolled.err().map(|e| e.to_string()).unwrap_or_default(),
        },
    };
    Err(err.into())
}

/// The reconcile nudge, applied under a dedicated field manager that owns ONLY
/// these annotations, so server-side apply can't prune the rest of the spec.
/// `pending: None` omits [`crate::admin_reset::PENDING_ANNOTATION`], which
/// server-side apply then REMOVES — this manager is its only writer.
async fn apply_reset_annotations(
    client: &Client,
    namespace: &str,
    name: &str,
    nudge: &str,
    pending: Option<&str>,
) -> Result<()> {
    let mut annotations = serde_json::Map::new();
    annotations.insert(
        crate::admin_reset::NUDGE_ANNOTATION.into(),
        serde_json::Value::String(nudge.into()),
    );
    if let Some(p) = pending {
        annotations.insert(
            crate::admin_reset::PENDING_ANNOTATION.into(),
            serde_json::Value::String(p.into()),
        );
    }
    let anno = serde_json::json!({
        "apiVersion": "opensearch.org/v1",
        "kind": "OpenSearchCluster",
        "metadata": { "name": name, "annotations": annotations }
    });
    cluster_api_in(client, namespace)
        .patch(
            name,
            &PatchParams::apply(SECRESET_FIELD_MANAGER).force(),
            &Patch::Apply(&anno),
        )
        .await
        .context("forcing operator reconcile for password reset")?;
    Ok(())
}

/// The field manager that owns the reset annotations — and nothing else.
const SECRESET_FIELD_MANAGER: &str = "veloxsearch-secreset";

/// Epoch seconds, for comparing against a Kubernetes timestamp.
fn now_secs() -> i64 {
    k8s_openapi::chrono::Utc::now().timestamp()
}

/// The newest pod of `<name>-securityconfig-update`, the operator's one-shot
/// Job. Pods, not Jobs: the runtime role can already read pods everywhere, and
/// with `BackoffLimit: 0` the one pod's phase is the Job's verdict.
async fn securityconfig_run_in(
    client: &Client,
    namespace: &str,
    name: &str,
) -> Result<Option<crate::admin_reset::UpdateRun>> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let lp = ListParams::default().labels(&format!("job-name={name}-securityconfig-update"));
    let list = pods
        .list(&lp)
        .await
        .context("listing securityconfig pods")?;
    Ok(list
        .into_iter()
        .filter_map(|p| {
            Some(crate::admin_reset::UpdateRun {
                created_secs: p.metadata.creation_timestamp?.0.timestamp(),
                phase: p.status.and_then(|s| s.phase).unwrap_or_default(),
            })
        })
        .max_by_key(|r| r.created_secs))
}

/// The #115 backstop, run from `status_from` for a CR that carries
/// [`crate::admin_reset::PENDING_ANNOTATION`] — a reset in its window, so a
/// deployment without one pays nothing. The sampler lists every deployment
/// on its own clock, so this runs with nobody watching the UI.
///
/// Every step is idempotent: two readers acting on the same tick restore the
/// same password and write the same marker.
async fn reset_backstop_in(client: &Client, namespace: &str, name: &str, pending: &str) {
    use crate::admin_reset::{self, Backstop};

    let decision = match admin_reset::parse_pending(pending) {
        None => Backstop::Forget,
        Some(p) => match securityconfig_run_in(client, namespace, name).await {
            Ok(run) => admin_reset::backstop(&p, run.as_ref(), now_secs()),
            Err(e) => {
                tracing::debug!("#115 backstop for {namespace}/{name}: {e:#}");
                return;
            }
        },
    };
    let result = match decision {
        Backstop::Wait => return,
        Backstop::Forget => forget_reset_in(client, namespace, name).await,
        Backstop::Restore { next } => restore_reset_in(client, namespace, name, &next).await,
        Backstop::Stall { next } => stall_reset_in(client, namespace, name, &next).await,
    };
    match (decision, result) {
        (Backstop::Restore { next }, Ok(())) => tracing::warn!(
            "#115 the securityconfig Job for {namespace}/{name} failed after an admin-password \
             reset; the previous password was restored (attempt {:?}) so the nodes can pass \
             their probes again — watching the restore's own Job",
            next.stage
        ),
        (Backstop::Stall { .. }, Ok(())) => tracing::error!(
            "#115 restoring the previous admin password of {namespace}/{name} failed {} times; \
             the backstop has stopped and marked the reset stalled on the CR. Check the \
             {name}-securityconfig-update Job and the node probes by hand",
            crate::admin_reset::MAX_RESTORES
        ),
        (_, Ok(())) => {}
        (_, Err(e)) => tracing::warn!("#115 backstop ({decision:?}) for {namespace}/{name}: {e:#}"),
    }
}

/// The nudge annotation as the CR carries it now. The reset annotations are
/// written by server-side apply under their own field manager, so every
/// write of the marker has to restate the nudge or the apply removes it.
async fn current_nudge_in(client: &Client, namespace: &str, name: &str) -> Result<String> {
    Ok(cluster_api_in(client, namespace)
        .get(name)
        .await
        .context("reading the deployment")?
        .metadata
        .annotations
        .and_then(|a| a.get(crate::admin_reset::NUDGE_ANNOTATION).cloned())
        .unwrap_or_default())
}

/// Drop the pending marker, then the kept password. In that order: a marker
/// without a password is harmless (the backstop forgets it), a password
/// without a marker is only stale.
async fn forget_reset_in(client: &Client, namespace: &str, name: &str) -> Result<()> {
    let nudge = current_nudge_in(client, namespace, name).await?;
    apply_reset_annotations(client, namespace, name, &nudge, None).await?;
    drop_previous_password_in(client, namespace, name).await
}

/// Put the previous password back and nudge the operator, which copies it into
/// the probe Secret and re-runs its Job with the old hash — the one the cluster
/// still has. The nudge's apply rewrites the marker to `next` (a restore
/// stage), and the kept password STAYS: the restore is only done when its own
/// Job succeeds, which the backstop keeps watching for. A failure midway is
/// retried whole on the next read.
///
/// A retry (attempt 2+) restores a password the credentials Secret already
/// holds, so the operator would compute the same securityconfig checksum and
/// treat its failed Job as applied. The retry therefore deletes that Job
/// first; with no Job to compare against, the operator's reconcile starts a
/// new one. If the delete is refused (an install whose Role predates the
/// grant), there is no way to retry, and the reset is marked stalled.
async fn restore_reset_in(
    client: &Client,
    namespace: &str,
    name: &str,
    next: &crate::admin_reset::Pending,
) -> Result<()> {
    use crate::admin_reset::Stage;

    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let secret_name = admin_secret_name(name);
    let previous = secrets
        .get(&secret_name)
        .await
        .context("reading admin credentials Secret")?
        .data
        .and_then(|d| {
            d.get(crate::admin_reset::PREVIOUS_PASSWORD_KEY)
                .map(|b| b.0.clone())
        })
        .and_then(|b| String::from_utf8(b).ok())
        .filter(|p| !p.is_empty());
    let Some(previous) = previous else {
        // Nothing to restore to: forgetting is all that is left.
        return forget_reset_in(client, namespace, name).await;
    };
    let patch = crate::admin_reset::restore_patch(&previous, false);
    secrets
        .patch(&secret_name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .context("restoring the previous admin password")?;
    if matches!(next.stage, Stage::Restore(n) if n > 1) {
        use k8s_openapi::api::batch::v1::Job;
        let jobs: Api<Job> = Api::namespaced(client.clone(), namespace);
        let dp = DeleteParams {
            propagation_policy: Some(kube::api::PropagationPolicy::Background),
            ..DeleteParams::default()
        };
        // Already gone is fine: a previous pass deleted it and failed later.
        match jobs
            .delete(&format!("{name}-securityconfig-update"), &dp)
            .await
        {
            Ok(_) => {}
            Err(kube::Error::Api(ae)) if ae.code == 404 => {}
            Err(e) => {
                let stalled = crate::admin_reset::Pending {
                    since: now_secs(),
                    stage: Stage::Stalled,
                };
                stall_reset_in(client, namespace, name, &stalled).await?;
                bail!(
                    "cannot delete the failed securityconfig Job to retry the restore ({e:#}); \
                 the reset is marked stalled"
                );
            }
        }
    }
    let ts = now_secs().to_string();
    apply_reset_annotations(client, namespace, name, &ts, Some(&next.value())).await
}

/// Mark the reset stalled on the CR — the fact the gate refuses with, and
/// what a person reading the CR finds — without nudging: the nudge value is
/// restated unchanged, so the operator is not asked to do anything. The kept
/// password stays until the window from the stall has passed.
async fn stall_reset_in(
    client: &Client,
    namespace: &str,
    name: &str,
    next: &crate::admin_reset::Pending,
) -> Result<()> {
    let nudge = current_nudge_in(client, namespace, name).await?;
    apply_reset_annotations(client, namespace, name, &nudge, Some(&next.value())).await
}

async fn drop_previous_password_in(client: &Client, namespace: &str, name: &str) -> Result<()> {
    let patch = crate::admin_reset::drop_kept_patch();
    Api::<Secret>::namespaced(client.clone(), namespace)
        .patch(
            &admin_secret_name(name),
            &PatchParams::default(),
            &Patch::Merge(&patch),
        )
        .await
        .context("dropping the kept admin password")?;
    Ok(())
}

/// ADR-050's predicate for one deployment, read now: `activity.settled`.
/// A CR that vanished since resolution is not settled. The one question every
/// write that must not land mid-roll asks first — the admin-password reset
/// (#115) and the retention writes (#140).
pub async fn is_settled(dep: &Deployment) -> Result<bool> {
    Ok(get_deployment(dep)
        .await?
        .is_some_and(|s| s.activity.settled))
}

/// Wait until a deployment has actually settled — every node ready AND on the
/// current revision, security initialized, Dashboards up, nothing rolling
/// (ADR-050 `activity::settled_of`).
///
/// This used to wait on `health == "green"` alone, which is the same mistake
/// the UI made: the operator rolls one node at a time, so between two restarts
/// every pod is briefly up and the cluster reports green while the roll still
/// has nodes to go. Everything this function hands off to — `profiles::apply`,
/// `recipes::apply`, the ADR-049 repository registration — was therefore racing
/// a cluster that was still moving. Found live on 2026-08-07.
pub async fn wait_settled(dep: &Deployment, secs: u64) -> Result<()> {
    let name = dep.name();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut last = String::from("unknown");
    while std::time::Instant::now() < deadline {
        if let Ok(Some(s)) = get_deployment(dep).await {
            if s.activity.settled {
                return Ok(());
            }
            last = format!("{} ({}%)", s.activity.stage, s.activity.percent);
        }
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
    bail!("deployment {name} did not settle within {secs}s (stuck at {last})")
}

// ─────────────────── deferred provisioning (ADR-052) ───────────────────

/// RFC 3339 now, for the record's `updated_at`. The pure module has no clock;
/// every timestamp it stores is supplied here.
fn now_rfc3339() -> String {
    k8s_openapi::chrono::Utc::now().to_rfc3339()
}

/// The `monitors` annotation parsed back into ids. One reader for the three
/// places that need it (the status, the monitor toggle, the deferred applier):
/// a disagreement between them is a monitor that installs but never shows up,
/// or the reverse.
fn monitors_from(annotations: Option<&BTreeMap<String, String>>) -> Vec<String> {
    annotations
        .and_then(|a| a.get(LABEL_MONITORS))
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// What the deferred applier needs, from a single CR read: what the user asked
/// for (the purpose label and the monitors annotation — ADR-052's point that
/// the intent is already on the CR) and what has actually been applied.
struct Deferred {
    purpose: String,
    monitors: Vec<String>,
    record: crate::provisioning::Record,
    /// The deployment's retention and velox's last policy stamp (ADR-062).
    retention: RetentionOnCr,
}

/// The ADR-062 annotations, as the CR carries them.
#[derive(Debug, Clone, Default)]
pub struct RetentionOnCr {
    pub purpose: String,
    /// `retention::ANNOTATION`, raw (e.g. `30d`); `None` on legacy CRs.
    pub value: Option<String>,
    /// `retention::STAMP_ANNOTATION`.
    pub stamp: Option<String>,
    /// `retention::SOURCE_ANNOTATION`, raw; `None` on CRs that predate it.
    pub source: Option<String>,
    /// Whether the OTel stack is installed (ADR-053): its three policies then
    /// follow this deployment's retention too.
    pub otel_stack: bool,
    /// `retention::OTEL_STAMP_ANNOTATION`, raw.
    pub otel_stamps: Option<String>,
    /// `tiers::ANNOTATION`, raw: present on a deployment created with data
    /// tiers (ADR-077 amendment 1), whose lifecycle replaces the flat
    /// retention.
    pub tiers: Option<String>,
}

fn retention_from(
    labels: &BTreeMap<String, String>,
    annotations: &BTreeMap<String, String>,
) -> RetentionOnCr {
    RetentionOnCr {
        purpose: labels.get(LABEL_PURPOSE).cloned().unwrap_or_default(),
        value: annotations.get(crate::retention::ANNOTATION).cloned(),
        stamp: annotations.get(crate::retention::STAMP_ANNOTATION).cloned(),
        source: annotations
            .get(crate::retention::SOURCE_ANNOTATION)
            .cloned(),
        otel_stack: annotations
            .get(LABEL_OTEL_STACK)
            .is_some_and(|v| !v.is_empty()),
        otel_stamps: annotations
            .get(crate::retention::OTEL_STAMP_ANNOTATION)
            .cloned(),
        tiers: annotations.get(crate::tiers::ANNOTATION).cloned(),
    }
}

/// The annotations a new tiered deployment is created with: the lifecycle,
/// and its total as the retention, stamped as an override (ADR-062: "apply
/// the default to existing deployments" then leaves it alone).
fn tier_annotations(lifecycle: &crate::tiers::Lifecycle) -> [(&'static str, String); 3] {
    [
        (crate::tiers::ANNOTATION, lifecycle.render()),
        (
            crate::retention::ANNOTATION,
            crate::retention::render_age(lifecycle.total()),
        ),
        (
            crate::retention::SOURCE_ANNOTATION,
            crate::retention::Source::Override.as_str().to_string(),
        ),
    ]
}

/// Read a deployment's retention annotations and purpose off its CR.
pub async fn retention_of(dep: &Deployment) -> Result<RetentionOnCr> {
    let client = client().await?;
    let obj = os_api(&client, dep)
        .get(dep.name())
        .await
        .context("reading the deployment's retention")?;
    Ok(retention_from(
        &obj.metadata.labels.unwrap_or_default(),
        &obj.metadata.annotations.unwrap_or_default(),
    ))
}

/// Whether the deployment was created with data tiers (ADR-077 amendment 1),
/// for the writers of composable index templates, which must pin their
/// indices to the hot tier themselves ([`crate::tiers::pin_hot`]). A failed
/// read answers "not tiered": the template is then written unpinned, and the
/// next profile apply's hot sweep moves its indices.
pub async fn is_tiered(dep: &Deployment) -> bool {
    retention_of(dep)
        .await
        .map(|r| r.tiers.is_some())
        .unwrap_or(false)
}

/// Write the ADR-062 annotations — `Some` values only, as a JSON merge patch
/// on those keys, like the provisioning record: it cannot touch the spec.
pub async fn set_retention(
    dep: &Deployment,
    retention: Option<(u32, crate::retention::Source)>,
    stamp: Option<&str>,
) -> Result<()> {
    let mut annotations = serde_json::Map::new();
    if let Some((d, src)) = retention {
        annotations.insert(
            crate::retention::ANNOTATION.to_string(),
            crate::retention::render_age(d).into(),
        );
        annotations.insert(
            crate::retention::SOURCE_ANNOTATION.to_string(),
            src.as_str().into(),
        );
    }
    if let Some(s) = stamp {
        annotations.insert(crate::retention::STAMP_ANNOTATION.to_string(), s.into());
    }
    if annotations.is_empty() {
        return Ok(());
    }
    let client = client().await?;
    let patch = serde_json::json!({ "metadata": { "annotations": annotations } });
    os_api(&client, dep)
        .patch(dep.name(), &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .context("patching the retention annotations")?;
    Ok(())
}

/// Record what velox last wrote to the OTel stack's retention policies
/// (`retention::OTEL_STAMP_ANNOTATION`). A merge patch on that one key, like
/// `set_retention`: it cannot touch the spec.
pub async fn set_otel_retention_stamps(dep: &Deployment, stamps: &str) -> Result<()> {
    let client = client().await?;
    let patch = serde_json::json!({
        "metadata": { "annotations": { crate::retention::OTEL_STAMP_ANNOTATION: stamps } }
    });
    os_api(&client, dep)
        .patch(dep.name(), &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .context("patching the OTel retention stamps")?;
    Ok(())
}

/// Read the deferred-provisioning inputs. `None` means the CR is gone — a
/// deployment deleted while its provisioning was still outstanding, which is a
/// legitimate end state and not an error.
async fn read_deferred(client: &Client, dep: &Deployment) -> Result<Option<Deferred>> {
    let Some(obj) = os_api(client, dep).get_opt(dep.name()).await? else {
        return Ok(None);
    };
    let labels = obj.metadata.labels.clone().unwrap_or_default();
    let annotations = obj.metadata.annotations.clone().unwrap_or_default();
    Ok(Some(Deferred {
        purpose: labels.get(LABEL_PURPOSE).cloned().unwrap_or_default(),
        retention: retention_from(&labels, &annotations),
        monitors: monitors_from(Some(&annotations)),
        record: crate::provisioning::parse(
            annotations
                .get(crate::provisioning::ANNOTATION)
                .map(String::as_str),
        ),
    }))
}

/// Write (or, with `None`, remove) the record annotation. A JSON merge patch on
/// one key: it cannot touch the operator-managed spec, and `null` is how a
/// merge patch deletes — the same idiom `set_monitor` already uses.
async fn write_deferred_record(
    dep: &Deployment,
    record: Option<&crate::provisioning::Record>,
) -> Result<()> {
    let client = client().await?;
    let value = match record {
        Some(r) => serde_json::Value::String(crate::provisioning::render(r)),
        None => serde_json::Value::Null,
    };
    let patch = serde_json::json!({ "metadata": { "annotations": {
        crate::provisioning::ANNOTATION: value,
    } } });
    os_api(&client, dep)
        .patch(dep.name(), &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .context("patching the deferred-provisioning record")?;
    Ok(())
}

/// Mark a deployment as owing deferred work, BEFORE the applier starts.
///
/// Written from the request path rather than from the background task, so a
/// backend that dies during the wait still leaves a deployment that reports
/// "not applied" instead of one that looks finished — which is the whole defect
/// (ADR-052). The remaining window is the milliseconds between the CR apply and
/// this patch.
///
/// Merges rather than overwrites: the attempt schedule is reset (this IS the
/// new run) while the applied set is kept, so a save re-applies only what
/// actually changed. On a brand-new deployment there is nothing to merge with.
pub async fn begin_deferred_provisioning(dep: &Deployment) -> Result<()> {
    let client = client().await?;
    let Some(state) = read_deferred(&client, dep).await? else {
        bail!(
            "no deployment named '{}' in namespace '{}' — cannot record its deferred work",
            dep.name(),
            dep.namespace()
        );
    };
    let mut record = state.record;
    record.restart(&now_rfc3339());
    write_deferred_record(dep, Some(&record)).await
}

/// Apply everything a create or save deferred until the cluster settled,
/// retrying on the ADR-052 schedule, and keep the record on the CR current so
/// the UI can say what is still missing.
///
/// Spawned, never awaited by a request: settling takes minutes. Safe to call
/// twice on the same deployment (the user clicking "retry" during a retry) —
/// every item it applies is an idempotent upsert, so concurrent appliers
/// duplicate work rather than corrupt it.
pub fn spawn_deferred_provisioning(dep: Deployment, snapshot: Option<SnapshotConfig>) {
    tokio::spawn(async move { run_deferred_provisioning(dep, snapshot).await });
}

/// The monitor ids a deployment's CR declares (annotation
/// `veloxsearch.ai/monitors`), for surfaces that derive truth from the CR
/// instead of from remembered state. Empty on any failure — an unreadable CR
/// must read as "no claim", never as an error worth breaking a panel for.
pub async fn monitors_of(dep: &Deployment) -> Vec<String> {
    let Ok(client) = client().await else {
        return Vec::new();
    };
    match os_api(&client, dep).get_opt(dep.name()).await {
        Ok(Some(obj)) => monitors_from(obj.metadata.annotations.as_ref()),
        _ => Vec::new(),
    }
}

/// #47: the give-up was a verdict about a moment, not about the deployment.
/// Called by the metrics sampler once per deployment per tick — the one
/// always-on poller that survives a backend restart, and every input here is
/// read back from the cluster, so invariant 6 holds.
///
/// When an EXHAUSTED record still owes work AND the dependency the attempts
/// died on (Dashboards readiness — the saved-object imports go through its
/// API) is healthy again, re-arm ONE fresh ADR-052 wave: the same two calls
/// the retry route makes. `restart` clears `exhausted` on the CR before this
/// returns, so the next tick is naturally a no-op — and the persisted
/// attempt counter bounds the wave exactly as it bounds a human retry.
pub async fn maybe_rearm_provisioning(dep: &Deployment) {
    let Ok(client) = client().await else {
        return;
    };
    let Ok(Some(state)) = read_deferred(&client, dep).await else {
        return;
    };
    if !state.record.rearm_eligible(&state.purpose, &state.monitors) {
        return;
    }
    if !dashboards_ready_in(&client, dep.namespace(), dep.name()).await {
        return;
    }
    tracing::warn!(
        "#47 re-arming the exhausted provisioning of {dep}: the dependency is healthy again"
    );
    if let Err(e) = begin_deferred_provisioning(dep).await {
        tracing::warn!("#47 re-arm of {dep} failed to reset the schedule: {e:#}");
        return;
    }
    spawn_deferred_provisioning(dep.clone(), None);
}

async fn run_deferred_provisioning(dep: Deployment, mut snapshot: Option<SnapshotConfig>) {
    use crate::provisioning::{retry_delay, settle_budget, Item, SETTLE_BUDGETS};

    // The attempt counter that drives the schedule lives on the CR, so a
    // backend restart resumes it instead of restarting it. This local bound is
    // the backstop for the case where the record cannot be written at all: it
    // stops a task that would otherwise loop forever on a stuck counter.
    for _ in 0..=SETTLE_BUDGETS.len() {
        let client = match client().await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("deferred provisioning of {dep} has no kube client: {e:#}");
                return;
            }
        };
        let state = match read_deferred(&client, &dep).await {
            Ok(Some(s)) => s,
            Ok(None) => {
                tracing::info!("{dep} was deleted before its provisioning finished");
                return;
            }
            Err(e) => {
                tracing::error!("reading the provisioning record of {dep}: {e:#}");
                return;
            }
        };
        let mut record = state.record;
        let Some(budget) = settle_budget(record.attempts) else {
            // Out of attempts, not out of options: the record stays on the CR,
            // the deployment reports `failed` with the last error, and the
            // retry route starts a fresh schedule.
            record.mark_exhausted(&now_rfc3339());
            if let Err(e) = write_deferred_record(&dep, Some(&record)).await {
                tracing::error!("recording the exhausted schedule of {dep}: {e:#}");
            }
            tracing::error!(
                "deferred provisioning of {dep} gave up after {} attempts ({}); \
                 the deployment reports what is still missing and can be retried",
                record.attempts,
                record.last_error
            );
            return;
        };

        let delay = retry_delay(record.attempts);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
        }
        if let Err(e) = wait_settled(&dep, budget).await {
            record.mark_failed(&format!("{e:#}"), &now_rfc3339());
            tracing::warn!(
                "{e:#}; attempt {} of the deferred provisioning",
                record.attempts
            );
            if let Err(e) = write_deferred_record(&dep, Some(&record)).await {
                tracing::error!("recording a failed provisioning attempt on {dep}: {e:#}");
            }
            continue;
        }

        // ADR-049: the operator's repository reconciler only runs once the
        // cluster is `PhaseRunning`, so the repository is registered here rather
        // than at create time — and BEFORE the profile, whose ISM retention
        // policy snapshots into this very repository.
        //
        // Deliberately NOT tracked in the record: the configuration carries S3
        // credentials, which must not be written to an annotation, so it lives
        // only in this task. In-process retries cover it; a backend restart
        // between create and settle loses it, and the user re-enters it in the
        // snapshot tab. Narrowing that gap needs credentials persisted at create
        // time, which ADR-049's pre-flight (it refuses an unsettled cluster)
        // does not currently allow — stated rather than hidden.
        if let Some(cfg) = snapshot.clone() {
            match set_snapshot_config(&dep, cfg).await {
                Ok(_) => {
                    tracing::info!("snapshot repository configured on {dep}");
                    snapshot = None;
                }
                Err(e) => tracing::error!("snapshot repository on {dep} failed: {e:#}"),
            }
        }

        let mut failure: Option<String> = None;
        for item in record.pending(&state.purpose, &state.monitors) {
            let outcome = match &item {
                Item::Profile(purpose) => {
                    crate::profiles::apply(
                        &dep,
                        purpose,
                        state.retention.value.as_deref(),
                        state.retention.stamp.as_deref(),
                        state.retention.tiers.as_deref(),
                    )
                    .await
                }
                // A selected monitor is either a built-in recipe or a catalog
                // package (ADR-039): the wizard's data step offers both, so
                // route by which one it is rather than failing the id as
                // "unknown recipe".
                Item::Monitor(id) => {
                    if crate::recipes::RECIPES.contains(&id.as_str()) {
                        crate::recipes::apply(&dep, id).await
                    } else {
                        crate::catalog::install(&dep, id, None, None).await
                    }
                }
                // Applied once and recorded, never re-asserted — that is what
                // makes it a default the user can keep or discard.
                Item::DashboardsDefault(key) => match key.as_str() {
                    crate::provisioning::DARK_MODE => {
                        crate::recipes::set_dark_mode_default(&dep).await
                    }
                    // An unknown key is a record written by a NEWER build than
                    // this one. Treat it as done rather than retrying forever
                    // against a setting this binary knows nothing about.
                    other => {
                        tracing::warn!("unknown Dashboards default '{other}' on {dep}; skipping");
                        Ok(())
                    }
                },
            };
            match (&item, outcome) {
                (Item::Profile(purpose), Ok(())) => {
                    tracing::info!("profile '{purpose}' applied to {dep}");
                    record.mark_done(&item, &now_rfc3339());
                    // Switching TO search must honour "no agents" (ADR-028) by
                    // removing any the previous purpose left running; data is
                    // kept. Unconditional for search rather than flagged from
                    // the save path, so a retry after a restart still does it —
                    // on a fresh cluster it is a handful of fast 404s.
                    if purpose == "search" {
                        for r in crate::recipes::RECIPES {
                            if let Err(e) = crate::recipes::disable(&dep, r).await {
                                tracing::debug!("removing agent '{r}' from {dep}: {e:#}");
                            }
                        }
                    }
                }
                (Item::Monitor(id), Ok(())) => {
                    tracing::info!("deferred monitor '{id}' applied to {dep}");
                    record.mark_done(&item, &now_rfc3339());
                }
                (Item::DashboardsDefault(key), Ok(())) => {
                    tracing::info!("Dashboards default '{key}' set on {dep}");
                    record.mark_done(&item, &now_rfc3339());
                }
                (Item::DashboardsDefault(key), Err(e)) => {
                    // Cosmetic, and last in the plan: a Dashboards that is not
                    // answering yet must not make the whole provision look
                    // failed when the profile and every monitor landed. Recorded
                    // as done so it is not retried for the life of the cluster.
                    tracing::warn!("Dashboards default '{key}' on {dep} did not apply: {e:#}");
                    record.mark_done(&item, &now_rfc3339());
                }
                (Item::Profile(purpose), Err(e)) => {
                    // Stop the pass: the profile installs the retention ISM
                    // policy that auto-attaches to indices created afterwards,
                    // and the monitors are what create them. Going on would put
                    // this deployment's logs outside retention.
                    failure = Some(format!("profile '{purpose}': {e:#}"));
                    tracing::error!("profile '{purpose}' on {dep} failed: {e:#}");
                    break;
                }
                (Item::Monitor(id), Err(e)) => {
                    // One bad monitor does not block the others — a catalog
                    // package whose registry is down should not cost the user
                    // the built-in recipes they also selected.
                    failure.get_or_insert(format!("monitor '{id}': {e:#}"));
                    tracing::error!("deferred monitor '{id}' on {dep} failed: {e:#}");
                }
            }
        }

        // One write per pass rather than one per item. A pass is seconds, and
        // losing a `done` mark to a crash mid-pass costs a re-applied upsert,
        // which is exactly what idempotence is for.
        if record.pending(&state.purpose, &state.monitors).is_empty() && snapshot.is_none() {
            if let Err(e) = write_deferred_record(&dep, None).await {
                // The record is stale, not wrong: `state_from` reports a record
                // with nothing outstanding as complete, so this does not leave
                // a healthy deployment flagged.
                tracing::warn!("clearing the provisioning record of {dep}: {e:#}");
            }
            tracing::info!("deferred provisioning of {dep} is complete");
            return;
        }
        record.mark_failed(
            &failure.unwrap_or_else(|| "the snapshot repository was not registered".into()),
            &now_rfc3339(),
        );
        if let Err(e) = write_deferred_record(&dep, Some(&record)).await {
            tracing::error!("recording a failed provisioning attempt on {dep}: {e:#}");
        }
    }
    // Only reachable when the record could never be written: the persisted
    // counter never advanced, so the loop ran out on its local backstop instead
    // of on the schedule. Say so, because the deployment cannot.
    tracing::error!(
        "deferred provisioning of {dep} stopped without being able to record its state — \
         the profile and monitors may not be applied and the deployment will not report it"
    );
}

// ───────────────────────── version upgrade (ADR-048) ─────────────────────────

/// How long we follow a rolling upgrade before giving up on the background
/// phase-2 patch. Three nodes restarted one at a time, each waiting for green,
/// is minutes — an hour is generous and bounded. Giving up here does NOT abort
/// anything: the state lives on the CR, so the UI keeps reporting it and the
/// Dashboards phase can be retried.
const UPGRADE_WATCH_SECS: u64 = 3600;

/// What an upgrade would do, resolved before anything is written.
#[derive(Debug, Clone)]
pub struct UpgradePlan {
    /// The version running now.
    pub current: String,
    pub target: String,
    /// Nodes are already on the target and only `spec.dashboards.version` is
    /// behind — the retry path for a failed phase 2 (ADR-048 consequences).
    pub phase_two_only: bool,
    /// Both image tags were confirmed to exist. False means the registry could
    /// not be reached (air-gapped), which the caller must explicitly accept —
    /// never a silent pass (invariant 3).
    pub images_verified: bool,
}

/// Pre-flight: everything that can refuse an upgrade, evaluated BEFORE the CR
/// is touched (ADR-048 invariant 2). Given there is no rollback, this is the
/// last place a mistake is still cheap.
pub async fn preflight_upgrade(
    dep: &Deployment,
    target: &str,
    allow_untested: bool,
) -> Result<UpgradePlan> {
    let name = dep.name();
    validate_name(name)?;
    let target = target.trim();
    let Some(s) = get_deployment(dep).await? else {
        bail!(
            "no deployment named '{name}' in namespace '{}'",
            dep.namespace()
        );
    };

    // 1. Is this a target we ship, or the one the hourly check discovered and
    //    the UI is offering as a tag (ADR-048 rev. 2)? The free-text override
    //    is a deliberate act and is still subject to every rule below
    //    (invariant 5).
    if !allow_untested
        && !crate::upgrade::in_catalog(target)
        && !crate::version_feed::is_discovered(target)
    {
        bail!(
            "{target} is not one of the tested versions ({}) — use the advanced \
             override if you really mean it",
            crate::upgrade::CATALOG
                .iter()
                .map(|e| e.version)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    // 2. Phase-2-only retry: the nodes already run the target, Dashboards does
    //    not. `validate` would refuse this ("already the running version"), and
    //    it is exactly the state a failed phase 2 leaves behind.
    let phase_two_only = s.version == target && s.dashboards_version != target;
    if !phase_two_only {
        crate::upgrade::validate(&s.version, target)?;
    }

    // 3. Cluster state: never start a rolling restart on a cluster that is not
    //    healthy, still provisioning, or already mid-upgrade.
    if s.upgrade.in_flight() {
        bail!(
            "an upgrade to {} is already in progress on '{name}' — wait for it to finish",
            if s.target_version.is_empty() {
                target.to_string()
            } else {
                s.target_version.clone()
            }
        );
    }
    if s.health != "green" {
        bail!(
            "'{name}' is {} — a rolling upgrade restarts nodes one by one and \
             needs a green cluster to make progress",
            if s.health == "unknown" {
                "not reporting its health"
            } else {
                &s.health
            }
        );
    }

    // 4. Both images resolve before EITHER is written — an upgraded data plane
    //    with an unpullable Dashboards is not a state we may create.
    let mut images_verified = true;
    for repo in [
        crate::upgrade::IMAGE_NODES,
        crate::upgrade::IMAGE_DASHBOARDS,
    ] {
        match crate::version_feed::image_tag_exists(repo, target).await {
            Ok(true) => {}
            Ok(false) => bail!(
                "the image {repo}:{target} does not exist — the first restarted node would \
                 sit in ImagePullBackOff and the upgrade would never advance"
            ),
            Err(e) => {
                tracing::warn!("could not verify {repo}:{target}: {e:#}");
                images_verified = false;
            }
        }
    }

    Ok(UpgradePlan {
        current: s.version,
        target: target.to_string(),
        phase_two_only,
        images_verified,
    })
}

/// Upgrade a deployment's OpenSearch version — the ONLY write path allowed to
/// move it (ADR-048).
///
/// Phase 1 patches `spec.general.version`; the operator then restarts the nodes
/// one at a time, waiting for green between each. Phase 2 patches
/// `spec.dashboards.version` once the data plane reports the target, so a newer
/// Dashboards never talks to older nodes. Phase 2 runs in a background task —
/// the request returns as soon as the upgrade is accepted, and all progress is
/// read back from the CR (nothing is kept in memory, so a backend restart or a
/// page reload loses nothing).
///
/// `confirm_unverified` is the user's explicit acceptance of an unreachable
/// registry; without it an unverifiable image tag refuses the upgrade.
pub async fn upgrade_cluster(
    dep: &Deployment,
    target: &str,
    allow_untested: bool,
    confirm_unverified: bool,
) -> Result<UpgradePlan> {
    let plan = preflight_upgrade(dep, target, allow_untested).await?;
    if !plan.images_verified && !confirm_unverified {
        bail!(
            "could not verify that the {} and {} images exist for {} (registry unreachable) — \
             confirm to upgrade anyway",
            crate::upgrade::IMAGE_NODES,
            crate::upgrade::IMAGE_DASHBOARDS,
            plan.target
        );
    }
    let name = dep.name();
    let client = client().await?;
    let target = plan.target.clone();

    if plan.phase_two_only {
        patch_version(&client, dep, "dashboards", &target).await?;
        tracing::info!("dashboards phase re-run for {name} → {target}");
        return Ok(plan);
    }

    // Phase 1 — the write that starts the rolling upgrade. A JSON merge patch:
    // it touches this one field and nothing else, so no other part of the spec
    // (shape, auth, monitors — invariant 6) can be pruned or rewritten by it.
    patch_version(&client, dep, "general", &target).await?;
    tracing::info!("upgrade of {name}: {} → {target} accepted", plan.current);

    // Phase 2 — deferred until the operator reports the nodes on the target.
    {
        let n = dep.clone();
        let t = target.clone();
        tokio::spawn(async move {
            match wait_nodes_upgraded(&n, &t, UPGRADE_WATCH_SECS).await {
                Ok(purpose) => {
                    let client = match crate::k8s::client().await {
                        Ok(c) => c,
                        Err(e) => {
                            tracing::error!("dashboards phase for {n} skipped: {e:#}");
                            return;
                        }
                    };
                    match patch_version(&client, &n, "dashboards", &t).await {
                        Ok(()) => tracing::info!("dashboards of {n} upgraded to {t}"),
                        Err(e) => tracing::error!(
                            "nodes of {n} are on {t} but the dashboards phase failed: {e:#} \
                             — retry the upgrade to re-run this phase only"
                        ),
                    }
                    // The upgrade must not change what the deployment IS:
                    // re-assert the purpose profile rather than regenerate it.
                    let r = retention_of(&n).await.unwrap_or_default();
                    if let Err(e) = crate::profiles::apply(
                        &n,
                        &purpose,
                        r.value.as_deref(),
                        r.stamp.as_deref(),
                        r.tiers.as_deref(),
                    )
                    .await
                    {
                        tracing::error!("re-asserting profile '{purpose}' on {n}: {e:#}");
                    }
                }
                Err(e) => tracing::error!(
                    "{e:#}; the dashboards phase was not started — the CR still reports \
                     the real state"
                ),
            }
        });
    }
    Ok(plan)
}

/// Patch one version field with a JSON merge patch. `section` is `general`
/// (the nodes) or `dashboards`.
async fn patch_version(
    client: &Client,
    dep: &Deployment,
    section: &str,
    version: &str,
) -> Result<()> {
    let patch = serde_json::json!({ "spec": { section: { "version": version } } });
    os_api(client, dep)
        .patch(dep.name(), &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .with_context(|| format!("patching spec.{section}.version to {version}"))?;
    Ok(())
}

/// Wait until the operator reports the nodes running `target` with no pool
/// still rolling. Returns the deployment's purpose so the caller can re-assert
/// its profile. Fails (without touching anything) on timeout or on a refusal
/// the operator surfaced meanwhile.
async fn wait_nodes_upgraded(dep: &Deployment, target: &str, secs: u64) -> Result<String> {
    let name = dep.name();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        match get_deployment(dep).await {
            Ok(Some(s)) => {
                if let crate::upgrade::UpgradeState::Failed { reason } = &s.upgrade {
                    bail!("the operator refused the upgrade of {name} to {target}: {reason}");
                }
                if crate::upgrade::nodes_upgraded(&s.upgrade, &s.version, target)
                    && s.health == "green"
                {
                    return Ok(s.purpose);
                }
            }
            Ok(None) => bail!("deployment {name} disappeared during its upgrade"),
            Err(e) => tracing::debug!("polling {name} during upgrade: {e:#}"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
    }
    bail!("nodes of {name} did not reach {target} within {secs}s")
}

/// Every OpenSearch deployment the caller owns — the ONLY list read. There is
/// deliberately no unscoped variant to reach for.
pub async fn list_deployments(scope: &Scope) -> Result<Vec<Status>> {
    let client = client().await?;
    let list = list_clusters(scope).await?;
    let access = crate::access::get().await?;
    let mut out = Vec::new();
    for obj in list {
        out.push(status_from(&client, &access, &obj).await);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Full detail of one deployment the caller owns (for the edit page).
/// `None` only when the CR vanished between resolution and read.
pub async fn get_deployment(dep: &Deployment) -> Result<Option<Status>> {
    let client = client().await?;
    match os_api(&client, dep).get_opt(dep.name()).await? {
        Some(obj) => {
            let access = crate::access::get().await?;
            Ok(Some(status_from(&client, &access, &obj).await))
        }
        None => Ok(None),
    }
}

// ───────────────────────── auth provider (ADR-045, #56) ─────────────────────

use crate::auth_provider::{self, Accounts, AuthProvider, AuthProviderSpec};

/// The auth-owned slice of the CR. Applied under its OWN field manager, so:
///   * the `veloxsearch` manager that applies the full manifest on every save
///     never prunes these fields, and
///   * dropping back to `internal` prunes exactly what auth added — the
///     `Internal` arm returns a manifest without them, and server-side apply
///     removes the fields this manager used to own.
///
/// Pure, so the whole wiring is asserted without a cluster.
fn auth_cr_patch(
    name: &str,
    spec: &AuthProviderSpec,
    public_url: Option<&str>,
) -> serde_json::Value {
    let kind = spec.provider.kind();
    let mut manifest = serde_json::json!({
        "apiVersion": "opensearch.org/v1",
        "kind": "OpenSearchCluster",
        "metadata": { "name": name, "labels": { LABEL_AUTH_KIND: kind } },
    });
    if matches!(spec.provider, AuthProvider::Internal) {
        // Nothing under `spec`: the operator goes back to seeding its own
        // securityconfig and its own Dashboards credentials.
        return manifest;
    }

    let mut dashboards = serde_json::json!({
        // We own this account because our `internal_users.yml` carries its hash.
        "opensearchCredentialsSecret": { "name": dashboards_secret_name(name) },
    });
    let extra = auth_provider::dashboards_additional_config(spec, public_url);
    if !extra.is_empty() {
        dashboards["additionalConfig"] = serde_json::json!(extra);
    }
    // Credentials referenced by `${…}` in the config above come from a Secret,
    // never from the operator's ConfigMap.
    let env: Vec<serde_json::Value> = auth_provider::dashboards_env(spec)
        .keys()
        .map(|k| {
            serde_json::json!({
                "name": k,
                "valueFrom": { "secretKeyRef": { "name": auth_state_secret_name(name), "key": k } }
            })
        })
        .collect();
    if !env.is_empty() {
        dashboards["env"] = serde_json::Value::Array(env);
    }
    // A private IdP CA has to reach the Dashboards container as a FILE: the
    // security-dashboards plugin fetches the discovery document over its own
    // Node TLS stack, which knows nothing about the securityconfig's
    // `pemtrustedcas_content` and dies at boot with
    // UNABLE_TO_VERIFY_LEAF_SIGNATURE (MR4, #56). The config key pointing at
    // this path is emitted by `dashboards_additional_config`.
    if auth_provider::dashboards_ca_pem(spec).is_some() {
        dashboards["additionalVolumes"] = serde_json::json!([{
            "name": "velox-idp-ca",
            "path": auth_provider::IDP_CA_DIR,
            "secret": {
                "secretName": auth_state_secret_name(name),
                "items": [{ "key": auth_provider::IDP_CA_KEY, "path": auth_provider::IDP_CA_KEY }],
            },
            // Rotating the CA changes only the Secret, not the CR, so without
            // this the pod keeps the old PEM until something else rolls it.
            "restartPods": true,
        }]);
    }

    manifest["spec"] = serde_json::json!({
        "security": { "config": {
            "securityConfigSecret": { "name": securityconfig_secret_name(name) },
            // Re-stated so this manager keeps the admin path bound even if the
            // full-manifest apply is ever reordered.
            "adminCredentialsSecret": { "name": admin_secret_name(name) },
        }},
        "dashboards": dashboards,
    });
    manifest
}

/// Revert patch for a cluster whose securityconfig we already own.
///
/// It differs from `auth_cr_patch(.., Internal, ..)` in the one way that
/// matters: `securityConfigSecret` STAYS set, pointing at the internal-only
/// file set. Clearing it would leave the operator with nothing to apply, and
/// the previously pushed authc domain would stay live in the security index
/// (MR4 — the operator's update job only ever rewrites `internal_users.yml`).
///
/// The Dashboards side is emptied: no `additionalConfig`, no injected env, and
/// the credentials secret handed back to the operator.
fn auth_cr_patch_internal_owned(name: &str) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "opensearch.org/v1",
        "kind": "OpenSearchCluster",
        "metadata": { "name": name, "labels": { LABEL_AUTH_KIND: "internal" } },
        "spec": {
            "security": { "config": {
                "securityConfigSecret": { "name": securityconfig_secret_name(name) },
                "adminCredentialsSecret": { "name": admin_secret_name(name) },
            }},
            "dashboards": {},
        },
    })
}

/// bcrypt hash in the `$2y$` variant. `$2b$` (what the crate emits) is the same
/// algorithm with a different tag, but the security plugin's verifier is the
/// stricter of the two — so normalize rather than hope.
fn bcrypt_2y(password: &str) -> Result<String> {
    let h = bcrypt::hash(password, bcrypt::DEFAULT_COST).context("hashing account password")?;
    Ok(h.replacen("$2b$", "$2y$", 1))
}

/// A generated credential for something that is not an OpenSearch account.
///
/// Same generator, same rules (no leading `-`, mixed classes) as the cluster
/// admin password, because the same hazards apply: these end up in argv, in
/// YAML and in copy-paste instructions.
pub(crate) fn gen_token() -> Result<String> {
    gen_admin_password()
}

/// bcrypt (`$2y$`) for callers outside this module — htpasswd files and the
/// Prometheus web-config format both want that variant.
pub(crate) fn bcrypt_hash(password: &str) -> Result<String> {
    bcrypt_2y(password)
}

/// Copy a `kubernetes.io/tls` Secret from the app namespace into another one.
///
/// An Ingress can only name a Secret in its **own** namespace, and the OTel
/// stack's Services live in `velox-agents` while the operator-managed TLS
/// material lives here. Without the copy the routes fall back to the ingress
/// controller's self-signed default, which is a browser warning on an endpoint
/// we are telling people to point production exporters at.
pub async fn copy_tls_secret(client: &Client, secret_name: &str, target_ns: &str) -> Result<()> {
    let src: Api<Secret> = Api::namespaced(client.clone(), ns());
    let Some(s) = src
        .get_opt(secret_name)
        .await
        .context("reading TLS secret")?
    else {
        bail!("TLS secret {secret_name} not found in {}", ns());
    };
    // `stringData` rather than `data`: the API server decodes the source for us
    // into bytes, and PEM is text — round-tripping through base64 by hand would
    // add a dependency for nothing.
    let data = s.data.unwrap_or_default();
    let pem = |k: &str| {
        data.get(k)
            .and_then(|v| String::from_utf8(v.0.clone()).ok())
            .unwrap_or_default()
    };
    let (cert, key) = (pem("tls.crt"), pem("tls.key"));
    if cert.is_empty() || key.is_empty() {
        bail!("TLS secret {secret_name} has no tls.crt/tls.key");
    }
    let manifest = serde_json::json!({
        "apiVersion": "v1", "kind": "Secret", "type": "kubernetes.io/tls",
        "metadata": { "name": secret_name, "namespace": target_ns },
        "stringData": { "tls.crt": cert, "tls.key": key }
    });
    let dst: Api<Secret> = Api::namespaced(client.clone(), target_ns);
    dst.patch(
        secret_name,
        &PatchParams::apply("veloxsearch-otel").force(),
        &Patch::Apply(&manifest),
    )
    .await
    .with_context(|| format!("copying TLS secret into {target_ns}"))?;
    Ok(())
}

async fn apply_secret(
    secrets: &Api<Secret>,
    dep: &Deployment,
    name: &str,
    data: BTreeMap<String, String>,
) -> Result<()> {
    apply_secret_with(secrets, dep, name, data, AUTH_FIELD_MANAGER).await
}

/// Same, under a caller-chosen field manager: a Secret owned by one feature
/// must not be pruned when another feature re-applies its own set of keys.
async fn apply_secret_with(
    secrets: &Api<Secret>,
    dep: &Deployment,
    name: &str,
    data: BTreeMap<String, String>,
    field_manager: &str,
) -> Result<()> {
    let manifest = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": name,
            "namespace": dep.namespace(),
            "labels": dep.owner_labels(),
        },
        "stringData": data,
    });
    secrets
        .patch(
            name,
            &PatchParams::apply(field_manager).force(),
            &Patch::Apply(&manifest),
        )
        .await
        .with_context(|| format!("applying secret {name}"))?;
    Ok(())
}

/// The `kibanaserver` password, creating the Secret on first use. Returned in
/// clear because the caller has to bcrypt it into `internal_users.yml`.
async fn ensure_dashboards_secret(client: &Client, dep: &Deployment) -> Result<String> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), dep.namespace());
    let secret_name = dashboards_secret_name(dep.name());
    if let Some(s) = secrets.get_opt(&secret_name).await? {
        if let Some(p) = s
            .data
            .as_ref()
            .and_then(|d| d.get("password"))
            .and_then(|b| String::from_utf8(b.0.clone()).ok())
        {
            return Ok(p);
        }
    }
    let password = gen_admin_password()?;
    let mut data = BTreeMap::new();
    data.insert("username".to_string(), DASHBOARDS_USER.to_string());
    data.insert("password".to_string(), password.clone());
    apply_secret(&secrets, dep, &secret_name, data).await?;
    Ok(password)
}

/// The saved spec, or `Internal` when a deployment has never been configured.
/// Unreadable state degrades to `Internal` rather than erroring: the caller is
/// about to overwrite it, and the CR is the authority on what is actually
/// applied.
pub async fn get_auth_provider(dep: &Deployment) -> Result<AuthProviderSpec> {
    validate_name(dep.name())?;
    let client = client().await?;
    Ok(read_auth_spec(&client, dep).await)
}

async fn read_auth_spec(client: &Client, dep: &Deployment) -> AuthProviderSpec {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), dep.namespace());
    let Ok(Some(s)) = secrets.get_opt(&auth_state_secret_name(dep.name())).await else {
        return AuthProviderSpec::default();
    };
    s.data
        .as_ref()
        .and_then(|d| d.get(AUTH_SPEC_KEY))
        .and_then(|b| String::from_utf8(b.0.clone()).ok())
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default()
}

/// Point a deployment at an identity provider — or, with `Internal`, hand its
/// security configuration back to the operator.
///
/// Day-2 by construction: it edits an existing CR, never re-creates it. Order
/// matters — the Secrets exist before the CR references them, so the operator's
/// reconcile never sees a dangling reference; on removal the CR is pruned first
/// so the Secrets are unreferenced before they are deleted.
pub async fn set_auth_provider(dep: &Deployment, incoming: AuthProviderSpec) -> Result<()> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    // Existence-first (#52): configuring auth for a deployment that isn't there
    // would leave orphan Secrets a later create could silently adopt.
    ensure_namespace_exists(&client, dep.namespace()).await?;
    if os_api(&client, dep).get_opt(name).await?.is_none() {
        bail!(
            "no deployment named '{name}' in namespace '{}' — cannot configure its authentication",
            dep.namespace()
        );
    }

    // Credentials the client echoed back untouched resolve against what is
    // stored; validation then rejects anything still unresolved.
    let stored = read_auth_spec(&client, dep).await;
    let spec = auth_provider::merge_secrets(&incoming, &stored);
    let access = crate::access::get().await?;
    let public = auth_provider::public_url(name, &access.mode, &access.base_domain);
    auth_provider::validate(&spec, &access.mode, public.as_deref())?;

    let secrets: Api<Secret> = Api::namespaced(client.clone(), dep.namespace());
    let os = os_api(&client, dep);
    let pp = PatchParams::apply(AUTH_FIELD_MANAGER).force();

    if matches!(spec.provider, AuthProvider::Internal) {
        // A cluster we never touched still has the operator's own securityconfig
        // in its security index, so there is nothing to undo — clear the CR and
        // drop our Secrets.
        //
        // A cluster we DID configure is different, and dropping the Secret there
        // is a security hole rather than a revert (MR4, verified live): the
        // operator's update job runs `securityadmin -f internal_users.yml -t
        // internalusers` and never rewrites `config.yml`, so the directory /
        // IdP domain we pushed stays live in the security index while the app
        // reports `internal`. Push an internal-only securityconfig instead and
        // keep owning it.
        let owned = secrets
            .get_opt(&securityconfig_secret_name(name))
            .await
            .context("looking for an existing securityconfig")?
            .is_some();

        if owned {
            let (admin_user, admin_password) = admin_creds(dep).await;
            if admin_password.is_empty() {
                bail!(
                    "cannot read the admin credentials of '{name}' — refusing to rewrite its \
                     security configuration, which would lock every account out"
                );
            }
            let dashboards_password = ensure_dashboards_secret(&client, dep).await?;
            let files = auth_provider::internal_only_security_config_files(&Accounts {
                admin_user: &admin_user,
                admin_hash: &bcrypt_2y(&admin_password)?,
                dashboards_user: DASHBOARDS_USER,
                dashboards_hash: &bcrypt_2y(&dashboards_password)?,
            })?;
            apply_secret(&secrets, dep, &securityconfig_secret_name(name), files).await?;
            // Keep `securityConfigSecret` pointed at it: clearing the field
            // would stop the operator from ever applying the revert.
            os.patch(
                name,
                &pp,
                &Patch::Apply(&auth_cr_patch_internal_owned(name)),
            )
            .await
            .context("pointing the cluster CR at the internal-only securityconfig")?;
        } else {
            os.patch(name, &pp, &Patch::Apply(&auth_cr_patch(name, &spec, None)))
                .await
                .context("removing the auth provider from the cluster CR")?;
            if let Err(e) = secrets
                .delete(&securityconfig_secret_name(name), &DeleteParams::default())
                .await
            {
                tracing::warn!("deleting the securityconfig after reverting: {e:#}");
            }
        }

        // The provider spec and the Dashboards credential env go either way:
        // nothing references them once the kind is `internal`.
        for s in [auth_state_secret_name(name), dashboards_secret_name(name)] {
            if let Err(e) = secrets.delete(&s, &DeleteParams::default()).await {
                tracing::warn!("deleting {s} after reverting to internal auth: {e:#}");
            }
        }
        return Ok(());
    }

    // INVARIANT (ADR-045): our securityconfig REPLACES the operator's, so both
    // accounts it seeds have to be reproduced from passwords we can read. An
    // unreadable admin password means we would write a securityconfig nobody
    // can authenticate against — refuse instead.
    let (admin_user, admin_password) = admin_creds(dep).await;
    if admin_password.is_empty() {
        bail!(
            "cannot read the admin credentials of '{name}' — refusing to replace its security \
             configuration, which would lock every account out"
        );
    }
    let dashboards_password = ensure_dashboards_secret(&client, dep).await?;
    let admin_hash = bcrypt_2y(&admin_password)?;
    let dashboards_hash = bcrypt_2y(&dashboards_password)?;
    let files = auth_provider::security_config_files(
        &spec,
        &Accounts {
            admin_user: &admin_user,
            admin_hash: &admin_hash,
            dashboards_user: DASHBOARDS_USER,
            dashboards_hash: &dashboards_hash,
        },
        public.as_deref(),
    )?
    .context("internal kind reached the external-provider path")?;

    apply_secret(&secrets, dep, &securityconfig_secret_name(name), files).await?;

    let mut state = auth_provider::dashboards_env(&spec);
    state.insert(
        AUTH_SPEC_KEY.to_string(),
        serde_json::to_string(&spec).context("serializing the auth provider spec")?,
    );
    // Same Secret carries the IdP CA, which the CR mounts as a file into the
    // Dashboards pod (see `auth_cr_patch`).
    if let Some(pem) = auth_provider::dashboards_ca_pem(&spec) {
        state.insert(auth_provider::IDP_CA_KEY.to_string(), pem);
    }
    apply_secret(&secrets, dep, &auth_state_secret_name(name), state).await?;

    // Applying the CR is what triggers the operator's securityconfig update job
    // and the Dashboards rollout — the "applying" window the UI warns about.
    os.patch(
        name,
        &pp,
        &Patch::Apply(&auth_cr_patch(name, &spec, public.as_deref())),
    )
    .await
    .context("wiring the auth provider onto the cluster CR")?;
    Ok(())
}

// ─────────────── snapshot repository + policy (ADR-049) ────────────────

use crate::snapshot::{self, PolicyConfig, SnapshotConfig, SnapshotState};

/// Field manager owning ONLY the snapshot slice of the CR
/// (`spec.general.snapshotRepositories`, `spec.general.keystore`, and the
/// `repository-s3` plugin lists). Separate from the `veloxsearch` manager that
/// applies the full manifest on every save — otherwise every Edit-tab save
/// would prune the whole snapshot configuration, and dropping the slice here
/// would have no way to prune exactly what it added. Same trick as
/// `veloxsearch-auth`.
const SNAPSHOT_FIELD_MANAGER: &str = "veloxsearch-snapshot";

/// Holds the S3 access key / secret key the operator loads into the OpenSearch
/// keystore. Listed in `owned_secret_names` so it dies with the deployment.
fn snapshot_secret_name(name: &str) -> String {
    format!("{name}-{}", snapshot::SECRET_SUFFIX)
}

fn policy_api(client: &Client, dep: &Deployment) -> Api<DynamicObject> {
    policy_api_in(client, dep.namespace())
}

/// Same, addressed by namespace — for `status_from`, which holds the object the
/// scope layer already resolved rather than the capability token itself.
fn policy_api_in(client: &Client, namespace: &str) -> Api<DynamicObject> {
    let gvk = GroupVersionKind::gvk("opensearch.org", "v1", "OpensearchSnapshotPolicy");
    Api::namespaced_with(client.clone(), namespace, &ApiResource::from_gvk(&gvk))
}

/// What a save is going to do, decided server-side. The UI renders this; it
/// never derives it (ADR-049 invariant 4).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SnapshotPlan {
    /// True when the keystore moves — the nodes then roll one at a time.
    pub will_restart: bool,
    pub repo: String,
    pub policy: String,
}

/// The snapshot-owned slice of the CR.
///
/// Pure, so the wiring is asserted without a cluster. `None` (or a disabled
/// config) renders a manifest with nothing under `spec`: server-side apply then
/// removes every field this manager used to own — the repository entry, the
/// keystore entry and the plugin list — which is exactly the revert.
///
/// `pluginsList` carries `repository-s3` because it is **not** bundled in the
/// OpenSearch image (verified on 3.7.0). It is part of the pod spec, so it only
/// ever appears on a deployment that actually uses snapshots.
fn snapshot_cr_patch(name: &str, cfg: Option<&SnapshotConfig>) -> serde_json::Value {
    let mut manifest = serde_json::json!({
        "apiVersion": "opensearch.org/v1",
        "kind": "OpenSearchCluster",
        "metadata": { "name": name },
    });
    let Some(cfg) = cfg.filter(|c| c.enabled) else {
        return manifest;
    };
    manifest["spec"] = serde_json::json!({
        "general": {
            "snapshotRepositories": [snapshot::repo_entry(cfg)],
            "keystore": [snapshot::keystore_entry(&snapshot_secret_name(name))],
            "pluginsList": [snapshot::S3_PLUGIN],
        },
        // The bootstrap pod registers the repository during initialization, so
        // it needs the plugin too (operator docs, "Add secrets to keystore").
        "bootstrap": {
            "pluginsList": [snapshot::S3_PLUGIN],
            "keystore": [snapshot::keystore_entry(&snapshot_secret_name(name))],
        }
    });
    manifest
}

/// Reconstruct the saved configuration from the CRs — there is no separate
/// state Secret, because everything except the credentials is already on the
/// CR and the credentials must never be read back (they return as the
/// `secret_kept` sentinel).
fn snapshot_config_from(
    cr: &serde_json::Value,
    policy: Option<&serde_json::Value>,
) -> SnapshotConfig {
    let repo = cr
        .pointer("/spec/general/snapshotRepositories")
        .and_then(|v| v.as_array())
        .and_then(|a| {
            a.iter()
                .find(|r| r.get("name").and_then(|n| n.as_str()) == Some(snapshot::REPO_NAME))
        });
    let Some(repo) = repo else {
        return SnapshotConfig::default();
    };
    let get = |k: &str| {
        repo.pointer(&format!("/settings/{k}"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let host = get("endpoint");
    let endpoint = if host.is_empty() {
        String::new()
    } else {
        let proto = repo
            .pointer("/settings/protocol")
            .and_then(|v| v.as_str())
            .unwrap_or("https");
        format!("{proto}://{host}")
    };
    let region = match get("region") {
        r if r.is_empty() => "us-east-1".to_string(),
        r => r,
    };

    SnapshotConfig {
        enabled: true,
        bucket: get("bucket"),
        base_path: get("base_path"),
        endpoint,
        region,
        // Absent means the plugin default (false); we always write it.
        path_style_access: get("path_style_access") != "false",
        // Never read back in clear — the UI echoes the sentinel on save and
        // `set_snapshot_config` resolves it against what is stored.
        access_key: snapshot::SECRET_KEPT.to_string(),
        secret_key: snapshot::SECRET_KEPT.to_string(),
        policy: policy_config_from(policy),
    }
}

fn policy_config_from(policy: Option<&serde_json::Value>) -> PolicyConfig {
    let Some(p) = policy.and_then(|p| p.pointer("/spec")) else {
        // No policy CR: the repository is configured but nothing is scheduled.
        return PolicyConfig {
            enabled: false,
            ..PolicyConfig::default()
        };
    };
    let d = PolicyConfig::default();
    let s = |ptr: &str, fallback: &str| {
        p.pointer(ptr)
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(fallback)
            .to_string()
    };
    let n = |ptr: &str, fallback: u32| {
        p.pointer(ptr)
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .unwrap_or(fallback)
    };
    // `maxAge` is written as "<n>d"; anything else falls back to the default
    // rather than silently becoming 0 (which validation would then refuse).
    let max_age_days = p
        .pointer("/deletion/deleteCondition/maxAge")
        .and_then(|v| v.as_str())
        .and_then(|v| v.trim_end_matches('d').parse::<u32>().ok())
        .filter(|d| *d > 0)
        .unwrap_or(d.max_age_days);

    PolicyConfig {
        enabled: true,
        cron: s("/creation/schedule/cron/expression", &d.cron),
        timezone: s("/creation/schedule/cron/timezone", &d.timezone),
        indices: s("/snapshotConfig/indices", &d.indices),
        include_global_state: p
            .pointer("/snapshotConfig/includeGlobalState")
            .and_then(|v| v.as_bool())
            .unwrap_or(d.include_global_state),
        max_age_days,
        max_count: n("/deletion/deleteCondition/maxCount", d.max_count),
        min_count: n("/deletion/deleteCondition/minCount", d.min_count),
    }
}

/// Live state of the snapshot configuration, for the status chip. The operator
/// speaks `PENDING | CREATED | ERROR | IGNORED` and puts its own message in
/// `status.reason` — both are shown verbatim (ADR-045 UI rule 5).
fn snapshot_state_from(
    cfg: &SnapshotConfig,
    policy: Option<&serde_json::Value>,
    cluster_running: bool,
) -> SnapshotState {
    if !cfg.enabled {
        return SnapshotState::default();
    }
    let policy_state = policy
        .and_then(|p| p.pointer("/status/state"))
        .and_then(|v| v.as_str())
        .unwrap_or(if cfg.policy.enabled {
            // The reconciler only runs once the cluster is `PhaseRunning`, so a
            // fresh deployment is pending, not broken.
            "PENDING"
        } else {
            ""
        })
        .to_string();
    let last_error = policy
        .and_then(|p| p.pointer("/status/reason"))
        .and_then(|v| v.as_str())
        .filter(|_| policy_state == "ERROR")
        .unwrap_or("")
        .to_string();
    SnapshotState {
        configured: true,
        repo: cfg.bucket.clone(),
        schedule: if cfg.policy.enabled {
            snapshot::schedule_label(&cfg.policy)
        } else {
            String::new()
        },
        policy_state: if cluster_running || policy.is_some() {
            policy_state
        } else {
            "PENDING".to_string()
        },
        last_error,
    }
}

/// Read a deployment's snapshot configuration + live state. Credentials come
/// back as the `secret_kept` sentinel, never in clear.
pub async fn get_snapshot_config(
    dep: &Deployment,
) -> Result<(SnapshotConfig, SnapshotState, bool)> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let Some(cr) = os_api(&client, dep).get_opt(name).await? else {
        bail!(
            "no deployment named '{name}' in namespace '{}'",
            dep.namespace()
        );
    };
    let policy = policy_api(&client, dep)
        .get_opt(&snapshot::policy_name(name))
        .await
        .ok()
        .flatten()
        .map(|o| o.data);
    let policy =
        policy.or_else(|| pending_policy_from(cr.metadata.annotations.as_ref()).map(|p| p.1));
    let cfg = snapshot_config_from(&cr.data, policy.as_ref());
    let running = cr
        .data
        .pointer("/status/phase")
        .and_then(|v| v.as_str())
        .map(|p| p.eq_ignore_ascii_case("running"))
        .unwrap_or(false);
    let state = snapshot_state_from(&cfg, policy.as_ref(), running);
    Ok((cfg, state, cfg_has_stored_credentials(&client, dep).await))
}

/// Whether a credentials Secret already exists — the difference between "first
/// configuration" (both keys required) and "an edit that keeps them".
async fn cfg_has_stored_credentials(client: &Client, dep: &Deployment) -> bool {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), dep.namespace());
    matches!(
        secrets.get_opt(&snapshot_secret_name(dep.name())).await,
        Ok(Some(_))
    )
}

/// Refuse everything refusable BEFORE the first write (ADR-048 invariant 2,
/// carried over): an invalid configuration must leave no Secret, no CR slice
/// and no policy CR behind.
async fn preflight_snapshot(
    client: &Client,
    dep: &Deployment,
    incoming: &SnapshotConfig,
    stored: &SnapshotConfig,
    has_credentials: bool,
) -> Result<SnapshotPlan> {
    let name = dep.name();
    let cfg = snapshot::with_defaults(name, incoming);
    snapshot::validate(&cfg)?;

    // Credentials: the keystore needs both keys, so a rotation cannot be half a
    // rotation, and a first configuration cannot rely on a Secret that is not
    // there yet.
    let provided = |v: &str| !v.trim().is_empty() && v != snapshot::SECRET_KEPT;
    if cfg.enabled {
        let (a, s) = (provided(&cfg.access_key), provided(&cfg.secret_key));
        if a != s {
            bail!(
                "informe a access key E a secret key juntas: o keystore do OpenSearch \
                 recebe as duas de uma vez, não dá para trocar só uma."
            );
        }
        if !a && !has_credentials {
            bail!("informe a access key e a secret key do bucket S3.");
        }
    }

    let will_restart = snapshot::needs_restart(Some(stored), incoming);
    if will_restart {
        // A restart on a cluster that has not settled compounds two
        // disruptions. This used to check `health != "green"` on its own, which
        // accepts a cluster mid-roll (ADR-050): between two node restarts every
        // pod is up and the cluster reports green. Ask the one predicate.
        let s = get_deployment(dep)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no deployment named '{name}'"))?;
        if !s.activity.settled {
            bail!(
                "esta mudança reinicia os nós e o deployment ainda não está estável \
                 (agora: {} — {}%). Espere terminar e tente de novo.",
                s.activity.stage,
                s.activity.percent
            );
        }
    }

    // Fail here, with a sentence, rather than on the apply with a raw 404: the
    // policy CRD ships with the operator, so its absence means an operator too
    // old for this feature.
    if cfg.enabled && cfg.policy.enabled {
        policy_api(client, dep)
            .list(&ListParams::default().limit(1))
            .await
            .context(
                "o operator instalado não conhece OpensearchSnapshotPolicy — \
                 atualize o OpenSearch Operator para usar snapshots agendados",
            )?;
    }

    Ok(SnapshotPlan {
        will_restart,
        repo: snapshot::REPO_NAME.to_string(),
        policy: snapshot::policy_name(name),
    })
}

/// Read-only plan for a prospective save — what the UI asks before showing the
/// confirmation, so "isto reinicia os nós" is a server answer.
pub async fn plan_snapshot_config(
    dep: &Deployment,
    incoming: &SnapshotConfig,
) -> Result<SnapshotPlan> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let Some(cr) = os_api(&client, dep).get_opt(name).await? else {
        bail!(
            "no deployment named '{name}' in namespace '{}'",
            dep.namespace()
        );
    };
    let policy = policy_api(&client, dep)
        .get_opt(&snapshot::policy_name(name))
        .await
        .ok()
        .flatten()
        .map(|o| o.data);
    let policy =
        policy.or_else(|| pending_policy_from(cr.metadata.annotations.as_ref()).map(|p| p.1));
    let stored = snapshot_config_from(&cr.data, policy.as_ref());
    let has_creds = cfg_has_stored_credentials(&client, dep).await;
    preflight_snapshot(&client, dep, incoming, &stored, has_creds).await
}

/// Configure (or clear) a deployment's snapshot repository and scheduled policy.
///
/// Order matters, the same way it does for the auth provider: on the way in the
/// Secret exists before the CR references it, so the operator's reconcile never
/// sees a dangling keystore reference; on the way out the CR slice is pruned
/// first so the Secret is unreferenced before it is deleted.
pub async fn set_snapshot_config(
    dep: &Deployment,
    incoming: SnapshotConfig,
) -> Result<SnapshotPlan> {
    let name = dep.name();
    validate_name(name)?;
    let client = client().await?;
    let Some(cr) = os_api(&client, dep).get_opt(name).await? else {
        bail!(
            "no deployment named '{name}' in namespace '{}' — cannot configure its snapshots",
            dep.namespace()
        );
    };
    let policy_name = snapshot::policy_name(name);
    let existing_policy = policy_api(&client, dep)
        .get_opt(&policy_name)
        .await
        .ok()
        .flatten()
        .map(|o| o.data);
    let existing_policy = existing_policy
        .or_else(|| pending_policy_from(cr.metadata.annotations.as_ref()).map(|p| p.1));
    let stored = snapshot_config_from(&cr.data, existing_policy.as_ref());
    let has_creds = cfg_has_stored_credentials(&client, dep).await;

    let plan = preflight_snapshot(&client, dep, &incoming, &stored, has_creds).await?;
    let cfg = snapshot::with_defaults(name, &incoming);

    let secrets: Api<Secret> = Api::namespaced(client.clone(), dep.namespace());
    let os = os_api(&client, dep);
    let policies = policy_api(&client, dep);
    let pp = PatchParams::apply(SNAPSHOT_FIELD_MANAGER).force();
    let dp = DeleteParams::default();

    if !cfg.enabled {
        // Prune the CR slice first (the keystore reference goes away), then the
        // policy, then the Secret. Note the repository stays registered inside
        // OpenSearch — the operator's repository reconciler has no Delete path
        // (ADR-049, operator caveat 2). Harmless, and deregistration belongs
        // with the snapshot/restore routes in #83.
        os.patch(name, &pp, &Patch::Apply(&snapshot_cr_patch(name, None)))
            .await
            .context("clearing the snapshot configuration on the cluster CR")?;
        let _ = policies.delete(&policy_name, &dp).await;
        set_pending_policy(&client, dep, None).await?;
        let _ = secrets.delete(&snapshot_secret_name(name), &dp).await;
        return Ok(plan);
    }

    // New key material only. The sentinel (or an empty field) means "keep what
    // is stored", and the stored Secret is left untouched — which is also why
    // it must not be rewritten with the sentinel as its value.
    let provided = |v: &str| !v.trim().is_empty() && v != snapshot::SECRET_KEPT;
    if provided(&cfg.access_key) && provided(&cfg.secret_key) {
        let mut data = BTreeMap::new();
        data.insert(snapshot::KEY_ACCESS.to_string(), cfg.access_key.clone());
        data.insert(snapshot::KEY_SECRET.to_string(), cfg.secret_key.clone());
        apply_secret_with(
            &secrets,
            dep,
            &snapshot_secret_name(name),
            data,
            SNAPSHOT_FIELD_MANAGER,
        )
        .await?;
    }

    os.patch(
        name,
        &pp,
        &Patch::Apply(&snapshot_cr_patch(name, Some(&cfg))),
    )
    .await
    .context("wiring the snapshot repository onto the cluster CR")?;

    let policy_cr = snapshot::policy_cr(dep.namespace(), name, &cfg);
    if cfg.policy.enabled && plan.will_restart {
        // The save rolls every node (plugin + keystore). A policy created now
        // fires its first snapshot into a cluster that is still rolling, and
        // OpenSearch's snapshot management wedges that run in CREATION_START —
        // measured live: ~35 minutes with no scheduled snapshot right after
        // backups were enabled. So the policy waits for the roll, on the CR
        // (restart-safe; it carries no credentials), and the sampler applies
        // it once the deployment has settled (`apply_pending_snapshot_policy`).
        // A policy from an earlier save is removed for the same reason.
        let _ = policies.delete(&policy_name, &dp).await;
        set_pending_policy(&client, dep, Some(&policy_cr)).await?;
    } else if cfg.policy.enabled {
        policies
            .patch(&policy_name, &pp, &Patch::Apply(&policy_cr))
            .await
            .context("applying the scheduled snapshot policy")?;
        set_pending_policy(&client, dep, None).await?;
    } else {
        let _ = policies.delete(&policy_name, &dp).await;
        set_pending_policy(&client, dep, None).await?;
    }

    Ok(plan)
}

/// Annotation on the `OpenSearchCluster` holding a snapshot policy that waits
/// for the node roll its save started: `{"since": <epoch s>, "policy": <CR>}`.
const POLICY_PENDING_ANNOTATION: &str = "veloxsearch.ai/snapshot-policy-pending";
/// Owns that annotation and nothing else, so applying without it removes it.
const POLICY_PENDING_FIELD_MANAGER: &str = "veloxsearch-snapshot-pending";
/// A pending policy is not applied sooner than this after its save, however
/// settled the deployment looks: the operator needs a reconcile to start the
/// roll, and until it does the old revision is all there is — "settled".
const POLICY_DEFER_MIN_SECS: i64 = 90;

async fn set_pending_policy(
    client: &Client,
    dep: &Deployment,
    policy: Option<&serde_json::Value>,
) -> Result<()> {
    let mut annotations = serde_json::Map::new();
    if let Some(p) = policy {
        annotations.insert(
            POLICY_PENDING_ANNOTATION.into(),
            serde_json::json!({ "since": now_secs(), "policy": p })
                .to_string()
                .into(),
        );
    }
    let patch = serde_json::json!({
        "apiVersion": "opensearch.org/v1",
        "kind": "OpenSearchCluster",
        "metadata": { "name": dep.name(), "annotations": annotations }
    });
    os_api(client, dep)
        .patch(
            dep.name(),
            &PatchParams::apply(POLICY_PENDING_FIELD_MANAGER).force(),
            &Patch::Apply(&patch),
        )
        .await
        .context("recording the snapshot policy that waits for the roll")?;
    Ok(())
}

/// The pending policy on a CR, if any: (since, policy CR).
fn pending_policy_from(
    annotations: Option<&BTreeMap<String, String>>,
) -> Option<(i64, serde_json::Value)> {
    let raw = annotations?.get(POLICY_PENDING_ANNOTATION)?;
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    Some((v.get("since")?.as_i64()?, v.get("policy")?.clone()))
}

/// Is a pending policy due? Pure, so the rule is unit-tested.
fn pending_policy_due(since: i64, now: i64, settled: bool) -> bool {
    settled && now - since >= POLICY_DEFER_MIN_SECS
}

/// Sampler step: apply a snapshot policy that was waiting for its save's node
/// roll, once the deployment has settled. A deployment without one costs the
/// CR read only.
pub async fn apply_pending_snapshot_policy(dep: &Deployment) {
    let run = async {
        let client = client().await?;
        let Some(cr) = os_api(&client, dep).get_opt(dep.name()).await? else {
            return Ok(false);
        };
        let Some((since, policy)) = pending_policy_from(cr.metadata.annotations.as_ref()) else {
            return Ok(false);
        };
        if !pending_policy_due(since, now_secs(), is_settled(dep).await?) {
            return Ok(false);
        }
        policy_api(&client, dep)
            .patch(
                &snapshot::policy_name(dep.name()),
                &PatchParams::apply(SNAPSHOT_FIELD_MANAGER).force(),
                &Patch::Apply(&policy),
            )
            .await
            .context("applying the scheduled snapshot policy")?;
        set_pending_policy(&client, dep, None).await?;
        anyhow::Ok(true)
    };
    match run.await {
        Ok(true) => tracing::info!("{dep}: node roll done, scheduled snapshot policy applied"),
        Ok(false) => {}
        Err(e) => tracing::warn!("{dep}: pending snapshot policy: {e:#}"),
    }
}

/// Ask OpenSearch itself whether the repository actually works — the analogue
/// of the auth provider's reachability probe. Writes nothing: `_verify` only
/// has every node try to reach the bucket.
pub async fn verify_snapshot_repo(dep: &Deployment) -> Result<String> {
    let name = dep.name();
    validate_name(name)?;
    let base = crate::recipes::os_base(dep);
    let c = crate::recipes::http()?;
    let (u, p) = admin_creds(dep).await;
    let resp = c
        .post(format!("{base}/_snapshot/{}/_verify", snapshot::REPO_NAME))
        .basic_auth(&u, Some(&p))
        .send()
        .await
        .context("contacting OpenSearch to verify the snapshot repository")?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if status.is_success() {
        let nodes = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("nodes").and_then(|n| n.as_object()).map(|o| o.len()))
            .unwrap_or(0);
        return Ok(format!("{nodes}"));
    }
    // The S3 reason (403, wrong endpoint, missing bucket) is inside the body —
    // it is the only thing that tells the user what to fix, so it is passed
    // through instead of being flattened into "verification failed".
    let reason = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/root_cause/0/reason")
                .or_else(|| v.pointer("/error/reason"))
                .and_then(|r| r.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.chars().take(400).collect());
    bail!("{reason}");
}

// ───────────── per-tenant isolation primitives (#81, ADR-044/051) ─────────────
//
// The cluster-level floor under `scope.rs`'s app-layer walls: one namespace per
// tenant, a ResourceQuota rendered from that tenant's Postgres `quotas` row, a
// LimitRange that makes the quota safe to enforce, and a default-deny
// NetworkPolicy set. Provisioned at signup (`tenants.rs`), idempotent on re-run
// (server-side apply), and refusing to emit a manifest it could not fully
// render — an unresolved `VELOX_*` token would produce an object that selects
// nothing and denies nothing, which is the silent failure this section exists
// to prevent.

/// The vendored templates (ADR-044), applied by [`crate::bootstrap::apply_bundle`],
/// which sorts Namespace first so the namespaced objects have somewhere to land.
const TENANT_TEMPLATES: [&str; 4] = [
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/deploy/tenant-templates/namespace.yaml"
    )),
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/deploy/tenant-templates/resourcequota.yaml"
    )),
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/deploy/tenant-templates/limitrange.yaml"
    )),
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/deploy/tenant-templates/networkpolicy.yaml"
    )),
];

/// Field manager for tenant primitives. Its own manager (not `veloxsearch`) so
/// re-rendering a quota prunes exactly the quota's fields and nothing else —
/// the `veloxsearch-auth` / `veloxsearch-secreset` precedent.
const TENANT_FIELD_MANAGER: &str = "veloxsearch-tenant";

/// Namespaces the tenant NetworkPolicy set punches holes for. Every one is a
/// *peer* in a policy, so a wrong value is a silently broken flow rather than a
/// visible error — hence each is read from where the code that actually uses it
/// reads, or from explicit config, never re-typed as a fresh literal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceLayout {
    /// Where the control plane and the operator run (`ns()`).
    pub control_plane: String,
    /// The ingress controller's namespace. Traefik on both the Tornis cluster
    /// and a generic k3s install, but the namespace differs by distribution
    /// (`traefik` here, `kube-system` on stock k3s), so it is configurable.
    pub ingress: String,
    /// Where collection agents run (`agents::AGENT_NS`).
    pub agents: String,
    /// The ADR-042 snapshot MinIO. Nothing deploys it yet, so this egress hole
    /// is a forward declaration: it selects nothing until a namespace by this
    /// name exists, and it is configurable for an install that puts MinIO
    /// somewhere else.
    pub minio: String,
}

impl NamespaceLayout {
    /// The layout of the cluster this process is running in.
    pub fn current() -> Self {
        Self {
            control_plane: ns().to_string(),
            ingress: env_ns("VELOX_INGRESS_NAMESPACE", "traefik"),
            agents: crate::agents::AGENT_NS.to_string(),
            minio: env_ns("VELOX_MINIO_NAMESPACE", "minio"),
        }
    }
}

/// A namespace name from the environment, falling back when unset or blank.
fn env_ns(var: &str, default: &str) -> String {
    std::env::var(var)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// Who we are provisioning for: the three `tenants` columns the manifests need.
/// Passed in rather than read here — Postgres is `tenants.rs`'s business, the
/// cluster is this module's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TenantIdentity {
    /// `tenants.id` — the `veloxsearch.ai/tenant` owner-label value (#80).
    pub id: String,
    /// `tenants.slug`.
    pub slug: String,
    /// `tenants.namespace` (`velox-t-<slug>`).
    pub namespace: String,
}

/// The tenant's ADR-041 `quotas` row. The ResourceQuota is a *rendering* of
/// this, never numbers typed into a manifest: Postgres stays authoritative, so
/// a quota change is a re-render and a re-apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TenantQuota {
    pub max_deployments: i32,
    pub max_total_disk_gb: i32,
    pub max_nodes: i32,
}

/// What lands in `ResourceQuota.spec.hard`, as K8s quantity strings.
#[derive(Clone, Debug, PartialEq, Eq)]
struct QuotaHard {
    pods: String,
    cpu_req: String,
    cpu_lim: String,
    mem_req: String,
    mem_lim: String,
    storage: String,
    pvcs: String,
    deployments: String,
}

/// Object-count headroom. A rolling update runs the new pod (and, on a resize,
/// its PVC) alongside the old one, so a quota sized to the steady state would
/// deadlock the very update it exists to survive.
const QUOTA_COUNT_HEADROOM: i64 = 2;
/// Per-deployment auxiliary allowance on top of the OpenSearch nodes: the
/// Dashboards pod plus the operator's short-lived securityconfig job. These are
/// ADR-044's worked-default deltas made explicit (`requests.cpu` 4 against 3
/// node-CPUs; `limits.memory` 12Gi against 9Gi of Guaranteed node memory).
const AUX_CPU_REQ_MILLIS: i64 = 1000;
const AUX_CPU_LIM_MILLIS: i64 = 1000;
const AUX_MEM_REQ_MIB: i64 = 1024;
const AUX_MEM_LIM_MIB: i64 = 3072;

/// Render `spec.hard` from the tenant's quota row and the **largest** sizing
/// preset — the worst case the tenant can actually ask for — reading the preset
/// from [`sizing`] so there is never a second copy of those numbers (the rule
/// `preset_requests` already applies for the capacity planner).
///
/// ADR-044's worked default (1 deployment × 3 nodes × 50Gi) renders to
/// pods 8 · requests.cpu 4 · limits.cpu 7 · requests.memory 10Gi ·
/// limits.memory 12Gi · requests.storage 50Gi · pvcs 6 · clusters 1 — pinned by
/// the unit tests below.
fn render_quota_hard(q: &TenantQuota) -> Result<QuotaHard> {
    if q.max_deployments < 0 || q.max_nodes < 0 || q.max_total_disk_gb < 0 {
        bail!("quota row has a negative value: {q:?}");
    }
    let largest = PRESET_SIZES
        .last()
        .context("PRESET_SIZES is empty — no largest preset to size a quota from")?;
    let s = sizing(largest);
    let deployments = i64::from(q.max_deployments);
    let nodes = i64::from(q.max_nodes);
    let node_cpu_req = cpu_millis(s.cpu_req)?;
    let node_cpu_lim = cpu_millis(s.cpu_lim)?;
    // ADR-035: OpenSearch node memory is request == limit (Guaranteed QoS), so
    // both memory sums start from the same per-node number.
    let node_mem = mem_mib(s.mem)?;

    Ok(QuotaHard {
        // Each deployment is `max_nodes` OpenSearch pods plus one Dashboards pod.
        pods: (deployments * (nodes + 1) * QUOTA_COUNT_HEADROOM).to_string(),
        cpu_req: fmt_cpu(deployments * (nodes * node_cpu_req + AUX_CPU_REQ_MILLIS)),
        cpu_lim: fmt_cpu(deployments * (nodes * node_cpu_lim + AUX_CPU_LIM_MILLIS)),
        mem_req: fmt_mem(deployments * (nodes * node_mem + AUX_MEM_REQ_MIB)),
        mem_lim: fmt_mem(deployments * (nodes * node_mem + AUX_MEM_LIM_MIB)),
        // The disk budget is the tenant's own column, not a derived number: it
        // is the one quota the operator actually sells.
        storage: format!("{}Gi", q.max_total_disk_gb),
        // One PVC per OpenSearch node; Dashboards is stateless.
        pvcs: (deployments * nodes * QUOTA_COUNT_HEADROOM).to_string(),
        deployments: q.max_deployments.to_string(),
    })
}

/// K8s CPU quantity → millicores. Handles the two forms `sizing()` emits
/// (`"1"`, `"500m"`); anything else is an error rather than a silent zero,
/// because a zero CPU quota rejects every pod in the namespace.
fn cpu_millis(q: &str) -> Result<i64> {
    let q = q.trim();
    let v = match q.strip_suffix('m') {
        Some(n) => n.parse::<i64>().ok(),
        None => q.parse::<f64>().ok().map(|f| (f * 1000.0).round() as i64),
    };
    v.filter(|v| *v >= 0)
        .with_context(|| format!("cannot read '{q}' as a CPU quantity"))
}

/// K8s memory quantity → MiB. Handles `Gi`/`Mi`, the forms `sizing()` emits.
fn mem_mib(q: &str) -> Result<i64> {
    let q = q.trim();
    let v = if let Some(n) = q.strip_suffix("Gi") {
        n.parse::<i64>().ok().map(|g| g * 1024)
    } else if let Some(n) = q.strip_suffix("Mi") {
        n.parse::<i64>().ok()
    } else {
        None
    };
    v.filter(|v| *v >= 0)
        .with_context(|| format!("cannot read '{q}' as a memory quantity"))
}

/// Millicores → the shortest exact quantity string (`4000` → `"4"`).
fn fmt_cpu(millis: i64) -> String {
    if millis % 1000 == 0 {
        (millis / 1000).to_string()
    } else {
        format!("{millis}m")
    }
}

/// MiB → the shortest exact quantity string (`10240` → `"10Gi"`).
fn fmt_mem(mib: i64) -> String {
    if mib % 1024 == 0 {
        format!("{}Gi", mib / 1024)
    } else {
        format!("{mib}Mi")
    }
}

/// The first `VELOX_<TOKEN>` still standing in a rendered document, if any.
///
/// Checked over the whole file, comments included — a template's header lists
/// its own tokens, and those get substituted too, so a stale name there is a
/// stale name in the manifest below it. `VELOX_*` (the templates' way of
/// writing "the token family") is not a token: a real one continues with an
/// upper-case letter or a digit.
fn unresolved_token(doc: &str) -> Option<String> {
    const MARK: &str = "VELOX_";
    let mut from = 0;
    while let Some(rel) = doc[from..].find(MARK) {
        let at = from + rel;
        let rest = &doc[at + MARK.len()..];
        if rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return Some(doc[at..].chars().take(40).collect());
        }
        from = at + MARK.len();
    }
    None
}

/// Render the four templates into one multi-doc YAML bundle.
///
/// Refuses rather than emits when anything is off: an empty tenant id (the
/// owner label would match everything), a slug that is not a DNS-1123 label, a
/// namespace that is not the ADR-041 `velox-t-` mapping of that slug (so a bad
/// row cannot make us apply a default-deny NetworkPolicy to `kube-system`), or
/// a `VELOX_` token left standing after substitution.
fn render_tenant_bundle(
    t: &TenantIdentity,
    q: &TenantQuota,
    layout: &NamespaceLayout,
) -> Result<String> {
    if t.id.trim().is_empty() {
        bail!("tenant id is empty — the owner label would select every object");
    }
    validate_name(&t.slug).context("tenant slug is not a DNS-1123 label")?;
    let expected_ns = format!("{}{}", crate::tenants::NAMESPACE_PREFIX, t.slug);
    if t.namespace != expected_ns {
        bail!(
            "refusing to provision namespace '{}': the ADR-041 mapping for slug '{}' \
             is '{expected_ns}'",
            t.namespace,
            t.slug
        );
    }
    let hard = render_quota_hard(q)?;
    // Longest token first, so no token can be eaten by a shorter prefix of
    // itself (`VELOX_TENANT_NS` vs `VELOX_TENANT_SLUG`).
    let mut tokens: Vec<(&str, &str)> = vec![
        ("VELOX_TENANT_NS", t.namespace.as_str()),
        ("VELOX_TENANT_SLUG", t.slug.as_str()),
        ("VELOX_TENANT_ID", t.id.as_str()),
        ("VELOX_CONTROL_PLANE_NS", layout.control_plane.as_str()),
        ("VELOX_INGRESS_NS", layout.ingress.as_str()),
        ("VELOX_AGENTS_NS", layout.agents.as_str()),
        ("VELOX_MINIO_NS", layout.minio.as_str()),
        ("VELOX_QUOTA_PODS", hard.pods.as_str()),
        ("VELOX_QUOTA_CPU_REQ", hard.cpu_req.as_str()),
        ("VELOX_QUOTA_CPU_LIM", hard.cpu_lim.as_str()),
        ("VELOX_QUOTA_MEM_REQ", hard.mem_req.as_str()),
        ("VELOX_QUOTA_MEM_LIM", hard.mem_lim.as_str()),
        ("VELOX_QUOTA_STORAGE", hard.storage.as_str()),
        ("VELOX_QUOTA_PVCS", hard.pvcs.as_str()),
        ("VELOX_QUOTA_DEPLOYMENTS", hard.deployments.as_str()),
    ];
    tokens.sort_by_key(|(k, _)| std::cmp::Reverse(k.len()));

    let mut out = String::new();
    for template in TENANT_TEMPLATES {
        let mut doc = template.to_string();
        for (token, value) in &tokens {
            doc = doc.replace(token, value);
        }
        // The guard that makes this whole mechanism safe.
        if let Some(near) = unresolved_token(&doc) {
            bail!(
                "tenant template left an unresolved token near '{near}' — the rendered \
                 object would select nothing; add it to render_tenant_bundle"
            );
        }
        out.push_str("---\n");
        out.push_str(&doc);
        if !doc.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

/// Create — or reconcile — a tenant's namespace, ResourceQuota, LimitRange and
/// default-deny NetworkPolicy set.
///
/// Idempotent: everything is server-side applied, so re-running after a quota
/// change re-renders the numbers and leaves the rest alone. Called from signup,
/// and safe to call again from an operator path.
///
/// **What this does not prove:** the NetworkPolicy objects existing is not the
/// same as traffic being denied. Enforcement belongs to the CNI — k3s' embedded
/// controller enforces these, a CNI without policy support accepts them and
/// enforces nothing (ADR-044's enforcement caveat, restated in ADR-051). Only
/// the live cross-tenant probe counts as evidence.
pub async fn provision_tenant(t: &TenantIdentity, q: &TenantQuota) -> Result<()> {
    let bundle = render_tenant_bundle(t, q, &NamespaceLayout::current())?;
    let client = client().await?;
    crate::bootstrap::apply_bundle(&client, &bundle, TENANT_FIELD_MANAGER)
        .await
        .with_context(|| format!("provisioning isolation for tenant '{}'", t.slug))?;
    tracing::info!(
        tenant = %t.slug, namespace = %t.namespace,
        "provisioned tenant namespace, quota, limits and default-deny network policy",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    /// The one-pool `spec.nodePools` every deployment had before ADR-077.
    fn legacy_pools(
        replicas: u32,
        disk: &str,
        mem: &str,
        cpu_req: &str,
        cpu_lim: &str,
    ) -> Vec<serde_json::Value> {
        crate::topology::Topology::legacy(replicas, disk, mem, cpu_req, cpu_lim)
            .render(&node_persistence(true))
    }

    fn pool_json(
        component: &str,
        replicas: u32,
        disk: &str,
        mem: &str,
        roles: &[&str],
    ) -> serde_json::Value {
        serde_json::json!({
            "component": component, "replicas": replicas, "diskSize": disk, "roles": roles,
            "resources": { "requests": { "memory": mem, "cpu": "500m" },
                           "limits": { "memory": mem, "cpu": "2" } },
            "persistence": node_persistence(true),
        })
    }

    /// ADR-077: ready/desired/updated are summed over every pool's
    /// StatefulSet; one not created yet (a pool being added, or a create in
    /// flight) counts as zeros, never as settled.
    #[test]
    fn status_sums_every_pools_statefulset_and_a_missing_one_counts_zero() {
        assert_eq!(
            sum_pool_status(&[Some((3, 3, 3)), None, Some((1, 2, 2))]),
            (4, 5, 5)
        );
        assert_eq!(sum_pool_status(&[]), (0, 0, 0));
    }

    /// ADR-077: the save restates every pool; leaving one out of the
    /// server-side apply would drain and delete it.
    #[test]
    fn a_save_keeps_every_pool_the_cr_has() {
        let ml = pool_json("ml", 2, "10Gi", "8Gi", &["ml"]);
        let cr = serde_json::json!({ "spec": { "nodePools": [
            pool_json("nodes", 3, "30Gi", "4Gi", &["cluster_manager", "data", "ingest"]),
            ml.clone(),
        ]}});
        let topology = crate::topology::Topology::from_cr(&cr)
            .unwrap()
            .unwrap()
            .with_hot(4, "30Gi", "4Gi", Some(("500m", "2")));
        let spec = cluster_spec(
            "prod",
            serde_json::json!({ "version": "3.0.0" }),
            dashboards_spec("3.0.0", 1, ("200m", "500m"), ("512Mi", "1Gi")),
            topology.render(&node_persistence(true)),
        );
        let pools = spec["nodePools"].as_array().unwrap();
        assert_eq!(pools.len(), 2, "{spec}");
        assert_eq!(pools[0]["component"], "nodes");
        assert_eq!(pools[0]["replicas"], 4);
        assert_eq!(pools[1], ml);
    }

    /// Each pool keeps ITS stamp, matched by component, not position: pruning
    /// one is a new pod template, an unasked rolling restart of that pool.
    #[test]
    fn a_save_carries_each_pools_own_restart_stamp() {
        let stamped = |mut p: serde_json::Value, at: &str| {
            p["annotations"] = serde_json::json!({ RESTART_ANNOTATION: at });
            p
        };
        let hot = pool_json("nodes", 3, "30Gi", "4Gi", &["data", "ingest"]);
        let ml = pool_json("ml", 2, "10Gi", "8Gi", &["ml"]);
        let cr = serde_json::json!({ "spec": { "nodePools": [
            stamped(hot.clone(), "2026-12-01T00:00:00Z"),
            stamped(ml.clone(), "2026-12-02T00:00:00Z"),
        ]}});
        // The fresh spec lists ml first, to prove the match is by component.
        let mut spec = cluster_spec(
            "prod",
            serde_json::json!({ "version": "3.0.0" }),
            dashboards_spec("3.0.0", 1, ("200m", "500m"), ("512Mi", "1Gi")),
            vec![ml, hot],
        );
        carry_restart_stamps(&mut spec, Some(&cr));
        assert_eq!(
            spec["nodePools"][0]["annotations"][RESTART_ANNOTATION],
            "2026-12-02T00:00:00Z"
        );
        assert_eq!(
            spec["nodePools"][1]["annotations"][RESTART_ANNOTATION],
            "2026-12-01T00:00:00Z"
        );
    }

    /// Review finding (PR 2): carrying the stamp replaced a pool's whole
    /// `annotations`, so a save dropped every other annotation the pool had —
    /// a new pod template, an unasked restart.
    #[test]
    fn a_save_keeps_a_pools_other_annotations_beside_its_stamp() {
        let mut ml = pool_json("ml", 2, "10Gi", "8Gi", &["ml"]);
        ml["annotations"] = serde_json::json!({
            "example.com/owner": "data-team",
            RESTART_ANNOTATION: "2026-12-02T00:00:00Z",
        });
        let cr = serde_json::json!({ "spec": { "nodePools": [
            pool_json("nodes", 3, "30Gi", "4Gi", &["data", "ingest"]),
            ml.clone(),
        ]}});
        let topology = crate::topology::Topology::from_cr(&cr)
            .unwrap()
            .unwrap()
            .with_hot(3, "30Gi", "4Gi", Some(("500m", "2")));
        let mut spec = cluster_spec(
            "prod",
            serde_json::json!({ "version": "3.0.0" }),
            dashboards_spec("3.0.0", 1, ("200m", "500m"), ("512Mi", "1Gi")),
            topology.render(&node_persistence(true)),
        );
        carry_restart_stamps(&mut spec, Some(&cr));
        assert_eq!(spec["nodePools"][1], ml, "{spec}");
    }

    #[test]
    fn the_disk_guard_reads_the_hot_pool_wherever_it_sits() {
        let cr = serde_json::json!({ "spec": { "nodePools": [
            pool_json("ml", 1, "10Gi", "8Gi", &["ml"]),
            pool_json("nodes", 3, "30Gi", "4Gi", &["data", "ingest"]),
        ]}});
        assert_eq!(hot_disk_of(&cr), Some("30Gi"));
        assert_eq!(hot_disk_of(&serde_json::json!({ "spec": {} })), None);
    }

    /// A stamp on any pool debounces the next restart, not only the first's.
    #[test]
    fn the_restart_debounce_reads_the_newest_stamp_of_any_pool() {
        use k8s_openapi::chrono::{TimeZone, Utc};
        let cr = serde_json::json!({ "spec": { "nodePools": [
            { "component": "nodes", "annotations": { RESTART_ANNOTATION: "2026-11-30T11:00:00Z" } },
            { "component": "ml", "annotations": { RESTART_ANNOTATION: "2026-11-30T12:00:00Z" } },
        ]}});
        let at = Utc.with_ymd_and_hms(2026, 11, 30, 12, 0, 5).unwrap();
        assert_eq!(restart_wait_secs(&cr, at), Some(RESTART_DEBOUNCE_SECS - 5));
    }

    #[test]
    fn an_annotation_update_is_pinned_to_the_version_it_read() {
        // BUG-2: without the resourceVersion a stale writer's merge patch
        // silently wins; with it the API server answers 409 and we re-read.
        let mut obj = DynamicObject::new(
            "logs-ab12",
            &ApiResource::from_gvk(&GroupVersionKind::gvk(
                "opensearch.org",
                "v1",
                "OpenSearchCluster",
            )),
        );
        obj.metadata.resource_version = Some("4711".into());
        let mut a = serde_json::Map::new();
        a.insert(LABEL_MONITORS.into(), serde_json::Value::Null);
        let patch = annotations_cas_patch(&obj, a);
        assert_eq!(patch["metadata"]["resourceVersion"], "4711");
        assert!(patch["metadata"]["annotations"][LABEL_MONITORS].is_null());
        assert!(
            patch.get("spec").is_none(),
            "annotations only, never the spec"
        );
    }

    #[test]
    fn a_policy_waiting_for_the_roll_is_applied_only_once_settled_and_old_enough() {
        // BUG-6: the policy must not land mid-roll, and "settled" seconds after
        // the save is the old revision, not the end of the roll.
        let since = 1_000;
        assert!(!pending_policy_due(since, since + 10, true));
        assert!(!pending_policy_due(
            since,
            since + POLICY_DEFER_MIN_SECS,
            false
        ));
        assert!(pending_policy_due(
            since,
            since + POLICY_DEFER_MIN_SECS,
            true
        ));
    }

    #[test]
    fn a_pending_policy_round_trips_through_its_annotation() {
        let policy =
            serde_json::json!({ "kind": "OpensearchSnapshotPolicy", "spec": { "enabled": true } });
        let mut a = BTreeMap::new();
        a.insert(
            POLICY_PENDING_ANNOTATION.to_string(),
            serde_json::json!({ "since": 42, "policy": policy }).to_string(),
        );
        assert_eq!(pending_policy_from(Some(&a)), Some((42, policy)));
        assert_eq!(pending_policy_from(None), None);
        a.insert(POLICY_PENDING_ANNOTATION.to_string(), "not json".into());
        assert_eq!(pending_policy_from(Some(&a)), None);
    }

    use super::*;

    // ── #27/#96 bounce target: the recovery SOURCE ─────────────────────

    fn pods(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// The cluster-wide `_cat/recovery?active_only=true` reading of the
    /// 2026-09-27 kind stall (OpenSearch 3.7.0, deployment `retb-6yp8`):
    /// every wedged row sources from nodes-1, towards BOTH other nodes. The
    /// byte cell is what 3.7.0 renders without `bytes=b` (`0b`), as probed.
    fn kind_stall_rows() -> serde_json::Value {
        serde_json::json!([
            {"index": ".plugins-ml-config", "shard": "0", "type": "peer", "stage": "init",
             "bytes_recovered": "0b", "source_node": "retb-6yp8-nodes-1", "target_node": "retb-6yp8-nodes-0"},
            {"index": ".plugins-ml-config", "shard": "0", "type": "peer", "stage": "init",
             "bytes_recovered": "0b", "source_node": "retb-6yp8-nodes-1", "target_node": "retb-6yp8-nodes-2"},
            {"index": ".opendistro_security", "shard": "0", "type": "peer", "stage": "init",
             "bytes_recovered": "0b", "source_node": "retb-6yp8-nodes-1", "target_node": "retb-6yp8-nodes-0"},
            {"index": ".opendistro_security", "shard": "0", "type": "peer", "stage": "init",
             "bytes_recovered": "0b", "source_node": "retb-6yp8-nodes-1", "target_node": "retb-6yp8-nodes-2"},
            {"index": "security-auditlog-2026.09.27", "shard": "0", "type": "peer", "stage": "init",
             "bytes_recovered": "0b", "source_node": "retb-6yp8-nodes-1", "target_node": "retb-6yp8-nodes-0"}
        ])
    }

    const RETB_PODS: [&str; 3] = [
        "retb-6yp8-nodes-0",
        "retb-6yp8-nodes-1",
        "retb-6yp8-nodes-2",
    ];

    #[test]
    fn the_kind_stall_bounces_the_source_pod_not_a_receiver() {
        let c = choose_bounce_pod(&kind_stall_rows(), &pods(&RETB_PODS)).unwrap();
        assert_eq!(c.pod, "retb-6yp8-nodes-1");
        assert_eq!(c.by_source, vec![("retb-6yp8-nodes-1".to_string(), 5)]);
        assert_eq!(c.wedged, 5);
    }

    #[test]
    fn the_source_of_the_most_wedged_recoveries_wins() {
        let v = serde_json::json!([
            {"type": "peer", "stage": "init", "bytes_recovered": "0", "source_node": "d-nodes-2", "target_node": "d-nodes-0"},
            {"type": "peer", "stage": "init", "bytes_recovered": "0", "source_node": "d-nodes-1", "target_node": "d-nodes-0"},
            {"type": "peer", "stage": "init", "bytes_recovered": 0, "source_node": "d-nodes-1", "target_node": "d-nodes-2"}
        ]);
        let c = choose_bounce_pod(&v, &pods(&["d-nodes-0", "d-nodes-1", "d-nodes-2"])).unwrap();
        assert_eq!(c.pod, "d-nodes-1");
        assert_eq!(
            c.by_source,
            vec![("d-nodes-1".to_string(), 2), ("d-nodes-2".to_string(), 1)]
        );
    }

    #[test]
    fn only_wedged_peer_recoveries_are_counted() {
        // Moving (bytes in either rendering), past init, and source-less
        // store recoveries are not the wedge.
        let v = serde_json::json!([
            {"type": "peer", "stage": "init", "bytes_recovered": "12kb", "source_node": "d-nodes-2", "target_node": "d-nodes-0"},
            {"type": "peer", "stage": "init", "bytes_recovered": "4096", "source_node": "d-nodes-2", "target_node": "d-nodes-1"},
            {"type": "peer", "stage": "index", "bytes_recovered": "0b", "source_node": "d-nodes-2", "target_node": "d-nodes-1"},
            {"type": "existing_store", "stage": "init", "bytes_recovered": "0b", "source_node": "n/a", "target_node": "d-nodes-2"},
            {"type": "peer", "stage": "init", "bytes_recovered": "0b", "source_node": "d-nodes-1", "target_node": "d-nodes-0"}
        ]);
        let c = choose_bounce_pod(&v, &pods(&["d-nodes-0", "d-nodes-1", "d-nodes-2"])).unwrap();
        assert_eq!(c.pod, "d-nodes-1");
        assert_eq!(c.wedged, 1);
    }

    #[test]
    fn no_wedge_means_no_bounce_never_a_fallback_to_a_receiver() {
        let receivers_only = serde_json::json!([
            {"type": "existing_store", "stage": "init", "bytes_recovered": "0b", "source_node": "n/a", "target_node": "d-nodes-0"},
            {"type": "peer", "stage": "translog", "bytes_recovered": "0b", "source_node": "d-nodes-1", "target_node": "d-nodes-0"}
        ]);
        let all = pods(&["d-nodes-0", "d-nodes-1"]);
        assert_eq!(
            choose_bounce_pod(&receivers_only, &all),
            Err(BounceRefusal::NoWedgedPeerRecovery)
        );
        assert_eq!(
            choose_bounce_pod(&serde_json::json!([]), &all),
            Err(BounceRefusal::NoWedgedPeerRecovery)
        );
        // An error body (a 4xx/5xx answered as JSON) is not a wedge either.
        assert_eq!(
            choose_bounce_pod(&serde_json::json!({"error": "x", "status": 403}), &all),
            Err(BounceRefusal::NoWedgedPeerRecovery)
        );
    }

    #[test]
    fn a_tie_between_sources_is_refused() {
        let v = serde_json::json!([
            {"type": "peer", "stage": "init", "bytes_recovered": "0b", "source_node": "d-nodes-1", "target_node": "d-nodes-0"},
            {"type": "peer", "stage": "init", "bytes_recovered": "0b", "source_node": "d-nodes-2", "target_node": "d-nodes-0"}
        ]);
        assert_eq!(
            choose_bounce_pod(&v, &pods(&["d-nodes-0", "d-nodes-1", "d-nodes-2"])),
            Err(BounceRefusal::AmbiguousSource(vec![
                ("d-nodes-1".to_string(), 1),
                ("d-nodes-2".to_string(), 1)
            ]))
        );
    }

    #[test]
    fn a_source_that_is_not_a_node_pod_is_refused() {
        // e.g. a node named after its host or IP instead of its pod
        let v = serde_json::json!([
            {"type": "peer", "stage": "init", "bytes_recovered": "0b", "source_node": "10-0-0-7", "target_node": "d-nodes-0"}
        ]);
        assert_eq!(
            choose_bounce_pod(&v, &pods(&["d-nodes-0", "d-nodes-1"])),
            Err(BounceRefusal::UnmappedSource("10-0-0-7".to_string()))
        );
        // and the kind stall with its source pod missing from the list
        assert_eq!(
            choose_bounce_pod(
                &kind_stall_rows(),
                &pods(&["retb-6yp8-nodes-0", "retb-6yp8-nodes-2"])
            ),
            Err(BounceRefusal::UnmappedSource(
                "retb-6yp8-nodes-1".to_string()
            ))
        );
    }

    // ── #46 Dashboards hold (ADR-063) ──────────────────────────────────

    #[test]
    fn a_held_dashboards_spec_renders_zero_replicas() {
        let held = dashboards_spec("3.3.0", 0, ("200m", "500m"), ("512Mi", "1Gi"));
        assert_eq!(held["replicas"], 0);
        assert_eq!(
            held["enable"], true,
            "held is not disabled: the Deployment must exist"
        );
        assert_eq!(held["version"], "3.3.0");
        assert_eq!(
            dashboards_spec("3.3.0", 1, ("200m", "500m"), ("512Mi", "1Gi"))["replicas"],
            1
        );
    }

    /// What the API server stores after the operator's first full update of a
    /// CR (observed live 2026-09-26): its Go type carries `replicas` as
    /// `int32` + `omitempty`, so a 0 is dropped from the body, and the CRD's
    /// `default: 1` fills the gap back in.
    fn operator_first_write(sent: &serde_json::Value) -> serde_json::Value {
        let mut stored = sent.clone();
        let dash = stored["spec"]["dashboards"].as_object_mut().unwrap();
        if dash.get("replicas").and_then(|v| v.as_i64()) == Some(0) {
            dash.remove("replicas"); // omitempty
        }
        dash.entry("replicas").or_insert(serde_json::json!(1)); // CRD default
        stored
    }

    #[test]
    fn a_hold_the_operator_rewrote_to_one_is_enforced_again() {
        let sent = serde_json::json!({ "spec": { "dashboards": dashboards_spec("3.3.0", 0, ("200m", "500m"), ("512Mi", "1Gi")) } });
        assert_eq!(dashboards_replicas_of(&sent), 0);
        let stored = operator_first_write(&sent);
        // the stored CR is NOT what we sent — the premise the first cut missed
        assert_eq!(dashboards_replicas_of(&stored), 1);
        // an unsettled cluster whose hold was dropped gets the zero back
        assert_eq!(
            dashboards_hold_step(true, dashboards_replicas_of(&stored), false, false),
            HoldStep::Enforce
        );
        // and a hold in force is left alone
        assert_eq!(
            dashboards_hold_step(true, dashboards_replicas_of(&sent), false, false),
            HoldStep::Nothing
        );
        // a nonzero replicas survives the same round trip untouched
        let running = serde_json::json!({ "spec": { "dashboards": dashboards_spec("3.3.0", 1, ("200m", "500m"), ("512Mi", "1Gi")) } });
        assert_eq!(dashboards_replicas_of(&operator_first_write(&running)), 1);
        // absent reads as the CRD default, as the API server would store it
        assert_eq!(dashboards_replicas_of(&serde_json::json!({})), 1);
    }

    #[test]
    fn a_serving_dashboards_is_never_scaled_by_the_hold() {
        // the hold was lost and Dashboards already booted: only the
        // annotation goes, whatever the cluster's state
        for release_due in [false, true] {
            assert_eq!(
                dashboards_hold_step(true, 1, true, release_due),
                HoldStep::ClearStale
            );
        }
        // #160: the operator rendered a Deployment from the dropped zero, it
        // booted and went Ready while the CR is back at 0. Clearing only the
        // annotation left the CR at 0: the operator scaled the serving replica
        // away and nothing ever released it. Release keeps it at 1.
        for release_due in [false, true] {
            assert_eq!(
                dashboards_hold_step(true, 0, true, release_due),
                HoldStep::Release
            );
        }
        let p = hold_step_patch(HoldStep::ClearStale, "42", 1, 1).unwrap();
        assert!(
            p.get("spec").is_none(),
            "ClearStale must not touch replicas"
        );
        assert!(p["metadata"]["annotations"][LABEL_DASHBOARDS_HOLD].is_null());
    }

    #[test]
    fn hold_steps_release_when_settled_and_do_nothing_without_a_hold() {
        assert_eq!(
            dashboards_hold_step(true, 0, false, true),
            HoldStep::Release
        );
        // a settled cluster whose zero was dropped is released, not re-held
        assert_eq!(
            dashboards_hold_step(true, 1, false, true),
            HoldStep::Release
        );
        for serving in [false, true] {
            assert_eq!(
                dashboards_hold_step(false, 0, serving, false),
                HoldStep::Nothing
            );
        }
    }

    #[test]
    fn every_hold_write_is_pinned_to_the_version_it_was_decided_on() {
        assert_eq!(hold_step_patch(HoldStep::Nothing, "7", 1, 1), None);
        for step in [HoldStep::Enforce, HoldStep::Release, HoldStep::ClearStale] {
            let p = hold_step_patch(step, "7", 1, 1).unwrap();
            assert_eq!(p["metadata"]["resourceVersion"], "7", "{step:?}");
        }
        let enforce = hold_step_patch(HoldStep::Enforce, "7", 1, 1).unwrap();
        assert_eq!(enforce["spec"]["dashboards"]["replicas"], 0);
        assert!(
            enforce["metadata"].get("annotations").is_none(),
            "Enforce keeps the annotation as it is"
        );
        let release = hold_step_patch(HoldStep::Release, "7", 1, 0).unwrap();
        assert_eq!(release["spec"]["dashboards"]["replicas"], 1);
        assert!(release["metadata"]["annotations"][LABEL_DASHBOARDS_HOLD].is_null());
    }

    #[test]
    fn the_dashboards_spec_claims_nothing_the_operator_cannot_render() {
        // Operator 3.0.x has no probe or strategy field under
        // spec.dashboards; an unknown field would be pruned by the API server
        // and read as a fix that is not there.
        let spec = dashboards_spec("3.3.0", 0, ("200m", "500m"), ("512Mi", "1Gi"));
        let keys: Vec<&str> = spec
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        for k in &keys {
            assert!(
                ["enable", "version", "replicas", "resources"].contains(k),
                "unexpected spec.dashboards field {k}"
            );
        }
    }

    #[test]
    fn hold_and_release_move_replicas_and_annotation_together() {
        let hold = dashboards_hold_patch(Some(DASHBOARDS_HOLD_REMEDIATION), 1);
        assert_eq!(hold["spec"]["dashboards"]["replicas"], 0);
        assert_eq!(
            hold["metadata"]["annotations"][LABEL_DASHBOARDS_HOLD],
            DASHBOARDS_HOLD_REMEDIATION
        );
        let release = dashboards_hold_patch(None, 1);
        assert_eq!(release["spec"]["dashboards"]["replicas"], 1);
        // present-and-null is the merge-patch delete of the annotation
        let ann = release["metadata"]["annotations"].as_object().unwrap();
        assert!(ann.contains_key(LABEL_DASHBOARDS_HOLD));
        assert!(ann[LABEL_DASHBOARDS_HOLD].is_null());
        // a merge patch that touched anything else could clobber the spec
        assert_eq!(release["spec"].as_object().unwrap().len(), 1);
        assert_eq!(release["spec"]["dashboards"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn the_hold_is_read_back_off_the_cr() {
        let mut a = std::collections::BTreeMap::new();
        assert_eq!(dashboards_hold_of(None), None);
        assert_eq!(dashboards_hold_of(Some(&a)), None);
        a.insert(LABEL_DASHBOARDS_HOLD.to_string(), String::new());
        assert_eq!(dashboards_hold_of(Some(&a)), None, "empty is no hold");
        a.insert(
            LABEL_DASHBOARDS_HOLD.to_string(),
            DASHBOARDS_HOLD_FIRST_BOOT.to_string(),
        );
        assert_eq!(
            dashboards_hold_of(Some(&a)).as_deref(),
            Some(DASHBOARDS_HOLD_FIRST_BOOT)
        );
    }

    #[test]
    fn the_hold_releases_on_velox_settled_and_quiet_or_after_its_ceiling() {
        let q = DASHBOARDS_RELEASE_QUIET_SECS;
        let max = DASHBOARDS_HOLD_MAX_SECS;
        // velox's own verdict, and the node pool has been still long enough
        assert!(should_release_dashboards(true, true, q, true, 300));
        // settled per the evaluation, but a node pod was just re-created —
        // the live 2026-09-27 case: the operator's post-bootstrap restart,
        // CR still saying green (18s after nodes-0 came back)
        assert!(!should_release_dashboards(true, true, 18, true, 300));
        assert!(!should_release_dashboards(true, true, q - 1, true, 300));
        // unmeasured stillness is never trusted
        assert!(!should_release_dashboards(true, true, 0, true, 300));
        // not settled (yellow, a node not ready, rolling…), however quiet
        assert!(!should_release_dashboards(false, false, 10 * q, true, 300));
        // the ceiling: an initialized cluster that stays yellow with its
        // nodes steady and still gets its Dashboards; an uninitialized one
        // could not authenticate anyway
        assert!(should_release_dashboards(false, true, q, true, max));
        assert!(!should_release_dashboards(false, true, q, true, max - 1));
        assert!(!should_release_dashboards(false, true, q, false, max));
    }

    #[test]
    fn the_ceiling_never_fires_while_nodes_are_rolling() {
        let q = DASHBOARDS_RELEASE_QUIET_SECS;
        // The exact c1 shape (kind, 2026-09-27): +1229s, initialized, the
        // post-bootstrap roll still going — 2/3 nodes ready, a node pod
        // created 19s earlier, health red. The age-only ceiling released here.
        let steady = nodes_steady(2, 2, 3);
        assert!(!steady);
        assert!(!should_release_dashboards(false, steady, 19, true, 1229));
        // any one of the three rolling signals holds it on its own:
        // a node pod not ready…
        assert!(!should_release_dashboards(
            false,
            nodes_steady(2, 3, 3),
            10 * q,
            true,
            1229
        ));
        // …a node not yet on the current revision…
        assert!(!should_release_dashboards(
            false,
            nodes_steady(3, 2, 3),
            10 * q,
            true,
            1229
        ));
        // …or a node pod created inside the quiet period
        assert!(!should_release_dashboards(
            false,
            nodes_steady(3, 3, 3),
            q - 1,
            true,
            1229
        ));
        // and the roll's end is when the ceiling may act
        assert!(should_release_dashboards(
            false,
            nodes_steady(3, 3, 3),
            q,
            true,
            1229
        ));
    }

    #[test]
    fn the_yellow_forever_escape_still_works() {
        // Single-copy storage: every node ready on its revision, nothing
        // moving for an hour, replicas that can never be assigned — yellow
        // forever, never settled. The ceiling must still hand it Dashboards.
        assert!(should_release_dashboards(
            false,
            nodes_steady(1, 1, 1),
            3600,
            true,
            DASHBOARDS_HOLD_MAX_SECS + 1
        ));
        assert!(should_release_dashboards(
            false,
            nodes_steady(3, 3, 3),
            600,
            true,
            3 * DASHBOARDS_HOLD_MAX_SECS
        ));
    }

    #[test]
    fn nodes_are_steady_only_all_ready_on_the_current_revision() {
        assert!(nodes_steady(3, 3, 3));
        assert!(!nodes_steady(2, 3, 3));
        assert!(!nodes_steady(3, 2, 3));
        // nothing asked for, or nothing read, is not a steady pool
        assert!(!nodes_steady(0, 0, 0));
    }

    #[test]
    fn runtime_cluster_role_never_writes_deployments() {
        // ADR-063 withdraws the ADR-055 exception: the operator reverts any
        // Deployment edit, so the grant bought nothing but blast radius.
        use serde::Deserialize;
        let yaml = include_str!("../deploy/install.yaml");
        let cluster = serde_yaml::Deserializer::from_str(yaml)
            .filter_map(|d| serde_yaml::Value::deserialize(d).ok())
            .find(|v| {
                v["kind"].as_str() == Some("ClusterRole")
                    && v["metadata"]["name"].as_str() == Some("veloxsearch-runtime")
            })
            .expect("runtime ClusterRole");
        let writes = cluster["rules"]
            .as_sequence()
            .into_iter()
            .flatten()
            .any(|r| {
                let has = |k: &str, x: &str| {
                    r[k].as_sequence()
                        .into_iter()
                        .flatten()
                        .any(|e| e.as_str() == Some(x))
                };
                has("apiGroups", "apps")
                    && has("resources", "deployments")
                    && ["patch", "update", "create", "delete"]
                        .iter()
                        .any(|v| has("verbs", v))
            });
        assert!(
            !writes,
            "the runtime ClusterRole must not write Deployments"
        );
    }

    // ── runtime RBAC covers the #27/#96 bounce ─────────────────────────

    #[test]
    fn runtime_role_can_bounce_pods_in_the_app_namespace_only() {
        use serde::Deserialize;
        let yaml = include_str!("../deploy/install.yaml");
        let docs: Vec<serde_yaml::Value> = serde_yaml::Deserializer::from_str(yaml)
            .filter_map(|d| serde_yaml::Value::deserialize(d).ok())
            .filter(|v| !v.is_null())
            .collect();
        let grants_pod_delete = |v: &serde_yaml::Value| {
            v["rules"].as_sequence().into_iter().flatten().any(|r| {
                let has = |k: &str, x: &str| {
                    r[k].as_sequence()
                        .into_iter()
                        .flatten()
                        .any(|e| e.as_str() == Some(x))
                };
                has("apiGroups", "") && has("resources", "pods") && has("verbs", "delete")
            })
        };
        let role = docs
            .iter()
            .find(|v| {
                v["kind"].as_str() == Some("Role")
                    && v["metadata"]["name"].as_str() == Some("veloxsearch-runtime")
                    && v["metadata"]["namespace"].as_str() == Some("veloxsearch-system")
            })
            .expect("veloxsearch-system runtime Role");
        assert!(
            grants_pod_delete(role),
            "the #27/#96 bounce needs pods/delete here"
        );
        let cluster = docs
            .iter()
            .find(|v| {
                v["kind"].as_str() == Some("ClusterRole")
                    && v["metadata"]["name"].as_str() == Some("veloxsearch-runtime")
            })
            .expect("runtime ClusterRole");
        assert!(
            !grants_pod_delete(cluster),
            "pod delete must never be cluster-wide"
        );
    }

    #[test]
    fn runtime_role_can_delete_jobs_in_the_app_namespace_only() {
        // #115 / ADR-064: the backstop's one restore retry deletes the
        // operator's failed securityconfig Job. Namespaced, like the bounce.
        use serde::Deserialize;
        let yaml = include_str!("../deploy/install.yaml");
        let docs: Vec<serde_yaml::Value> = serde_yaml::Deserializer::from_str(yaml)
            .filter_map(|d| serde_yaml::Value::deserialize(d).ok())
            .filter(|v| !v.is_null())
            .collect();
        let grants_job_delete = |v: &serde_yaml::Value| {
            v["rules"].as_sequence().into_iter().flatten().any(|r| {
                let has = |k: &str, x: &str| {
                    r[k].as_sequence()
                        .into_iter()
                        .flatten()
                        .any(|e| e.as_str() == Some(x))
                };
                has("apiGroups", "batch") && has("resources", "jobs") && has("verbs", "delete")
            })
        };
        let named = |kind: &str, ns: Option<&str>| {
            docs.iter()
                .find(|v| {
                    v["kind"].as_str() == Some(kind)
                        && v["metadata"]["name"].as_str() == Some("veloxsearch-runtime")
                        && v["metadata"]["namespace"].as_str() == ns
                })
                .expect("runtime role")
        };
        assert!(grants_job_delete(named("Role", Some("veloxsearch-system"))));
        assert!(
            !grants_job_delete(named("ClusterRole", None)),
            "job delete must never be cluster-wide"
        );
    }

    // ── runtime RBAC covers tenant isolation (#122) ───────────────────

    /// Every kind `provision_tenant` applies must be appliable by the runtime
    /// ClusterRole as shipped in `deploy/install.yaml`. Server-side apply is a
    /// PATCH that creates the object when absent, so `get`, `create` and
    /// `patch` are the floor. Tenant namespaces are created at runtime, so the
    /// grant has to be cluster-scoped: no Role can pre-exist inside them.
    ///
    /// A template kind added without its grant fails here, not at a
    /// customer's signup (#122: every tenant ran without walls because this
    /// grant was documented but never shipped).
    #[test]
    fn runtime_cluster_role_can_apply_every_tenant_template_kind() {
        use serde::Deserialize;
        let yaml = include_str!("../deploy/install.yaml");
        let cluster = serde_yaml::Deserializer::from_str(yaml)
            .filter_map(|d| serde_yaml::Value::deserialize(d).ok())
            .find(|v| {
                v["kind"].as_str() == Some("ClusterRole")
                    && v["metadata"]["name"].as_str() == Some("veloxsearch-runtime")
            })
            .expect("runtime ClusterRole");
        let grants = |group: &str, resource: &str, verb: &str| {
            cluster["rules"]
                .as_sequence()
                .into_iter()
                .flatten()
                .any(|r| {
                    let has = |k: &str, x: &str| {
                        r[k].as_sequence()
                            .into_iter()
                            .flatten()
                            .any(|e| e.as_str() == Some(x))
                    };
                    has("apiGroups", group) && has("resources", resource) && has("verbs", verb)
                })
        };

        let bundle = rendered();
        assert!(!bundle.is_empty());
        for doc in &bundle {
            let kind = doc["kind"].as_str().expect("template has a kind");
            let api_version = doc["apiVersion"]
                .as_str()
                .expect("template has an apiVersion");
            let group = api_version.split_once('/').map_or("", |(g, _)| g);
            // Kind → REST resource. Explicit on purpose: a naive plural gets
            // NetworkPolicy wrong, and a new kind must be looked at, not guessed.
            let resource = match kind {
                "Namespace" => "namespaces",
                "ResourceQuota" => "resourcequotas",
                "LimitRange" => "limitranges",
                "NetworkPolicy" => "networkpolicies",
                other => panic!(
                    "tenant template kind {other} is new: map it to its resource here and \
                     grant it to the runtime ClusterRole in deploy/install.yaml"
                ),
            };
            for verb in ["get", "create", "patch"] {
                assert!(
                    grants(group, resource, verb),
                    "the runtime ClusterRole cannot `{verb}` {resource} (apiGroup \
                     {group:?}) — provision_tenant would be forbidden on {kind}"
                );
            }
        }
    }

    // ── stall-remediation policy (#27) ─────────────────────────────────
    //
    // The ACTIONS (throttle raise, pod bounce) are fleet-validated, not
    // unit-testable; the POLICY — when to fire — is pure and proven here.

    #[test]
    fn stall_remediation_respects_budget_and_cooldown() {
        use std::time::Duration;
        // Budget: a legitimate small-index recovery is seconds; 10 min is
        // decisively wedged. One second under the budget must NOT fire.
        assert!(!should_remediate(REMEDIATE_AFTER_SECS - 1, true, None));
        assert!(should_remediate(REMEDIATE_AFTER_SECS, true, None));
        // Cooldown: a recent pass means the bounce is still working through;
        // re-firing adds churn. After the cooldown, a still-stalled recovery
        // legitimately earns a second attempt.
        assert!(!should_remediate(
            9_999_999,
            true,
            Some(Duration::from_secs(60))
        ));
        let just_under = REMEDIATE_COOLDOWN - Duration::from_secs(1);
        assert!(!should_remediate(9_999_999, true, Some(just_under)));
        assert!(should_remediate(9_999_999, true, Some(REMEDIATE_COOLDOWN)));
        // Nothing nameable → nothing to remediate: a stall without an index
        // is reported, not bounced.
        assert!(!should_remediate(9_999_999, false, None));
    }

    /// #46, same policy contract: the .kibana_1 remediation fires on a
    /// crash-loop BUDGET (restarts, the clock that crash-loop backoff itself
    /// keeps) under a cooldown, and only for a container Kubernetes actually
    /// reports as crash-looping — anything else is reported, not deleted.
    #[test]
    fn dashboards_remediation_respects_budget_and_cooldown() {
        use std::time::Duration;
        let recent = Some(Duration::from_secs(30));
        // Budget: one restart is a slow cluster; three full cycles is a
        // deterministically dying boot.
        assert!(!should_remediate_dashboards(
            DASHBOARDS_REMEDIATE_AFTER_RESTARTS - 1,
            "CrashLoopBackOff",
            recent,
            None
        ));
        assert!(should_remediate_dashboards(
            DASHBOARDS_REMEDIATE_AFTER_RESTARTS,
            "CrashLoopBackOff",
            recent,
            None
        ));
        // Cooldown: identical contract to the #27 half.
        assert!(!should_remediate_dashboards(
            9_999,
            "CrashLoopBackOff",
            recent,
            Some(Duration::from_secs(60))
        ));
        let just_under = DASHBOARDS_REMEDIATE_COOLDOWN - Duration::from_secs(1);
        assert!(!should_remediate_dashboards(
            9_999,
            "",
            recent,
            Some(just_under)
        ));
        assert!(should_remediate_dashboards(
            9_999,
            "",
            recent,
            Some(DASHBOARDS_REMEDIATE_COOLDOWN)
        ));
    }

    #[test]
    fn a_probe_kill_loop_that_exits_zero_arms_the_remediation() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateRunning, ContainerStateTerminated, ContainerStatus,
        };
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
        use std::time::Duration;
        // The container status of the live 2026-09-27 deadlock at restart
        // 3: running again at once, last death an exit 0 `Completed` from
        // the startup probe's SIGTERM — no waiting state at all, so never
        // `CrashLoopBackOff`.
        let now = k8s_openapi::chrono::Utc::now();
        let cs = ContainerStatus {
            name: "dashboards".into(),
            restart_count: 3,
            ready: false,
            state: Some(ContainerState {
                running: Some(ContainerStateRunning {
                    started_at: Some(Time(now - k8s_openapi::chrono::Duration::seconds(3))),
                }),
                ..Default::default()
            }),
            last_state: Some(ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code: 0,
                    reason: Some("Completed".into()),
                    finished_at: Some(Time(now - k8s_openapi::chrono::Duration::seconds(4))),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        // Read the way `dashboards_block_in` reads it.
        let waiting = cs
            .state
            .as_ref()
            .and_then(|s| s.waiting.as_ref())
            .and_then(|w| w.reason.clone())
            .unwrap_or_default();
        let last_terminated_ago = last_terminated_ago_of(&cs, now);
        assert_eq!(last_terminated_ago, Some(Duration::from_secs(4)));
        assert_eq!(waiting, "");
        assert!(should_remediate_dashboards(
            cs.restart_count,
            &waiting,
            last_terminated_ago,
            None
        ));
        // Window: the same three restarts, last one long ago, is a boot that
        // stopped dying — not armed.
        assert!(!should_remediate_dashboards(
            3,
            "",
            Some(DASHBOARDS_RESTART_WINDOW + Duration::from_secs(1)),
            None
        ));
        assert!(should_remediate_dashboards(
            3,
            "",
            Some(DASHBOARDS_RESTART_WINDOW),
            None
        ));
        // No readable termination time: only a crash-loop counts as dying now.
        assert!(should_remediate_dashboards(
            3,
            "CrashLoopBackOff",
            None,
            None
        ));
        assert!(!should_remediate_dashboards(9_999, "", None, None));
        assert!(!should_remediate_dashboards(9_999, "Pending", None, None));
    }

    // ── restart-wave wedge watch (#96) ─────────────────────────────────
    //
    // Same split as #27: the ACTIONS (throttle raise, pod bounce, settings
    // hand-back) are the fleet-validated ones reused as-is; the POLICY —
    // what counts as wedged during a wave, when a wave is watched, when the
    // throttle comes back — is pure and proven here.

    fn row(index: &str, stage: &str, secs: i64, bytes: i64) -> RecoveryRow {
        RecoveryRow {
            index: index.into(),
            stage: stage.into(),
            bytes_recovered: bytes,
            secs,
        }
    }

    #[test]
    fn cat_durations_parse_in_every_unit_the_cluster_renders() {
        assert_eq!(parse_cat_duration("2808s"), Some(2_808));
        // the default unit: fractional minutes, exactly the incident's row
        assert_eq!(parse_cat_duration("46.8m"), Some(2_808));
        assert_eq!(parse_cat_duration("1.6s"), Some(1));
        assert_eq!(parse_cat_duration("13h"), Some(46_800));
        assert_eq!(parse_cat_duration("2d"), Some(172_800));
        assert_eq!(parse_cat_duration("850ms"), Some(0));
        // garbage is not evidence
        assert_eq!(parse_cat_duration("-"), None);
        assert_eq!(parse_cat_duration(""), None);
        assert_eq!(parse_cat_duration("soon"), None);
    }

    /// Exactly what `?format=json&h=index,stage,time,bytes_recovered&time=s`
    /// answers for the incident's cluster.
    #[test]
    fn recovery_rows_parse_from_the_cat_payload() {
        let payload = serde_json::json!([
            {"index": ".opendistro_security", "shard": "0", "stage": "init",
             "time": "2808s", "bytes_recovered": 0},
            {"index": "logs-2026.09", "shard": "1", "stage": "index",
             "time": "45s", "bytes_recovered": "8192"}
        ]);
        let rows = parse_recovery_rows(&payload);
        assert_eq!(
            rows,
            vec![
                RecoveryRow {
                    index: ".opendistro_security".into(),
                    stage: "init".into(),
                    bytes_recovered: 0,
                    secs: 2_808,
                },
                RecoveryRow {
                    index: "logs-2026.09".into(),
                    stage: "index".into(),
                    bytes_recovered: 8_192,
                    secs: 45,
                },
            ]
        );

        // A row without a readable stage, duration or byte count is skipped,
        // not guessed.
        let junk = serde_json::json!([{"index": "x", "bytes_recovered": 1}, {"nope": true}]);
        assert!(parse_recovery_rows(&junk).is_empty());
        assert!(parse_recovery_rows(&serde_json::json!({})).is_empty());
    }

    /// The incident, as the detector must see it: two peer recoveries of the
    /// 208-byte security index in `init` at 0 bytes, one healthy recovery
    /// moving bytes beside them.
    #[test]
    fn restart_wave_remediation_fires_on_the_incident_signature() {
        let rows = vec![
            row("logs-2026.09", "index", 45, 8_192),
            row(".opendistro_security", "init", 2_808, 0),
            row(".opendistro_security", "init", 36.8_f64 as i64 * 60, 0),
        ];
        let (index, secs) = restart_wave_should_remediate(&rows, None)
            .expect("46.8m in init at 0 bytes is the wedge");
        assert_eq!(index, ".opendistro_security");
        assert_eq!(secs, 2_808, "the OLDEST wedged row is the one named");
    }

    /// Healthy recoveries never arm a bounce: a fresh one still in its first
    /// seconds, one slowly moving bytes, one already done.
    #[test]
    fn restart_wave_remediation_ignores_healthy_and_fast_recoveries() {
        let rows = vec![
            row(".opendistro_security", "init", 3, 0),
            row("logs-2026.09", "index", RESTART_WEDGE_AFTER_SECS * 3, 4_096),
            row("logs-2026.09", "done", 9_999_999, 0),
        ];
        assert_eq!(restart_wave_should_remediate(&rows, None), None);
    }

    #[test]
    fn restart_wave_remediation_respects_budget_and_shared_cooldown() {
        use std::time::Duration;
        // One second under the budget must NOT fire; the budget second must.
        let almost = vec![row(
            ".opendistro_security",
            "init",
            RESTART_WEDGE_AFTER_SECS - 1,
            0,
        )];
        assert_eq!(restart_wave_should_remediate(&almost, None), None);
        let at = vec![row(
            ".opendistro_security",
            "init",
            RESTART_WEDGE_AFTER_SECS,
            0,
        )];
        assert!(restart_wave_should_remediate(&at, None).is_some());
        // The cooldown is the SAME one #27 fires under — one bounce episode
        // at a time, whichever trigger armed it.
        assert_eq!(
            restart_wave_should_remediate(&at, Some(Duration::from_secs(60))),
            None
        );
        let just_under = REMEDIATE_COOLDOWN - Duration::from_secs(1);
        assert_eq!(restart_wave_should_remediate(&at, Some(just_under)), None);
        assert!(restart_wave_should_remediate(&at, Some(REMEDIATE_COOLDOWN)).is_some());
    }

    #[test]
    fn a_wave_is_in_progress_only_while_the_operator_is_rolling() {
        // The incident: CR `RollingRestart InProgress`, every pod ready.
        assert!(restart_wave_in_progress(
            true,
            1,
            3,
            &[("RollingRestart".into(), "Running".into())]
        ));
        // The other roll signal: pods still converging on the revision.
        assert!(restart_wave_in_progress(true, 1, 3, &[]));
        // The component row alone carries it, even late in the roll.
        assert!(restart_wave_in_progress(
            true,
            3,
            3,
            &[("RollingRestart".into(), "Running".into())]
        ));
        // Finished roll: nothing to watch.
        assert!(!restart_wave_in_progress(
            true,
            3,
            3,
            &[("RollingRestart".into(), "Finished".into())]
        ));
        // First boot: slow security recoveries are the bootstrap's normal
        // price, and the wave watch must never fire into a create.
        assert!(!restart_wave_in_progress(false, 0, 3, &[]));
        assert!(!restart_wave_in_progress(
            false,
            0,
            3,
            &[("RollingRestart".into(), "Running".into())]
        ));
    }

    /// A moving recovery must never read as wedged. Without `bytes=b` the
    /// cluster renders `208b`, which the old parse read as 0 (and so as the
    /// wedge); the query now asks for raw bytes, and both spellings read 208.
    #[test]
    fn a_moving_recovery_in_init_is_never_read_as_wedged() {
        let rendered = |bytes: serde_json::Value| {
            serde_json::json!([{"index": "logs-2026.09", "stage": "init",
                                "time": "900s", "bytes_recovered": bytes}])
        };
        // The old parse, as it was: a failed number read as zero.
        let old = |x: &serde_json::Value| -> i64 {
            x.as_i64()
                .or_else(|| x.as_str().and_then(|s| s.trim().parse().ok()))
                .unwrap_or(0)
        };
        assert_eq!(old(&serde_json::json!("208b")), 0, "the bug being fixed");

        for cell in [
            serde_json::json!("208b"),
            serde_json::json!("208"),
            serde_json::json!(208),
        ] {
            let rows = parse_recovery_rows(&rendered(cell.clone()));
            assert_eq!(rows.len(), 1, "{cell}");
            assert_eq!(rows[0].bytes_recovered, 208, "{cell}");
            assert_eq!(worst_wedged_init(&rows), None, "{cell}");
            assert!(wave_settled(&rows), "{cell}");
        }
        // Zero in either spelling is still the wedge.
        for cell in [serde_json::json!("0b"), serde_json::json!("0")] {
            let rows = parse_recovery_rows(&rendered(cell.clone()));
            assert_eq!(
                worst_wedged_init(&rows).map(|r| r.secs),
                Some(900),
                "{cell}"
            );
        }
        // A size the parser cannot read exactly is not evidence at all.
        assert!(parse_recovery_rows(&rendered(serde_json::json!("12kb"))).is_empty());
    }

    /// The hand-back is bounded: settled recoveries return the throttle at
    /// once, and a raise whose recoveries never settle is still returned
    /// when its episode ends. Never in the pass that just armed a new fire.
    #[test]
    fn the_throttle_is_handed_back_when_settled_or_when_the_episode_ends() {
        use std::time::Duration;
        let early = Duration::from_secs(60);
        let over = THROTTLE_HANDBACK_AFTER;
        assert!(should_hand_back_throttle(early, true, false));
        assert!(!should_hand_back_throttle(early, false, false));
        assert!(!should_hand_back_throttle(
            over - Duration::from_secs(1),
            false,
            false
        ));
        assert!(should_hand_back_throttle(over, false, false));
        // a fire armed this pass keeps its fresh raise, settled or not
        assert!(!should_hand_back_throttle(over, false, true));
        assert!(!should_hand_back_throttle(over, true, true));
    }

    /// The restore half: the throttle comes back only once nothing sits in
    /// `init` at zero bytes, and the hand-back body is the honest opposite
    /// of the #27 raise — `null` removes the transient override entirely.
    #[test]
    fn a_settled_wave_hands_the_throttle_back() {
        // Anything still wedged — even seconds old — holds the raise.
        assert!(!wave_settled(&[row(".opendistro_security", "init", 5, 0)]));
        // Bytes moving, recoveries finished, or the cluster quiet: hand it back.
        assert!(wave_settled(&[row(
            ".opendistro_security",
            "index",
            5,
            4_096
        )]));
        assert!(wave_settled(&[row(
            ".opendistro_security",
            "done",
            9_999,
            208
        )]));
        assert!(wave_settled(&[]));

        let body = restore_throttle_payload();
        assert_eq!(
            body["transient"]["cluster.routing.allocation.node_concurrent_recoveries"],
            serde_json::Value::Null,
            "the reset removes the override; it does not pin another number"
        );
    }

    /// The wave watch fills a gap in the stall diagnosis and never
    /// overwrites it — the diagnosis ran for the verdict, its answers win.
    #[test]
    fn wave_facts_fill_the_diagnosis_without_overwriting_it() {
        use crate::activity::ClusterBlock;
        let wave = ClusterBlock {
            unassigned_shards: -1,
            recovery_index: ".opendistro_security".into(),
            recovery_stage: "init".into(),
            recovery_secs: 2_808,
            remediated_node: Some("demo0-nodes-1".into()),
        };
        // A diagnosis that answered keeps every one of its answers.
        let full = ClusterBlock {
            unassigned_shards: 7,
            recovery_index: "logs-2026.09".into(),
            recovery_stage: "index".into(),
            recovery_secs: 90,
            remediated_node: Some("demo0-nodes-0".into()),
        };
        let merged = merge_cluster_facts(full.clone(), Some(wave.clone()));
        assert_eq!(merged, full);
        // A diagnosis that came back empty gains the wave's facts.
        let empty = ClusterBlock::default();
        let merged = merge_cluster_facts(empty, Some(wave));
        assert_eq!(merged.recovery_index, ".opendistro_security");
        assert_eq!(merged.recovery_stage, "init");
        assert_eq!(merged.recovery_secs, 2_808);
        assert_eq!(merged.remediated_node.as_deref(), Some("demo0-nodes-1"));
        // No wave, no change.
        assert_eq!(
            merge_cluster_facts(ClusterBlock::default(), None),
            ClusterBlock::default()
        );
    }

    // ── per-tenant isolation primitives (#81, ADR-044/051) ─────────────
    //
    // These prove the MANIFESTS, not the cluster. Whether a rendered
    // NetworkPolicy actually drops a packet is the CNI's business and is
    // verified nowhere in this repo — see ADR-051's "not verified here".

    fn tenant_fixture() -> TenantIdentity {
        TenantIdentity {
            id: "11111111-2222-3333-4444-555555555555".into(),
            slug: "acme-corp".into(),
            namespace: "velox-t-acme-corp".into(),
        }
    }

    /// The ADR-041 default `quotas` row.
    fn default_quota() -> TenantQuota {
        TenantQuota {
            max_deployments: 1,
            max_total_disk_gb: 50,
            max_nodes: 3,
        }
    }

    /// Deliberately NOT the process's real layout: `NamespaceLayout::current()`
    /// reads process env, which other tests share. Every peer name here is
    /// distinctive so a test can prove the policy carries *these* values rather
    /// than a literal baked into the template.
    fn test_layout() -> NamespaceLayout {
        NamespaceLayout {
            control_plane: "velox-control".into(),
            ingress: "velox-ingress".into(),
            agents: "velox-agent-fleet".into(),
            minio: "velox-snapshots".into(),
        }
    }

    fn parse_bundle(bundle: &str) -> Vec<serde_json::Value> {
        serde_yaml::Deserializer::from_str(bundle)
            .filter_map(|de| {
                let v: serde_json::Value = serde::Deserialize::deserialize(de)
                    .expect("rendered bundle must be valid YAML");
                v.is_object().then_some(v)
            })
            .collect()
    }

    fn rendered() -> Vec<serde_json::Value> {
        let bundle =
            render_tenant_bundle(&tenant_fixture(), &default_quota(), &test_layout()).unwrap();
        parse_bundle(&bundle)
    }

    fn hard(bundle: &[serde_json::Value], key: &str) -> String {
        bundle
            .iter()
            .find(|d| d["kind"] == "ResourceQuota")
            .and_then(|d| d["spec"]["hard"].get(key))
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("ResourceQuota has no spec.hard.{key}"))
            .to_string()
    }

    /// ADR-044's worked default, pinned. If someone changes a headroom constant
    /// or the sizing table, this is the test that says the ADR now disagrees
    /// with the code.
    #[test]
    fn tenant_quota_renders_the_adr044_worked_default() {
        let b = rendered();
        assert_eq!(hard(&b, "pods"), "8");
        assert_eq!(hard(&b, "requests.cpu"), "4");
        assert_eq!(hard(&b, "limits.cpu"), "7");
        assert_eq!(hard(&b, "requests.memory"), "10Gi");
        assert_eq!(hard(&b, "limits.memory"), "12Gi");
        assert_eq!(hard(&b, "requests.storage"), "50Gi");
        assert_eq!(hard(&b, "persistentvolumeclaims"), "6");
        assert_eq!(hard(&b, "count/opensearchclusters.opensearch.org"), "1");
    }

    /// The point of the quota being *rendered*: every number moves with the
    /// tenant's Postgres row. A hardcoded manifest would pass the test above
    /// and fail this one.
    #[test]
    fn tenant_quota_is_wired_to_the_row_not_baked_into_the_template() {
        let q = TenantQuota {
            max_deployments: 3,
            max_total_disk_gb: 200,
            max_nodes: 5,
        };
        let b = parse_bundle(&render_tenant_bundle(&tenant_fixture(), &q, &test_layout()).unwrap());
        // 3 deployments × (5 nodes + 1 dashboards) × 2 headroom
        assert_eq!(hard(&b, "pods"), "36");
        // 3 × (5 × 1 CPU + 1 aux) = 18
        assert_eq!(hard(&b, "requests.cpu"), "18");
        // 3 × (5 × 2 CPU + 1 aux) = 33
        assert_eq!(hard(&b, "limits.cpu"), "33");
        // 3 × (5 × 3Gi + 1Gi aux) = 48Gi
        assert_eq!(hard(&b, "requests.memory"), "48Gi");
        // 3 × (5 × 3Gi + 3Gi aux) = 54Gi
        assert_eq!(hard(&b, "limits.memory"), "54Gi");
        assert_eq!(hard(&b, "requests.storage"), "200Gi");
        assert_eq!(hard(&b, "persistentvolumeclaims"), "30");
        assert_eq!(hard(&b, "count/opensearchclusters.opensearch.org"), "3");
    }

    /// …and to the sizing table, not to a second copy of its numbers. Derived
    /// here from `sizing()` itself, so adding a bigger preset moves the quota.
    #[test]
    fn tenant_quota_sizes_from_the_largest_preset() {
        let largest = sizing(PRESET_SIZES.last().unwrap());
        let q = default_quota();
        let expected_cpu = fmt_cpu(
            i64::from(q.max_deployments)
                * (i64::from(q.max_nodes) * cpu_millis(largest.cpu_req).unwrap()
                    + AUX_CPU_REQ_MILLIS),
        );
        assert_eq!(hard(&rendered(), "requests.cpu"), expected_cpu);
    }

    /// The whole-file guard: a template token nobody substituted renders an
    /// object that selects nothing — a NetworkPolicy that denies nothing while
    /// looking present. Rendering must fail loudly instead.
    #[test]
    fn tenant_bundle_leaves_no_unresolved_token() {
        let bundle =
            render_tenant_bundle(&tenant_fixture(), &default_quota(), &test_layout()).unwrap();
        assert_eq!(
            unresolved_token(&bundle),
            None,
            "unresolved token survived rendering:\n{bundle}"
        );
        // …and the guard is not vacuous: an unknown token is a hard refusal.
        assert!(unresolved_token("name: VELOX_NEW_THING").is_some());
        assert_eq!(unresolved_token("VELOX_* tokens are replaced"), None);
        assert_eq!(parse_bundle(&bundle).len(), 9, "4 templates → 9 objects");
    }

    /// The posture the whole card is for: an empty podSelector denying both
    /// directions, so anything not explicitly allowed dies.
    #[test]
    fn tenant_bundle_default_denies_ingress_and_egress() {
        let b = rendered();
        let deny = b
            .iter()
            .find(|d| d["kind"] == "NetworkPolicy" && d["metadata"]["name"] == "velox-default-deny")
            .expect("no default-deny NetworkPolicy in the bundle");
        assert_eq!(
            deny["spec"]["podSelector"],
            serde_json::json!({}),
            "a non-empty podSelector would leave unmatched pods wide open"
        );
        let types = deny["spec"]["policyTypes"].as_array().unwrap();
        assert!(types.contains(&serde_json::json!("Ingress")));
        assert!(
            types.contains(&serde_json::json!("Egress")),
            "ingress-only default-deny still lets a tenant dial another tenant"
        );
    }

    /// Every hole is punched at a namespace this install actually configured —
    /// and at no other tenant. The peers come from the layout, so a template
    /// that hardcoded `veloxsearch-test` would fail here.
    #[test]
    fn tenant_bundle_peers_are_configured_namespaces_and_never_another_tenant() {
        let b = rendered();
        let layout = test_layout();
        let mut peers: Vec<String> = Vec::new();
        fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
            match v {
                serde_json::Value::Object(m) => {
                    for (k, val) in m {
                        if k == "namespaceSelector" {
                            if let Some(n) =
                                val["matchLabels"]["kubernetes.io/metadata.name"].as_str()
                            {
                                out.push(n.to_string());
                            }
                        }
                        walk(val, out);
                    }
                }
                serde_json::Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
                _ => {}
            }
        }
        for doc in &b {
            walk(doc, &mut peers);
        }
        peers.sort();
        peers.dedup();
        // ADR-044's five flows, minus the two that are intra-namespace pod
        // selectors: DNS to kube-system plus the four configured namespaces.
        let mut expected = vec![
            "kube-system".to_string(),
            layout.agents.clone(),
            layout.control_plane.clone(),
            layout.ingress.clone(),
            layout.minio.clone(),
        ];
        expected.sort();
        assert_eq!(
            peers, expected,
            "the allowed peer set drifted from ADR-044's five flows"
        );
        assert!(
            !peers
                .iter()
                .any(|p| p.starts_with(crate::tenants::NAMESPACE_PREFIX)),
            "a tenant namespace is named as a peer: {peers:?}"
        );
    }

    /// Ownership labels are the same vocabulary `scope.rs` filters by — one
    /// selector for offboarding and audit. The pre-#80 `veloxsearch.io/` domain
    /// must not survive anywhere: a sweep by the wrong domain finds nothing.
    #[test]
    fn tenant_objects_carry_the_scope_owner_labels() {
        let t = tenant_fixture();
        let bundle = render_tenant_bundle(&t, &default_quota(), &test_layout()).unwrap();
        assert!(
            !bundle.contains("veloxsearch.io/"),
            "the ADR-044 erratum label domain is still in the templates"
        );
        for doc in parse_bundle(&bundle) {
            let labels = &doc["metadata"]["labels"];
            assert_eq!(
                labels[crate::scope::LABEL_MANAGED_BY],
                crate::scope::MANAGED_BY,
                "{} is not selectable by the managed-by sweep",
                doc["kind"]
            );
            assert_eq!(
                labels[crate::scope::LABEL_TENANT],
                t.id,
                "{} carries the wrong owner (must be tenants.id, not the slug)",
                doc["kind"]
            );
        }
    }

    /// Nothing may land outside the tenant's namespace — least of all a
    /// default-deny NetworkPolicy.
    #[test]
    fn tenant_objects_land_only_in_the_tenant_namespace() {
        let t = tenant_fixture();
        for doc in rendered() {
            if doc["kind"] == "Namespace" {
                assert_eq!(doc["metadata"]["name"], t.namespace);
            } else {
                assert_eq!(
                    doc["metadata"]["namespace"], t.namespace,
                    "{} escaped the tenant namespace",
                    doc["kind"]
                );
            }
        }
    }

    /// A `tenants` row that does not match the ADR-041 mapping is a refusal,
    /// not a manifest: applying a default-deny NetworkPolicy to `kube-system`
    /// would take the cluster down.
    #[test]
    fn provisioning_refuses_rows_that_could_target_the_wrong_namespace() {
        let cases = [
            (
                TenantIdentity {
                    namespace: "kube-system".into(),
                    ..tenant_fixture()
                },
                "namespace that is not the slug mapping",
            ),
            (
                TenantIdentity {
                    id: "  ".into(),
                    ..tenant_fixture()
                },
                "blank tenant id",
            ),
            (
                TenantIdentity {
                    slug: "Acme Corp".into(),
                    ..tenant_fixture()
                },
                "slug that is not a DNS label",
            ),
        ];
        for (t, why) in cases {
            assert!(
                render_tenant_bundle(&t, &default_quota(), &test_layout()).is_err(),
                "must refuse: {why}"
            );
        }
        // A zero quota is legal (a suspended tenant); a negative one is a bug.
        assert!(render_quota_hard(&TenantQuota {
            max_deployments: 0,
            max_total_disk_gb: 0,
            max_nodes: 0
        })
        .is_ok());
        assert!(render_quota_hard(&TenantQuota {
            max_deployments: -1,
            ..default_quota()
        })
        .is_err());
    }

    /// The quantity helpers, because a mis-parse becomes a quota that rejects
    /// every pod in the namespace rather than a visible error.
    #[test]
    fn quota_quantities_parse_and_format_exactly() {
        assert_eq!(cpu_millis("1").unwrap(), 1000);
        assert_eq!(cpu_millis("500m").unwrap(), 500);
        assert_eq!(cpu_millis(" 2 ").unwrap(), 2000);
        assert!(cpu_millis("plenty").is_err());
        assert!(cpu_millis("-1").is_err());
        assert_eq!(mem_mib("3Gi").unwrap(), 3072);
        assert_eq!(mem_mib("512Mi").unwrap(), 512);
        assert!(
            mem_mib("3G").is_err(),
            "SI vs binary must not be guessed at"
        );
        assert_eq!(fmt_cpu(4000), "4");
        assert_eq!(fmt_cpu(4500), "4500m");
        assert_eq!(fmt_mem(10240), "10Gi");
        assert_eq!(fmt_mem(512), "512Mi");
    }

    /// Every allowed flow, port by port. The peer test above proves *which*
    /// namespaces may talk; this proves *what* they may reach — a policy that
    /// named the right namespace on the wrong port is the same broken flow as
    /// one that named the wrong namespace, and it looks equally healthy in
    /// `kubectl get netpol`. Flow (4) in particular is why `agents::AGENT_NS`
    /// is `pub(crate)`: agents ship to `{deployment}.{ns}.svc:9200`, so if this
    /// hole closes, ingest stops with no error anywhere in this repo.
    #[test]
    fn tenant_bundle_opens_exactly_the_adr044_ports_per_peer() {
        let b = rendered();
        let layout = test_layout();
        // (policy name, peer namespace, ports it may reach). Spelled out as a
        // literal tuple type rather than hidden behind an alias: the shape IS
        // the assertion, and a reader checking ADR-044 against this table
        // should not have to jump to a type definition to see it.
        #[allow(clippy::type_complexity)]
        let expected: [(&str, &str, &[(&str, i64)]); 4] = [
            (
                "velox-allow-from-control-plane",
                &layout.control_plane,
                &[("TCP", 9200), ("TCP", 5601)],
            ),
            (
                "velox-allow-from-ingress",
                &layout.ingress,
                &[("TCP", 5601), ("TCP", 9200)],
            ),
            ("velox-allow-from-agents", &layout.agents, &[("TCP", 9200)]),
            (
                "velox-allow-egress-dns-snapshots",
                &layout.minio,
                &[("TCP", 9000)],
            ),
        ];
        for (policy, peer, ports) in expected {
            let doc = b
                .iter()
                .find(|d| d["kind"] == "NetworkPolicy" && d["metadata"]["name"] == policy)
                .unwrap_or_else(|| panic!("{policy} is missing from the bundle"));
            let rules = doc["spec"]["ingress"]
                .as_array()
                .or_else(|| doc["spec"]["egress"].as_array())
                .unwrap_or_else(|| panic!("{policy} has neither ingress nor egress rules"));
            let rule = rules
                .iter()
                .find(|r| {
                    let peers = r["from"].as_array().or_else(|| r["to"].as_array());
                    peers.is_some_and(|ps| {
                        ps.iter().any(|p| {
                            p["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"]
                                == *peer
                        })
                    })
                })
                .unwrap_or_else(|| panic!("{policy} has no rule whose peer is '{peer}'"));
            let got: Vec<(String, i64)> = rule["ports"]
                .as_array()
                .unwrap_or_else(|| panic!("{policy} opens no ports toward '{peer}'"))
                .iter()
                .map(|p| {
                    (
                        p["protocol"].as_str().unwrap_or("").to_string(),
                        p["port"].as_i64().unwrap_or(-1),
                    )
                })
                .collect();
            let want: Vec<(String, i64)> = ports.iter().map(|(p, n)| (p.to_string(), *n)).collect();
            assert_eq!(got, want, "{policy} → '{peer}' opens the wrong ports");
        }
    }

    /// The layout the real provisioning path uses must read its peer names from
    /// the code that owns them, not from copies. `agents` is the one that bites:
    /// a second `"velox-agents"` literal here would keep compiling and keep
    /// passing every fixture-based test above while ingest silently dies the day
    /// `agents.rs` renames its namespace.
    #[test]
    fn live_layout_reads_peers_from_their_owners() {
        let live = NamespaceLayout::current();
        assert_eq!(live.agents, crate::agents::AGENT_NS);
        assert_eq!(live.control_plane, ns());
        // Env-configurable peers still have to be non-empty: an empty
        // `kubernetes.io/metadata.name` selects nothing, silently.
        assert!(!live.ingress.is_empty());
        assert!(!live.minio.is_empty());
        assert_eq!(
            env_ns("VELOX_NS_VAR_THAT_IS_UNSET_IN_TESTS", "fallback"),
            "fallback"
        );
    }

    fn ingress_access(tls_secret: &str) -> crate::access::AccessConfig {
        crate::access::AccessConfig {
            mode: "ingress".into(),
            base_domain: "example.com".into(),
            ingress_class: "traefik".into(),
            tls_secret: tls_secret.into(),
        }
    }

    // ── delete leaves nothing behind ───────────────────────────────────

    #[test]
    fn every_secret_the_app_creates_is_also_deleted() {
        // Regression: the ADR-045 Secrets were created by the auth flow and
        // never deleted with the deployment, orphaning an IdP bind password and
        // the securityconfig. Any new per-deployment Secret must appear here.
        let owned = owned_secret_names("prod");
        for expected in [
            admin_secret_name("prod"),
            dashboards_secret_name("prod"),
            securityconfig_secret_name("prod"),
            auth_state_secret_name("prod"),
        ] {
            assert!(
                owned.contains(&expected),
                "{expected} is not deleted with the deployment"
            );
        }
    }

    // ── version preservation (ADR-048 invariant 1) ─────────────────────

    #[test]
    fn a_save_preserves_the_version_the_deployment_already_runs() {
        // The regression this ADR exists for: `create_cluster` is also the save
        // path, and it used to write a literal "3.7.0". Editing the memory of a
        // 3.0.0 deployment therefore started an unrequested, unrevertable major
        // upgrade. Whatever the CR runs is what a save re-applies.
        let cr = serde_json::json!({
            "spec": {
                "general": { "version": "3.0.0" },
                "dashboards": { "version": "3.0.0" }
            }
        });
        assert_eq!(
            versions_of(Some(&cr)),
            ("3.0.0".to_string(), "3.0.0".to_string())
        );
    }

    #[test]
    fn a_new_deployment_gets_the_default_version() {
        let (nodes, dash) = versions_of(None);
        assert_eq!(nodes, crate::upgrade::DEFAULT_VERSION);
        assert_eq!(dash, crate::upgrade::DEFAULT_VERSION);
    }

    #[test]
    fn dashboards_follow_the_nodes_when_their_version_is_missing() {
        // An interrupted phase 2 leaves nodes pinned and dashboards unset —
        // that must not become "jump dashboards to the default".
        let cr = serde_json::json!({ "spec": { "general": { "version": "3.6.0" } } });
        assert_eq!(
            versions_of(Some(&cr)),
            ("3.6.0".to_string(), "3.6.0".to_string())
        );
    }

    #[test]
    fn a_blank_version_falls_back_to_the_default_not_to_an_empty_tag() {
        let cr = serde_json::json!({ "spec": { "general": { "version": "  " } } });
        let (nodes, dash) = versions_of(Some(&cr));
        assert_eq!(nodes, crate::upgrade::DEFAULT_VERSION);
        assert_eq!(dash, crate::upgrade::DEFAULT_VERSION);
    }

    // ── auth provider CR wiring (ADR-045) ──────────────────────────────

    fn oidc_spec() -> AuthProviderSpec {
        AuthProviderSpec {
            provider: AuthProvider::Oidc(crate::auth_provider::OidcConfig {
                connect_url: "https://kc.corp/realms/v/.well-known/openid-configuration".into(),
                client_id: "veloxsearch".into(),
                client_secret: "topsecret".into(),
                ..Default::default()
            }),
            role_mappings: vec![],
        }
    }

    #[test]
    fn a_private_idp_ca_reaches_the_dashboards_container_as_a_file() {
        // Regression (MR4, #56): `pemtrustedcas_content` only ever reached the
        // securityconfig, which covers the OpenSearch nodes. The Dashboards
        // security plugin fetches the discovery document over its own Node TLS
        // stack and died at boot with UNABLE_TO_VERIFY_LEAF_SIGNATURE, so every
        // OIDC deployment behind a corporate CA was unbootable.
        let mut spec = oidc_spec();
        if let AuthProvider::Oidc(c) = &mut spec.provider {
            c.pemtrustedcas_content = "-----BEGIN CERTIFICATE-----\nxx\n".into();
        }
        let m = auth_cr_patch("prod", &spec, Some("https://prod.example.com"));
        let vol = &m["spec"]["dashboards"]["additionalVolumes"][0];
        assert_eq!(vol["secret"]["secretName"], "prod-auth");
        assert_eq!(vol["path"], crate::auth_provider::IDP_CA_DIR);
        assert_eq!(
            vol["secret"]["items"][0]["key"],
            crate::auth_provider::IDP_CA_KEY
        );
        // …and the plugin has to be told where it landed.
        assert_eq!(
            m["spec"]["dashboards"]["additionalConfig"]["opensearch_security.openid.root_ca"],
            crate::auth_provider::idp_ca_path()
        );

        // No CA configured → no volume, no key: the default trust store is
        // right for a public IdP and an empty mount would be noise.
        let plain = auth_cr_patch("prod", &oidc_spec(), Some("https://prod.example.com"));
        assert!(plain["spec"]["dashboards"]["additionalVolumes"].is_null());
        assert!(plain["spec"]["dashboards"]["additionalConfig"]
            ["opensearch_security.openid.root_ca"]
            .is_null());
    }

    #[test]
    fn auth_patch_wires_both_artifacts_and_keeps_the_secret_out_of_the_configmap() {
        let m = auth_cr_patch("prod", &oidc_spec(), Some("https://prod.example.com"));
        assert_eq!(m["metadata"]["labels"][LABEL_AUTH_KIND], "oidc");
        assert_eq!(
            m["spec"]["security"]["config"]["securityConfigSecret"]["name"],
            "prod-securityconfig"
        );
        assert_eq!(
            m["spec"]["security"]["config"]["adminCredentialsSecret"]["name"],
            "prod-admin-credentials"
        );
        // Dashboards side: config keys + the account whose hash we wrote.
        let d = &m["spec"]["dashboards"];
        assert_eq!(
            d["opensearchCredentialsSecret"]["name"],
            "prod-dashboards-credentials"
        );
        assert_eq!(
            d["additionalConfig"]["opensearch_security.openid.base_redirect_url"],
            "https://prod.example.com"
        );
        // The credential arrives as an env var sourced from a Secret; the
        // additionalConfig map becomes a ConfigMap and must stay clean.
        assert_eq!(d["env"][0]["name"], crate::auth_provider::OIDC_SECRET_ENV);
        assert_eq!(
            d["env"][0]["valueFrom"]["secretKeyRef"]["name"],
            "prod-auth"
        );
        assert!(
            !serde_json::to_string(&d["additionalConfig"])
                .unwrap()
                .contains("topsecret"),
            "client secret leaked into the ConfigMap-bound config"
        );
    }

    #[test]
    fn reverting_to_internal_prunes_every_auth_field() {
        // Server-side apply removes what this manager previously owned, so the
        // revert manifest must carry NO spec at all.
        let m = auth_cr_patch("prod", &AuthProviderSpec::default(), None);
        assert_eq!(m["metadata"]["labels"][LABEL_AUTH_KIND], "internal");
        assert!(
            m.get("spec").is_none(),
            "a leftover spec field would keep the securityconfig bound"
        );
    }

    #[test]
    fn ldap_patch_carries_no_dashboards_config_or_env() {
        let spec = AuthProviderSpec {
            provider: AuthProvider::Ldap(crate::auth_provider::LdapConfig {
                hosts: vec!["dc1.corp.local:636".into()],
                userbase: "OU=Users,DC=corp,DC=local".into(),
                usersearch: "(sAMAccountName={0})".into(),
                ..Default::default()
            }),
            role_mappings: vec![],
        };
        let d = &auth_cr_patch("prod", &spec, None)["spec"]["dashboards"];
        assert!(d.get("additionalConfig").is_none());
        assert!(d.get("env").is_none());
        // …but the service account is still ours, because our securityconfig
        // replaced the operator's internal_users.yml.
        assert_eq!(
            d["opensearchCredentialsSecret"]["name"],
            "prod-dashboards-credentials"
        );
    }

    #[test]
    fn bcrypt_hashes_use_the_variant_the_security_plugin_accepts() {
        let h = bcrypt_2y("s3cret").unwrap();
        assert!(h.starts_with("$2y$"), "{h}");
        assert!(bcrypt::verify("s3cret", &h.replacen("$2y$", "$2b$", 1)).unwrap());
    }

    /// The deployment the ingress tests render for.
    fn test_dep() -> Deployment {
        Deployment::for_test("prod", "veloxsearch-test", None)
    }

    #[test]
    fn the_allow_list_defaults_to_open_and_validates_what_it_accepts() {
        // Default is OPEN: no list means no middleware annotation, so a
        // customer opts IN to restriction and can never be locked out by a
        // default they did not choose.
        let m =
            dashboards_ingress_manifest(&ingress_access(""), &test_dep(), "prod.example.com", &[]);
        assert!(m["metadata"]["annotations"].as_object().unwrap().is_empty());

        let m = dashboards_ingress_manifest(
            &ingress_access(""),
            &test_dep(),
            "prod.example.com",
            &["203.0.113.0/24".to_string()],
        );
        assert!(
            m["metadata"]["annotations"]["traefik.ingress.kubernetes.io/router.middlewares"]
                .as_str()
                .unwrap()
                .contains("prod-ipallow")
        );

        // A typo in a security control must fail when it is saved, not later.
        for good in ["203.0.113.0/24", "198.51.100.7", "2001:db8::/32", "::1"] {
            validate_cidr(good).unwrap_or_else(|e| panic!("{good} rejected: {e}"));
        }
        for bad in [
            "",
            "not-an-ip",
            "203.0.113.0/33",
            "203.0.113.0/x",
            "10.0.0.0/999",
        ] {
            assert!(validate_cidr(bad).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn the_dashboards_route_keeps_its_original_host() {
        // Renaming it would invalidate every SSO redirect URI registered at the
        // customer's IdP (ADR-045). The explicit `-dashboard` name is an ALIAS.
        let m =
            dashboards_ingress_manifest(&ingress_access(""), &test_dep(), "prod.example.com", &[]);
        let hosts: Vec<&str> = m["spec"]["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["host"].as_str().unwrap())
            .collect();
        assert!(
            hosts.contains(&"prod.example.com"),
            "the SSO host was dropped: {hosts:?}"
        );
    }

    /// ADR-072 amendment 4: the Mesh route is the agent face only, on TLS
    /// only, in the Mesh's namespace, and says whose it is.
    #[test]
    fn the_mesh_route_is_the_agent_face_over_tls_only() {
        let m = mesh_ingress_manifest(
            &ingress_access("wild-tls"),
            &test_dep(),
            "prod-mesh.example.com",
            ("velox-mesh", "veloxsearch-system", 4320),
        );
        assert_eq!(m["metadata"]["name"], "prod-mesh");
        assert_eq!(m["metadata"]["namespace"], "veloxsearch-system");
        assert_eq!(
            m["metadata"]["annotations"][MESH_ROUTE_FOR],
            mesh_route_owner(&test_dep())
        );
        assert_eq!(
            m["metadata"]["annotations"]["traefik.ingress.kubernetes.io/router.entrypoints"],
            "websecure"
        );
        let rule = &m["spec"]["rules"][0];
        assert_eq!(rule["host"], "prod-mesh.example.com");
        let paths: Vec<&str> = rule["http"]["paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            ["/v1", "/healthz"],
            "the console face must never be routed"
        );
        assert_eq!(
            rule["http"]["paths"][0]["backend"]["service"]["port"]["number"],
            4320
        );
        assert_eq!(m["spec"]["tls"][0]["secretName"], "wild-tls");
        let bare = mesh_ingress_manifest(
            &ingress_access(""),
            &test_dep(),
            "h",
            ("velox-mesh", "veloxsearch-system", 4320),
        );
        assert!(bare["spec"]["tls"].is_null());
    }

    #[test]
    fn the_traefik_route_names_the_transport_and_the_allow_list() {
        // The plain-Ingress annotation path answers 502 on Traefik 3.7.4 — the
        // transport is never applied and the default one rejects the operator's
        // CA. This shape was measured working on the live cluster.
        let m = opensearch_route_manifest(
            &ingress_access("wild-tls"),
            &test_dep(),
            "prod-opensearch.example.com",
            &[],
        );
        let svc = &m["spec"]["routes"][0]["services"][0];
        assert_eq!(svc["scheme"], "https");
        assert_eq!(svc["serversTransport"], "prod-opensearch");
        assert_eq!(svc["port"], 9200);
        assert_eq!(m["spec"]["tls"]["secretName"], "wild-tls");
        assert!(
            m["spec"]["routes"][0]["middlewares"].is_null(),
            "no list = no middleware"
        );

        let m = opensearch_route_manifest(
            &ingress_access("wild-tls"),
            &test_dep(),
            "prod-opensearch.example.com",
            &["203.0.113.0/24".to_string()],
        );
        assert_eq!(
            m["spec"]["routes"][0]["middlewares"][0]["name"],
            "prod-ipallow"
        );
    }

    #[test]
    fn the_opensearch_route_talks_https_to_its_backend() {
        // The API serves HTTPS with the operator's internal CA. Without telling
        // the controller both facts the route fails its handshake.
        let m = opensearch_ingress_manifest(
            &ingress_access(""),
            &test_dep(),
            "prod-opensearch.example.com",
            &[],
        );
        let a = &m["metadata"]["annotations"];
        assert_eq!(
            a["traefik.ingress.kubernetes.io/service.serversscheme"],
            "https"
        );
        assert_eq!(a["nginx.ingress.kubernetes.io/backend-protocol"], "HTTPS");
        let b = &m["spec"]["rules"][0]["http"]["paths"][0]["backend"]["service"];
        assert_eq!(b["name"], "prod");
        assert_eq!(b["port"]["number"], 9200);
    }

    #[test]
    fn ingress_manifest_without_tls_secret_is_unchanged() {
        // Regression guarantee (issue #54): no tls_secret ⇒ the rendered spec
        // is exactly the historical one — no `tls` key at all.
        let m =
            dashboards_ingress_manifest(&ingress_access(""), &test_dep(), "prod.example.com", &[]);
        assert_eq!(m["metadata"]["name"], "prod-dashboards");
        assert_eq!(m["spec"]["ingressClassName"], "traefik");
        assert_eq!(m["spec"]["rules"][0]["host"], "prod.example.com");
        assert_eq!(
            m["spec"]["rules"][0]["http"]["paths"][0]["backend"]["service"]["name"],
            "prod-dashboards"
        );
        assert!(
            m["spec"].get("tls").is_none(),
            "default path must not grow a tls block"
        );
    }

    #[test]
    fn ingress_manifest_with_tls_secret_terminates_tls() {
        let m = dashboards_ingress_manifest(
            &ingress_access("client-wildcard-tls"),
            &test_dep(),
            "prod.example.com",
            &[],
        );
        assert_eq!(m["spec"]["tls"][0]["secretName"], "client-wildcard-tls");
        assert_eq!(m["spec"]["tls"][0]["hosts"][0], "prod.example.com");
        // The plain-HTTP rule is untouched — the controller redirects/serves.
        assert_eq!(m["spec"]["rules"][0]["host"], "prod.example.com");
    }

    #[test]
    fn ingress_manifest_trims_whitespace_only_tls_secret() {
        let m = dashboards_ingress_manifest(
            &ingress_access("   "),
            &test_dep(),
            "prod.example.com",
            &[],
        );
        assert!(m["spec"].get("tls").is_none());
    }

    #[test]
    fn validate_tls_pem_checks_markers() {
        let cert = "-----BEGIN CERTIFICATE-----\nMIIB…\n-----END CERTIFICATE-----";
        let key = "-----BEGIN PRIVATE KEY-----\nMIIE…\n-----END PRIVATE KEY-----";
        let rsa_key = "-----BEGIN RSA PRIVATE KEY-----\nMIIE…\n-----END RSA PRIVATE KEY-----";
        assert!(validate_tls_pem(cert, key).is_ok());
        assert!(validate_tls_pem(cert, rsa_key).is_ok(), "PKCS#1 keys count");
        assert!(
            validate_tls_pem(key, cert).is_err(),
            "swapped paste rejected"
        );
        assert!(validate_tls_pem(cert, "not a key").is_err());
        assert!(validate_tls_pem("", key).is_err());
    }

    #[test]
    fn parse_mem_handles_units() {
        assert_eq!(parse_mem_mib("4Gi"), Some(4096));
        assert_eq!(parse_mem_mib("512Mi"), Some(512));
        assert_eq!(parse_mem_mib("3Gi"), Some(3072));
        assert_eq!(parse_mem_mib("1G"), Some(953)); // 1e9 bytes ≈ 953 MiB
        assert_eq!(parse_mem_mib("nonsense"), None);
        assert_eq!(parse_mem_mib("0Gi"), None);
    }

    #[test]
    fn generated_admin_password_is_strong_safe_and_unique() {
        let pw = gen_admin_password().expect("CSPRNG available in test env");
        assert_eq!(pw.chars().count(), 24, "fixed 24-char length");
        // Only shell/JSON/URL/Fluent-Bit-safe chars: alnum + RFC-3986 unreserved.
        assert!(
            pw.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~')),
            "unsafe char in password: {pw}"
        );
        // Satisfies OpenSearch's strict regex: all four classes present.
        assert!(
            pw.chars().any(|c| c.is_ascii_uppercase()),
            "needs uppercase: {pw}"
        );
        assert!(
            pw.chars().any(|c| c.is_ascii_lowercase()),
            "needs lowercase: {pw}"
        );
        assert!(pw.chars().any(|c| c.is_ascii_digit()), "needs digit: {pw}");
        assert!(
            pw.chars().any(|c| matches!(c, '-' | '.' | '_' | '~')),
            "needs a special: {pw}"
        );
        // Two CSPRNG draws differ — no fixed/default value is ever returned.
        let pw2 = gen_admin_password().expect("CSPRNG available in test env");
        assert_ne!(pw, pw2, "two draws must differ (random)");
    }

    #[test]
    fn generated_password_never_starts_with_a_dash() {
        // Regression (MR4, #56): a password beginning with '-' reads as a flag
        // to anything that passes it as argv. The OpenSearch Dashboards
        // entrypoint turns OPENSEARCH_PASSWORD into `--opensearch.password
        // <value>`, so the container died at boot with
        // `Extra serve options "--opensearch.password" must have a value`.
        // A single draw would miss this ~98.5% of the time.
        for _ in 0..2000 {
            let pw = gen_admin_password().expect("CSPRNG available in test env");
            assert!(
                pw.starts_with(|c: char| c.is_ascii_alphanumeric()),
                "password must start with an alphanumeric, got {pw}"
            );
        }
    }

    #[test]
    fn disk_resize_rules() {
        // Same size → always fine (no-op save), regardless of SC capability.
        assert!(disk_resize_check("20Gi", "20Gi", Some(false)).is_ok());
        // Shrink → always refused.
        assert!(disk_resize_check("20Gi", "10Gi", Some(true)).is_err());
        assert!(disk_resize_check("20Gi", "5Gi", None).is_err());
        // Grow with an expandable class → allowed.
        assert!(disk_resize_check("10Gi", "20Gi", Some(true)).is_ok());
        // Grow when the class can't expand → refused (would silently no-op).
        assert!(disk_resize_check("10Gi", "20Gi", Some(false)).is_err());
        // Grow with unknown SC capability → permissive (don't block legit resize).
        assert!(disk_resize_check("10Gi", "20Gi", None).is_ok());
        // Unparseable current size → don't block (leave it to the apiserver).
        assert!(disk_resize_check("weird", "10Gi", Some(false)).is_ok());
    }

    /// #67: the namespace resolution must prefer the real in-cluster signals
    /// (downward-API env, then the SA-mounted file) and, when neither is
    /// present (off-cluster), fall back to the inert dev namespace — NEVER to
    /// `veloxsearch-test`, which holds live customer data.
    #[test]
    fn ns_resolution_falls_back_inert_never_prod() {
        // Downward-API env wins.
        assert_eq!(
            resolve_ns(Some("veloxsearch-test".into()), None).unwrap(),
            "veloxsearch-test"
        );
        // In-cluster SA file when no env — trimmed of the trailing newline.
        assert_eq!(
            resolve_ns(None, Some("veloxsearch-system\n".into())).unwrap(),
            "veloxsearch-system"
        );
        // Env beats the SA file when both are present.
        assert_eq!(resolve_ns(Some("a".into()), Some("b".into())).unwrap(), "a");
        // A blank/whitespace signal is ignored → fallback (not a blank ns()).
        assert_eq!(
            resolve_ns(Some("   ".into()), None).unwrap_err(),
            DEV_FALLBACK_NS
        );
        // Off-cluster, nothing set: the inert dev fallback, and explicitly NOT
        // a real production namespace — this is the whole point of #67.
        let fb = resolve_ns(None, None).unwrap_err();
        assert_eq!(fb, DEV_FALLBACK_NS);
        assert_ne!(
            fb, "veloxsearch-test",
            "off-cluster must never default to prod (#67)"
        );
    }

    /// #52: node scaling up/down is supported; scaling to zero is refused with
    /// a message that names the supported alternative (delete).
    #[test]
    fn node_scale_rules() {
        assert!(node_scale_check(1).is_ok());
        assert!(node_scale_check(3).is_ok());
        assert!(node_scale_check(5).is_ok());
        let err = node_scale_check(0).unwrap_err().to_string();
        assert!(err.contains("0 nodes"), "names the refused value: {err}");
        assert!(err.contains("delete"), "points at the supported op: {err}");
    }

    /// #161: a scale-down drains only when the smart scaler is on, and the
    /// CRD default cannot switch it on for us (it lives inside `confMgmt`,
    /// which nothing defaults). Every apply carries it: a create, and a save
    /// of an existing CR written before this field existed — the save that
    /// lowers the replicas is the same apply that turns draining on.
    #[test]
    fn every_apply_turns_on_the_smart_scaler() {
        let old_cr = serde_json::json!({ "spec": {
            "general": { "version": "3.0.0" },
            "dashboards": { "version": "3.0.0", "replicas": 1 },
            "nodePools": [{ "component": "nodes", "replicas": 4 }]
        }});
        assert!(old_cr.pointer("/spec/confMgmt").is_none());
        // A create, and the 4 → 3 save of the CR above.
        for existing in [None, Some(&old_cr)] {
            let (nodes, dash) = versions_of(existing);
            let general = serde_json::json!({ "serviceName": "prod", "version": nodes });
            let dash_replicas = existing.map_or(0, dashboards_replicas_of);
            let spec = cluster_spec(
                "prod",
                general,
                dashboards_spec(&dash, dash_replicas, ("200m", "500m"), ("512Mi", "1Gi")),
                legacy_pools(3, "10Gi", "2Gi", "500m", "1"),
            );
            assert_eq!(spec["confMgmt"]["smartScaler"], true, "{spec}");
            // drainDataNodes is the rolling-restart switch, not this one.
            assert!(spec["general"].get("drainDataNodes").is_none(), "{spec}");
            assert_eq!(spec["nodePools"][0]["replicas"], 3);
        }
    }

    /// #52: memory can move up AND down, but a garbage quantity or a value the
    /// operator-derived heap makes unrunnable is refused before the apply.
    /// Bounds reconciled with #55/ADR-035: the operator computes heap = mem/2
    /// with no floor/cap of its own, so the floor moved 512Mi → 1Gi (heap ≥
    /// 512Mi) and a 62Gi ceiling appeared (heap ≤ 31g compressed-oops).
    #[test]
    fn memory_rules() {
        assert!(memory_check("1Gi").is_ok()); // exactly the floor (heap 512Mi)
        assert!(memory_check("4Gi").is_ok());
        assert!(memory_check("2Gi").is_ok()); // scale-down target stays legal
        assert!(memory_check("62Gi").is_ok()); // exactly the ceiling (heap 31g)
        let floor = memory_check("512Mi").unwrap_err().to_string();
        assert!(floor.contains("1Gi"), "names the floor: {floor}");
        assert!(floor.contains("heap"), "explains the operator why: {floor}");
        let ceil = memory_check("100Gi").unwrap_err().to_string();
        assert!(ceil.contains("62Gi"), "names the ceiling: {ceil}");
        // "4GB" is not a Kubernetes quantity — refuse instead of a broken apply.
        let bad = memory_check("4GB").unwrap_err().to_string();
        assert!(
            bad.contains("4GB") && bad.contains("4Gi"),
            "shows the fix: {bad}"
        );
        assert!(memory_check("lots").is_err());
    }

    /// #52: a disk override must be a valid quantity (the shrink/grow rules on
    /// top of it are `disk_resize_rules` above).
    #[test]
    fn disk_quantity_rules() {
        assert!(quantity_check("disk", "20Gi").is_ok());
        assert!(quantity_check("disk", "500Mi").is_ok());
        let err = quantity_check("disk", "20GB").unwrap_err().to_string();
        assert!(
            err.contains("disk") && err.contains("20GB"),
            "names field+value: {err}"
        );
    }

    /// #52: the admin-password rule `reset_admin_password` enforces.
    #[test]
    fn password_rules() {
        assert!(password_check("LongEnough1_").is_ok());
        assert!(password_check("short").is_err());
        // Whitespace padding does not smuggle a short password through.
        assert!(password_check("   abc   ").is_err());
    }

    #[test]
    fn heap_mirrors_the_operator_rule() {
        // ADR-035: our display heap must equal what the operator computes —
        // CalculateJvmHeapSizeSettings = memory request / 2 in MiB, default
        // 512 MiB when the request is missing/unparseable (verified in the
        // vendored operator, image v3.0.0 / chart 3.0.14).
        assert_eq!(heap_mib("4Gi"), 2048);
        assert_eq!(heap_mib("3Gi"), 1536);
        assert_eq!(heap_mib("2Gi"), 1024);
        assert_eq!(heap_mib("1Gi"), 512);
        assert_eq!(heap_mib(""), 512, "operator default when unset");
        assert_eq!(
            heap_mib("nonsense"),
            512,
            "operator default when unparseable"
        );
    }

    /// A CR as the API server returns it after a save: one pool, Dashboards
    /// running, optionally already carrying a restart stamp.
    fn cr_restart(stamp: Option<&str>) -> serde_json::Value {
        let mut cr = serde_json::json!({ "spec": {
            "nodePools": legacy_pools(3, "30Gi", "4Gi", "500m", "2"),
            "dashboards": dashboards_spec("2.19.1", 1, ("200m", "500m"), ("512Mi", "1Gi")),
        }});
        if let Some(s) = stamp {
            cr["spec"]["nodePools"][0]["annotations"] =
                serde_json::json!({ RESTART_ANNOTATION: s });
            cr["spec"]["dashboards"]["annotations"] = serde_json::json!({ RESTART_ANNOTATION: s });
        }
        cr
    }

    #[test]
    fn restart_stamps_every_pool_and_dashboards_and_nothing_else() {
        let cr = cr_restart(None);
        let p = restart_patch(&cr, "42", "2026-11-30T12:00:00Z").unwrap();
        // Compare-and-swap: the write is refused if anything moved since the read.
        assert_eq!(p["metadata"]["resourceVersion"], "42");
        let pools = p["spec"]["nodePools"].as_array().unwrap();
        assert_eq!(pools.len(), 1);
        assert_eq!(
            pools[0]["annotations"][RESTART_ANNOTATION],
            "2026-11-30T12:00:00Z"
        );
        // The pool is copied whole (nodePools is atomic): sizing, disk and
        // roles go back exactly as read, or the merge patch would resize it.
        let mut without = pools[0].clone();
        without.as_object_mut().unwrap().remove("annotations");
        assert_eq!(without, cr["spec"]["nodePools"][0]);
        assert_eq!(
            p["spec"]["dashboards"]["annotations"][RESTART_ANNOTATION],
            "2026-11-30T12:00:00Z"
        );
        // Dashboards is merged, not replaced: only the annotation is sent.
        assert_eq!(p["spec"]["dashboards"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn a_second_restart_replaces_the_stamp_and_keeps_other_pool_annotations() {
        let mut cr = cr_restart(Some("2026-11-01T00:00:00Z"));
        cr["spec"]["nodePools"][0]["annotations"]["example.com/keep"] = "yes".into();
        let p = restart_patch(&cr, "7", "2026-11-30T12:00:00Z").unwrap();
        let ann = &p["spec"]["nodePools"][0]["annotations"];
        assert_eq!(ann[RESTART_ANNOTATION], "2026-11-30T12:00:00Z");
        assert_eq!(ann["example.com/keep"], "yes");
    }

    #[test]
    fn a_restart_moments_after_another_waits() {
        use k8s_openapi::chrono::{TimeZone, Utc};
        let cr = cr_restart(Some("2026-11-30T12:00:00Z"));
        let at = |s| Utc.with_ymd_and_hms(2026, 11, 30, 12, 0, s).unwrap();
        // A double click: refused, with how long to wait.
        assert_eq!(
            restart_wait_secs(&cr, at(5)),
            Some(RESTART_DEBOUNCE_SECS - 5)
        );
        // Past the window: allowed.
        let later = Utc.with_ymd_and_hms(2026, 11, 30, 12, 2, 0).unwrap();
        assert_eq!(restart_wait_secs(&cr, later), None);
        // Never restarted, or a stamp someone mangled: never blocks.
        assert_eq!(restart_wait_secs(&cr_restart(None), at(5)), None);
        assert_eq!(
            restart_wait_secs(&cr_restart(Some("yesterday")), at(5)),
            None
        );
    }

    #[test]
    fn restart_refuses_a_cr_without_node_pools() {
        assert!(restart_patch(&serde_json::json!({ "spec": {} }), "1", "t").is_err());
        assert!(restart_patch(
            &serde_json::json!({ "spec": { "nodePools": [] } }),
            "1",
            "t"
        )
        .is_err());
    }

    #[test]
    fn a_save_carries_the_restart_stamp_so_it_does_not_restart_again() {
        // What create_cluster would apply on a save, before carrying.
        let fresh = || {
            cluster_spec(
                "c",
                serde_json::json!({ "version": "2.19.1" }),
                dashboards_spec("2.19.1", 1, ("200m", "500m"), ("512Mi", "1Gi")),
                legacy_pools(3, "30Gi", "4Gi", "500m", "2"),
            )
        };
        let mut spec = fresh();
        carry_restart_stamps(&mut spec, Some(&cr_restart(Some("2026-11-30T12:00:00Z"))));
        assert_eq!(
            spec["nodePools"][0]["annotations"][RESTART_ANNOTATION],
            "2026-11-30T12:00:00Z"
        );
        assert_eq!(
            spec["dashboards"]["annotations"][RESTART_ANNOTATION],
            "2026-11-30T12:00:00Z"
        );

        // Never restarted, or a create: the manifest is exactly what it was.
        let mut spec = fresh();
        carry_restart_stamps(&mut spec, Some(&cr_restart(None)));
        assert_eq!(spec, fresh());
        let mut spec = fresh();
        carry_restart_stamps(&mut spec, None);
        assert_eq!(spec, fresh());
    }

    #[test]
    fn node_pool_delegates_heap_to_the_operator() {
        // ADR-035: the CR must NOT carry a `jvm` field — its absence is what
        // makes the operator compute -Xms/-Xmx = half the memory request.
        let p = legacy_pools(3, "10Gi", "3Gi", "1", "2").remove(0);
        assert!(
            p.get("jvm").is_none(),
            "jvm must be omitted (operator-managed)"
        );
        // One memory number: request = limit (Guaranteed QoS), so the value
        // the operator halves is exactly the value the user set.
        let res = p.get("resources").expect("resources block");
        assert_eq!(
            res.pointer("/requests/memory"),
            Some(&serde_json::json!("3Gi"))
        );
        assert_eq!(
            res.pointer("/limits/memory"),
            Some(&serde_json::json!("3Gi"))
        );
        assert_eq!(res.pointer("/requests/cpu"), Some(&serde_json::json!("1")));
        assert_eq!(res.pointer("/limits/cpu"), Some(&serde_json::json!("2")));
        assert_eq!(p.get("replicas"), Some(&serde_json::json!(3)));
        assert_eq!(p.get("diskSize"), Some(&serde_json::json!("10Gi")));
        assert!(
            p.get("persistence").is_some(),
            "PVC persistence stays (ADR-031)"
        );
    }

    #[test]
    fn node_persistence_is_a_pvc_pinned_to_longhorn() {
        // ADR-031: node pools claim a PVC (RWO) instead of the old ephemeral
        // emptyDir. ADR-043: when the `longhorn` class exists, the claim is
        // pinned to it — never left to whatever the cluster's default happens
        // to be.
        let p = node_persistence(true);
        assert!(p.get("emptyDir").is_none(), "emptyDir must be gone");
        let pvc = p.get("pvc").expect("persistence.pvc block present");
        assert_eq!(
            pvc.get("accessModes").and_then(|m| m.as_array()),
            Some(&vec![serde_json::json!("ReadWriteOnce")]),
        );
        assert_eq!(
            pvc.get("storageClass"),
            Some(&serde_json::json!("longhorn")),
            "storageClass must be pinned to longhorn (ADR-043)"
        );
    }

    /// Flexible default storage (ADR-061, #88): when the `longhorn` class does
    /// NOT exist, the claim must ride the cluster's own default — naming a
    /// class that isn't there would hang the PVC in Pending forever.
    #[test]
    fn node_persistence_omits_the_pin_without_longhorn() {
        let p = node_persistence(false);
        let pvc = p.get("pvc").expect("persistence.pvc block present");
        assert_eq!(
            pvc.get("accessModes").and_then(|m| m.as_array()),
            Some(&vec![serde_json::json!("ReadWriteOnce")]),
            "the PVC claim itself stays"
        );
        assert!(
            pvc.get("storageClass").is_none(),
            "storageClass must be OMITTED so the PVC binds through the cluster's \
             default StorageClass (ADR-061), not pinned to a class that doesn't exist"
        );
    }

    #[test]
    fn presets_always_three_nodes() {
        for size in ["small", "medium", "large", "anything-else"] {
            assert_eq!(sizing(size).replicas, 3, "size {size} must be 3 nodes");
        }
    }

    #[test]
    fn preset_heap_tracks_memory() {
        // The displayed heap for each preset is half its (single) memory
        // number — exactly what the operator will derive from the request.
        assert_eq!(heap_short(sizing("small").mem), "1g"); // 2Gi/2
        assert_eq!(heap_short(sizing("medium").mem), "1536m"); // 3Gi/2
        assert_eq!(heap_short(sizing("large").mem), "1536m"); // 3Gi/2
                                                              // All presets stay inside the guarded memory range.
        for size in ["small", "medium", "large"] {
            assert!(memory_check(sizing(size).mem).is_ok(), "preset {size}");
        }
    }

    #[test]
    fn heap_short_matches_operator_value() {
        // Same MiB the operator computes, in a compact human unit.
        assert_eq!(heap_short("4Gi"), "2g");
        assert_eq!(heap_short("3Gi"), "1536m");
        assert_eq!(heap_short("2Gi"), "1g");
        assert_eq!(heap_short("1Gi"), "512m");
    }

    #[test]
    fn presets_mirror_sizing() {
        // Every preset profile reads its values straight from `sizing()`, so the
        // API can never drift from what `create_cluster` actually applies.
        let presets = sizing_presets();
        assert_eq!(presets.len(), 3);
        assert_eq!(
            presets.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["small", "medium", "large"],
        );
        for p in &presets {
            let s = sizing(&p.name);
            assert_eq!(p.nodes, 3, "every tier is 3 nodes (ADR-016)");
            assert_eq!(p.mem, s.mem);
            assert_eq!(p.disk, s.disk);
            assert_eq!(p.heap, heap_short(s.mem));
        }
        assert_eq!(presets[0].label, "Small");
    }

    #[test]
    fn custom_sizing_derives_heap_and_holds_invariants() {
        let c = custom_sizing(Some("8Gi"), Some("100Gi"));
        assert_eq!(c.name, "custom");
        assert_eq!(c.nodes, 3, "custom is still 3 nodes (ADR-016)");
        assert_eq!(c.mem, "8Gi");
        assert_eq!(c.disk, "100Gi");
        assert_eq!(c.heap, "4g", "heap is half the memory");

        // Blank/absent inputs fall back to the small preset so the profile is
        // always complete.
        let small = sizing("small");
        let d = custom_sizing(None, Some("  "));
        assert_eq!(d.mem, small.mem);
        assert_eq!(d.disk, small.disk);
        assert_eq!(d.heap, heap_short(small.mem));
    }

    // ── snapshot repository CR wiring (ADR-049) ────────────────────────

    fn snap_cfg() -> SnapshotConfig {
        SnapshotConfig {
            enabled: true,
            bucket: "velox-snap".into(),
            base_path: "prod".into(),
            endpoint: "http://minio.minio.svc:9000".into(),
            access_key: "AKIA".into(),
            secret_key: "s3cr3t".into(),
            ..SnapshotConfig::default()
        }
    }

    #[test]
    fn snapshot_patch_carries_repo_keystore_and_plugin() {
        let m = snapshot_cr_patch("prod", Some(&snap_cfg()));
        let g = &m["spec"]["general"];
        assert_eq!(
            g["snapshotRepositories"][0]["name"],
            crate::snapshot::REPO_NAME
        );
        assert_eq!(
            g["snapshotRepositories"][0]["settings"]["bucket"],
            "velox-snap"
        );
        assert_eq!(g["keystore"][0]["secret"]["name"], "prod-snapshot-s3");
        // repository-s3 is NOT bundled in the OpenSearch image (verified on
        // 3.7.0), so both the nodes and the bootstrap pod must declare it.
        assert_eq!(g["pluginsList"][0], crate::snapshot::S3_PLUGIN);
        assert_eq!(
            m["spec"]["bootstrap"]["pluginsList"][0],
            crate::snapshot::S3_PLUGIN
        );
        // No key material on the CR — it reaches the node through the keystore.
        let s = serde_json::to_string(&m).unwrap();
        assert!(
            !s.contains("AKIA") && !s.contains("s3cr3t"),
            "credentials on the CR: {s}"
        );
    }

    /// Disabling renders an empty spec: server-side apply then prunes exactly
    /// what this manager owned — repository, keystore and plugin list.
    #[test]
    fn snapshot_patch_when_disabled_prunes_the_slice() {
        for cfg in [
            None,
            Some(SnapshotConfig {
                enabled: false,
                ..snap_cfg()
            }),
        ] {
            let m = snapshot_cr_patch("prod", cfg.as_ref());
            assert!(
                m.get("spec").is_none(),
                "disabled patch must carry no spec: {m}"
            );
            assert_eq!(m["metadata"]["name"], "prod");
        }
    }

    /// ADR-049 invariant 2 — the regression that matters: `create_cluster()` is
    /// also the save path, and its full-manifest apply would wipe the snapshot
    /// configuration if the slice were part of it. It is not: the slice belongs
    /// to `veloxsearch-snapshot`, and a manager never prunes fields it does not
    /// own.
    #[test]
    fn the_create_manifest_does_not_own_the_snapshot_slice() {
        let general = serde_json::json!({
            "serviceName": "prod", "version": "3.7.0",
            "httpPort": 9200, "setVMMaxMapCount": true,
        });
        let s = serde_json::to_string(&general).unwrap();
        for field in ["snapshotRepositories", "keystore", "pluginsList"] {
            assert!(
                !s.contains(field),
                "the create manifest must not carry `{field}` — it would prune the \
                 snapshot slice on every save"
            );
        }
        assert_ne!(SNAPSHOT_FIELD_MANAGER, "veloxsearch");
        assert_ne!(SNAPSHOT_FIELD_MANAGER, AUTH_FIELD_MANAGER);
    }

    /// ADR-049 invariant 7: the ADR-045 leak was a Secret created on one path
    /// and forgotten on the other.
    #[test]
    fn the_snapshot_secret_dies_with_the_deployment() {
        assert!(owned_secret_names("prod").contains(&"prod-snapshot-s3".to_string()));
    }

    /// The configuration round-trips through the CR — there is no state Secret,
    /// so a wrong read here means the edit form silently loses fields.
    #[test]
    fn snapshot_config_round_trips_through_the_cr() {
        let cfg = crate::snapshot::with_defaults("prod", &snap_cfg());
        let cr = serde_json::json!({ "spec": snapshot_cr_patch("prod", Some(&cfg))["spec"] });
        let back = snapshot_config_from(&cr, None);
        assert!(back.enabled);
        assert_eq!(back.bucket, "velox-snap");
        assert_eq!(back.base_path, "prod");
        assert_eq!(back.endpoint, "http://minio.minio.svc:9000");
        assert!(back.path_style_access);
        // Credentials never come back in clear.
        assert_eq!(back.access_key, crate::snapshot::SECRET_KEPT);
        assert_eq!(back.secret_key, crate::snapshot::SECRET_KEPT);
        // No policy CR means the repository exists but nothing is scheduled.
        assert!(!back.policy.enabled);

        // A CR with no repository is the default, valid, unconfigured state.
        let empty = serde_json::json!({ "spec": { "general": { "version": "3.7.0" } } });
        assert!(!snapshot_config_from(&empty, None).enabled);
    }

    #[test]
    fn snapshot_policy_round_trips_through_its_cr() {
        let mut cfg = crate::snapshot::with_defaults("prod", &snap_cfg());
        cfg.policy.cron = "15 5 * * *".into();
        cfg.policy.max_age_days = 30;
        cfg.policy.max_count = 20;
        cfg.policy.min_count = 2;
        cfg.policy.indices = "logs-*".into();
        let policy = crate::snapshot::policy_cr("velox", "prod", &cfg);
        let back = policy_config_from(Some(&policy));
        assert!(back.enabled);
        assert_eq!(back.cron, "15 5 * * *");
        assert_eq!(back.max_age_days, 30);
        assert_eq!(back.max_count, 20);
        assert_eq!(back.min_count, 2);
        assert_eq!(back.indices, "logs-*");
    }

    /// While the cluster provisions the repository reconciler has not run yet
    /// (it waits for `PhaseRunning`), so the state is pending — not an error.
    #[test]
    fn snapshot_state_is_pending_before_the_cluster_runs() {
        let cfg = crate::snapshot::with_defaults("prod", &snap_cfg());
        let st = snapshot_state_from(&cfg, None, false);
        assert!(st.configured);
        assert_eq!(st.policy_state, "PENDING");
        assert!(st.last_error.is_empty());

        let errored = serde_json::json!({
            "status": { "state": "ERROR", "reason": "403 Access Denied" }
        });
        let st = snapshot_state_from(&cfg, Some(&errored), true);
        assert_eq!(st.policy_state, "ERROR");
        assert_eq!(
            st.last_error, "403 Access Denied",
            "the S3 reason must reach the UI verbatim"
        );

        // A reason attached to a non-error state is not an error message.
        let created = serde_json::json!({ "status": { "state": "CREATED", "reason": "ok" } });
        assert!(snapshot_state_from(&cfg, Some(&created), true)
            .last_error
            .is_empty());

        // Unconfigured deployments report nothing at all.
        assert!(!snapshot_state_from(&SnapshotConfig::default(), None, true).configured);
    }

    // ── #126: reverting the Dashboards config keys ──────────────────────

    /// RFC 7386 JSON merge patch, as the API server applies `Patch::Merge`.
    fn merge_patch(target: &mut serde_json::Value, patch: &serde_json::Value) {
        let Some(p) = patch.as_object() else {
            *target = patch.clone();
            return;
        };
        if !target.is_object() {
            *target = serde_json::json!({});
        }
        let t = target.as_object_mut().unwrap();
        for (k, v) in p {
            if v.is_null() {
                t.remove(k);
            } else {
                merge_patch(t.entry(k.clone()).or_insert(serde_json::Value::Null), v);
            }
        }
    }

    fn cr_with(keys: &[(&str, &str)]) -> serde_json::Value {
        let cfg: serde_json::Map<String, serde_json::Value> = keys
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::json!(v)))
            .collect();
        serde_json::json!({ "spec": { "dashboards": { "enable": true, "additionalConfig": cfg } } })
    }

    #[test]
    fn removing_the_last_stack_keys_leaves_an_object_never_null() {
        // The live 422: the stack's keys were the only ones left, and the old
        // empty-map apply turned the map itself into null. The CRD types it
        // `object` without `nullable`, so the result must still be one.
        let mut cr = cr_with(&otel_dashboards_config());
        let patch = dashboards_config_removal(otel_dashboards_config().iter().map(|(k, _)| *k));
        assert!(
            patch["spec"]["dashboards"]["additionalConfig"].is_object(),
            "the map itself must never be sent as null"
        );
        merge_patch(&mut cr, &patch);
        assert_eq!(
            cr["spec"]["dashboards"]["additionalConfig"],
            serde_json::json!({})
        );
        assert_eq!(cr["spec"]["dashboards"]["enable"], serde_json::json!(true));
    }

    #[test]
    fn removal_deletes_only_the_stack_keys() {
        let theirs = [
            ("opensearch_security.auth.type", "openid"),
            ("workspace.enabled", "true"),
        ];
        let mut all: Vec<(&str, &str)> = otel_dashboards_config().to_vec();
        all.extend(theirs);
        let mut cr = cr_with(&all);
        let patch = dashboards_config_removal(otel_dashboards_config().iter().map(|(k, _)| *k));
        // Every member is a key deletion and nothing else rides along.
        let members = patch["spec"]["dashboards"]["additionalConfig"]
            .as_object()
            .unwrap();
        assert_eq!(members.len(), otel_dashboards_config().len());
        assert!(members.values().all(serde_json::Value::is_null));
        assert_eq!(patch["spec"]["dashboards"].as_object().unwrap().len(), 1);
        merge_patch(&mut cr, &patch);
        assert_eq!(
            cr["spec"]["dashboards"]["additionalConfig"],
            cr_with(&theirs)["spec"]["dashboards"]["additionalConfig"]
        );
    }

    #[test]
    fn install_and_revert_address_the_same_keys() {
        // Revert matches install: whatever the apply sets, the removal deletes.
        for keys in [otel_dashboards_config().to_vec(), next_ui_config().to_vec()] {
            let applied = dashboards_config_apply("d", &keys);
            let removed = dashboards_config_removal(keys.iter().map(|(k, _)| *k));
            let a: std::collections::BTreeSet<&String> = applied["spec"]["dashboards"]
                ["additionalConfig"]
                .as_object()
                .unwrap()
                .keys()
                .collect();
            let r: std::collections::BTreeSet<&String> = removed["spec"]["dashboards"]
                ["additionalConfig"]
                .as_object()
                .unwrap()
                .keys()
                .collect();
            assert_eq!(a, r);
        }
    }

    // ── single-flight remediation claims ───────────────────────────────

    type TestLog =
        std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Option<String>)>>;

    #[test]
    fn concurrent_passes_arm_exactly_one_remediation() {
        // Eight status passes racing on one wedged deployment: the shape that
        // armed four bounces within 90 ms on a live cluster. Exactly one may
        // claim; the rest must see its placeholder under the cooldown.
        let log: &'static TestLog = Box::leak(Box::default());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    claim_remediation(log, "ns/dep", |ago| {
                        // Widen the window the old read-then-insert left open.
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        should_remediate(REMEDIATE_AFTER_SECS, true, ago).then_some(())
                    })
                    .is_some()
                })
            })
            .collect();
        let armed = handles
            .into_iter()
            .map(|h| h.join().expect("claim thread"))
            .filter(|armed| *armed)
            .count();
        assert_eq!(armed, 1, "one wedged recovery must arm one remediation");
        let map = log.lock().unwrap();
        assert!(
            map.get("ns/dep").is_some_and(|(_, pod)| pod.is_none()),
            "placeholder claimed"
        );
    }

    #[test]
    fn a_claim_respects_the_cooldown_and_other_keys() {
        let log: &'static TestLog = Box::leak(Box::default());
        let eligible = |ago: Option<std::time::Duration>| {
            should_remediate(REMEDIATE_AFTER_SECS, true, ago).then_some(())
        };
        assert!(claim_remediation(log, "ns/a", eligible).is_some());
        assert!(
            claim_remediation(log, "ns/a", eligible).is_none(),
            "cooldown holds"
        );
        assert!(
            claim_remediation(log, "ns/b", eligible).is_some(),
            "keys are independent"
        );
        // A pass that decides not to arm writes nothing.
        assert!(claim_remediation(log, "ns/c", |_| None::<()>).is_none());
        assert!(log.lock().unwrap().get("ns/c").is_none());
    }

    #[test]
    fn a_tiered_create_stamps_lifecycle_and_retention() {
        let a: std::collections::BTreeMap<_, _> =
            tier_annotations(&crate::tiers::Lifecycle::DEFAULT)
                .into_iter()
                .collect();
        assert_eq!(a["veloxsearch.ai/tiers"], "hot=3d,warm=7d,cold=14d");
        assert_eq!(a["veloxsearch.ai/retention"], "24d");
        assert_eq!(a["veloxsearch.ai/retention-source"], "override");
    }

    /// The live check of ADR-077 amendment 2 (a throwaway multi-server
    /// cluster, never a real one): the admin Secret and the
    /// `OpenSearchCluster` a create of hot 1 + warm 1 per zone over 3 zones
    /// applies — the same pure pieces `create_cluster` uses, no cluster call.
    /// `VELOX_DUMP_NAMESPACE=… VELOX_DUMP_PASSWORD=… cargo test --lib -- \
    /// --ignored --nocapture dump_manifests_zoned_cr`, then `kubectl apply -f` the JSON
    /// between the markers. The password comes from the environment so no
    /// credential is compiled in; Dashboards is held at zero. Named
    /// `dump_manifests_*` so CI's `--skip dump_manifests` passes it by (it is a
    /// dev tool wearing `#[ignore]`, not a test). It assembles the CR from the
    /// pieces rather than through `create_cluster`, so it is a verification
    /// aid, not a source of truth.
    #[test]
    #[ignore]
    fn dump_manifests_zoned_cr() {
        let ns = std::env::var("VELOX_DUMP_NAMESPACE").expect("set VELOX_DUMP_NAMESPACE");
        let pw = std::env::var("VELOX_DUMP_PASSWORD").expect("set VELOX_DUMP_PASSWORD");
        let name = "zones-probe";
        let tier = |memory: &str, disk: &str| crate::topology::TierSize {
            nodes: 3, // 1 per zone × 3, as api::parse_tiers hands it over
            memory: memory.into(),
            disk: disk.into(),
            cpu: Some(("500m".into(), "1".into())),
        };
        let set = crate::topology::TierSet {
            hot: tier("1Gi", "5Gi"),
            warm: Some(tier("1Gi", "10Gi")),
            cold: None,
        };
        let zones = zones_for_apply(None, 3);
        let mut general = serde_json::json!({
            "serviceName": name,
            "version": versions_of(None).0,
            "httpPort": 9200,
            "setVMMaxMapCount": true,
        });
        general["additionalConfig"] =
            serde_json::Value::Object(zoned_additional_config(Default::default(), zones));
        let topology = crate::topology::Topology::tiered(&set).with_zones(zones, name);
        let spec = cluster_spec(
            name,
            general,
            dashboards_spec(&versions_of(None).1, 0, ("200m", "500m"), ("1Gi", "1Gi")),
            topology.render(&node_persistence(false)),
        );
        let list = serde_json::json!({
            "apiVersion": "v1",
            "kind": "List",
            "items": [
                {
                    "apiVersion": "v1",
                    "kind": "Secret",
                    "metadata": { "name": admin_secret_name(name), "namespace": ns },
                    "stringData": { "username": ADMIN_USER, "password": pw }
                },
                {
                    "apiVersion": "opensearch.org/v1",
                    "kind": "OpenSearchCluster",
                    "metadata": { "name": name, "namespace": ns },
                    "spec": spec
                }
            ]
        });
        println!(
            "---8<---\n{}\n---8<---",
            serde_json::to_string_pretty(&list).unwrap()
        );
    }

    fn zoned_cr(zones: u32) -> serde_json::Value {
        let pools = crate::topology::Topology::untiered(3, "5Gi", "2Gi", "500m", "1")
            .with_zones(zones, "logs")
            .render(&serde_json::json!({}));
        serde_json::json!({ "spec": { "nodePools": pools } })
    }

    #[test]
    fn a_zoned_create_sets_awareness() {
        let zones = zones_for_apply(None, 3);
        assert_eq!(zones, 3);
        let ac = zoned_additional_config(serde_json::Map::new(), zones);
        assert_eq!(ac[crate::topology::AWARENESS], serde_json::json!("zone"));
    }

    #[test]
    fn a_save_keeps_awareness_when_the_textarea_drops_it() {
        // The CR says 3 zones; the request's zones (a save carries the
        // default) does not move it.
        let zones = zones_for_apply(Some(&zoned_cr(3)), 1);
        assert_eq!(zones, 3);
        let mut typed = serde_json::Map::new();
        typed.insert("indices.query.bool.max_clause_count".into(), "2048".into());
        let ac = zoned_additional_config(typed, zones);
        assert_eq!(ac[crate::topology::AWARENESS], serde_json::json!("zone"));
        assert_eq!(ac["indices.query.bool.max_clause_count"], "2048");
    }

    #[test]
    fn an_unzoned_create_is_unchanged() {
        assert_eq!(zones_for_apply(None, 1), 1);
        assert_eq!(
            zones_for_apply(Some(&zoned_cr(1)), 3),
            1,
            "a save never adds zones"
        );
        assert!(zoned_additional_config(serde_json::Map::new(), 1).is_empty());
    }

    #[test]
    fn a_hot_and_cold_create_stamps_only_its_tiers() {
        let a: std::collections::BTreeMap<_, _> = tier_annotations(&crate::tiers::Lifecycle {
            hot: 3,
            warm: None,
            cold: Some(14),
        })
        .into_iter()
        .collect();
        assert_eq!(a["veloxsearch.ai/tiers"], "hot=3d,cold=14d");
        assert_eq!(a["veloxsearch.ai/retention"], "17d");
        assert_eq!(a["veloxsearch.ai/retention-source"], "override");
    }

    #[test]
    fn retention_from_reads_the_tier_annotation() {
        let labels = BTreeMap::new();
        let mut annotations = BTreeMap::new();
        assert_eq!(retention_from(&labels, &annotations).tiers, None);
        annotations.insert(
            crate::tiers::ANNOTATION.to_string(),
            "hot=3d,warm=7d,cold=14d".to_string(),
        );
        assert_eq!(
            retention_from(&labels, &annotations).tiers.as_deref(),
            Some("hot=3d,warm=7d,cold=14d")
        );
    }

    /// Dashboards adds to the fit only when it starts new pods: on a create,
    /// or when its CPU, memory or replica count changes — every desired
    /// replica then, since its Deployment surges a new pod before the old one
    /// goes (nothing given back).
    #[test]
    fn dashboards_demands_on_memory_or_replicas_change() {
        let res = |cpu: &str, memory: &str, replicas: u32| DashboardsRes {
            cpu: cpu.into(),
            memory: memory.into(),
            replicas,
        };
        let was = res("250m", "1Gi", 1);
        assert!(dashboards_demand(&res("250m", "1Gi", 1), Some(&was)).is_empty());
        let d = dashboards_demand(&res("300m", "1Gi", 1), Some(&was));
        assert_eq!(
            (d.len(), d[0].pool.as_str(), d[0].cpu_millis, d[0].mem_bytes),
            (1, "dashboards", 300, 1 << 30)
        );
        let d = dashboards_demand(&res("250m", "2Gi", 1), Some(&was));
        assert_eq!((d.len(), d[0].mem_bytes), (1, 2 << 30));
        assert_eq!(
            dashboards_demand(&res("250m", "1Gi", 2), Some(&was)).len(),
            1
        );
        assert_eq!(dashboards_demand(&res("250m", "1Gi", 2), None).len(), 2);
    }

    /// One number, request = limit (ADR-035); what a CR carries is kept
    /// unless named, and a CR with none reads as what every earlier version
    /// wrote (512Mi / 1Gi).
    #[test]
    fn dashboards_memory_is_one_number() {
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            dashboards_memory_for_apply(None, Some("2Gi")),
            pair("2Gi", "2Gi")
        );
        assert_eq!(dashboards_memory_for_apply(None, None), pair("1Gi", "1Gi"));
        let legacy = serde_json::json!({ "spec": { "dashboards":
            dashboards_spec("3.3.0", 1, ("200m", "500m"), ("512Mi", "1Gi")) } });
        assert_eq!(
            dashboards_memory_for_apply(Some(&legacy), None),
            pair("512Mi", "1Gi")
        );
        assert_eq!(
            dashboards_memory_for_apply(Some(&legacy), Some("2Gi")),
            pair("2Gi", "2Gi")
        );
        let bare = serde_json::json!({ "spec": { "dashboards": {} } });
        assert_eq!(
            dashboards_memory_for_apply(Some(&bare), None),
            pair("512Mi", "1Gi")
        );
        let spec = dashboards_spec("3.3.0", 1, ("200m", "500m"), ("2Gi", "2Gi"));
        assert_eq!(spec["resources"]["requests"]["memory"], "2Gi");
        assert_eq!(spec["resources"]["limits"]["memory"], "2Gi");
    }

    /// The hold's release starts the replicas the person asked for, not 1.
    #[test]
    fn the_release_restores_the_desired_replicas() {
        assert_eq!(
            dashboards_hold_patch(None, 2)["spec"]["dashboards"]["replicas"],
            2
        );
        assert_eq!(
            dashboards_hold_patch(Some(DASHBOARDS_HOLD_REMEDIATION), 2)["spec"]["dashboards"]
                ["replicas"],
            0
        );
        let p = hold_step_patch(HoldStep::Release, "7", 3, 0).unwrap();
        assert_eq!(p["spec"]["dashboards"]["replicas"], 3);
    }

    /// A save during a hold keeps the zero (the release starts Dashboards);
    /// the desired count lives on the annotation, absent or nonsense = 1.
    #[test]
    fn a_held_save_keeps_zero_and_records_the_desired() {
        assert_eq!(dashboards_replicas_for_apply(0, true, Some(2)), 0);
        assert_eq!(dashboards_replicas_for_apply(1, false, Some(2)), 2);
        let ann = |v: &str| {
            std::collections::BTreeMap::from([(
                LABEL_DASHBOARDS_REPLICAS.to_string(),
                v.to_string(),
            )])
        };
        assert_eq!(dashboards_desired_of(Some(&ann("2"))), 2);
        assert_eq!(dashboards_desired_of(Some(&ann("0"))), 1);
        assert_eq!(dashboards_desired_of(Some(&ann("x"))), 1);
        assert_eq!(dashboards_desired_of(None), 1);
    }

    #[test]
    fn dashboards_cpu_is_carried_unless_named() {
        use crate::tiers::{CpuMap, CpuPool};
        let none = CpuMap::new();
        assert_eq!(
            dashboards_cpu_for_apply(None, &none),
            ("250m".to_string(), "500m".to_string())
        );
        let legacy = serde_json::json!({ "spec": { "dashboards": dashboards_spec("3.3.0", 1, ("200m", "500m"), ("512Mi", "1Gi")) } });
        assert_eq!(
            dashboards_cpu_for_apply(Some(&legacy), &none),
            ("200m".to_string(), "500m".to_string())
        );
        let bare = serde_json::json!({ "spec": { "dashboards": { "enable": true } } });
        assert_eq!(
            dashboards_cpu_for_apply(Some(&bare), &none),
            ("200m".to_string(), "500m".to_string())
        );
        let named: CpuMap = [(
            CpuPool::Dashboards,
            ("300m".to_string(), "600m".to_string()),
        )]
        .into();
        assert_eq!(
            dashboards_cpu_for_apply(Some(&legacy), &named),
            ("300m".to_string(), "600m".to_string())
        );
        let spec = dashboards_spec("3.3.0", 1, ("300m", "600m"), ("512Mi", "1Gi"));
        assert_eq!(spec["resources"]["requests"]["cpu"], "300m");
        assert_eq!(spec["resources"]["limits"]["cpu"], "600m");
        assert_eq!(spec["resources"]["requests"]["memory"], "512Mi");
    }

    #[test]
    fn status_lists_every_pool_with_its_cpu() {
        let cr = serde_json::json!({ "spec": {
            "dashboards": dashboards_spec("3.3.0", 1, ("200m", "500m"), ("512Mi", "1Gi")),
            "nodePools": [
                { "component": "nodes", "replicas": 3, "diskSize": "10Gi", "roles": ["data"],
                  "resources": { "requests": { "memory": "4Gi", "cpu": "1" }, "limits": { "memory": "4Gi", "cpu": "2" } } },
                { "component": "warm", "replicas": 2, "diskSize": "256Gi", "roles": ["data"],
                  "resources": { "requests": { "memory": "2Gi", "cpu": "500m" }, "limits": { "memory": "2Gi", "cpu": "2" } } }
            ]
        }});
        let pools = pool_status(&cr);
        let row = |p: &crate::api::PoolStatus| {
            (
                p.name.clone(),
                p.replicas,
                p.memory.clone(),
                p.disk.clone(),
                p.cpu.clone(),
                p.cpu_limit.clone(),
            )
        };
        assert_eq!(
            pools.iter().map(row).collect::<Vec<_>>(),
            vec![
                (
                    "nodes".into(),
                    3,
                    "4Gi".into(),
                    "10Gi".into(),
                    "1".into(),
                    "2".into()
                ),
                (
                    "warm".into(),
                    2,
                    "2Gi".into(),
                    "256Gi".into(),
                    "500m".into(),
                    "2".into()
                ),
            ]
        );
        assert_eq!(
            dashboards_cpu_of(&cr),
            Some(("200m".to_string(), "500m".to_string()))
        );
        assert!(pool_status(&serde_json::json!({ "spec": {} })).is_empty());
    }

    fn cr_of(pools: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({ "spec": { "nodePools": pools } })
    }

    fn tiered_cr() -> serde_json::Value {
        let tier = |nodes, memory: &str, disk: &str| crate::topology::TierSize {
            nodes,
            memory: memory.into(),
            disk: disk.into(),
            cpu: None,
        };
        cr_of(
            crate::topology::Topology::tiered(&crate::topology::TierSet {
                // 8Gi derives 2 / 4: not the large preset's 1 / 2, so a save
                // that rewrote the hot CPU from the preset would show.
                hot: tier(3, "8Gi", "128Gi"),
                warm: Some(tier(3, "2Gi", "256Gi")),
                cold: None,
            })
            .render(&node_persistence(true)),
        )
    }

    fn save_of(
        cr: &serde_json::Value,
        replicas: u32,
        disk: &str,
        mem: &str,
        cpu: &crate::tiers::CpuMap,
    ) -> Vec<serde_json::Value> {
        let read = crate::topology::Topology::from_cr(cr).unwrap();
        let large = sizing("large");
        topology_for_apply(
            read,
            None,
            replicas,
            disk,
            mem,
            (large.cpu_req, large.cpu_lim),
            1,
            "x",
            cpu,
            &BTreeMap::new(),
        )
        .unwrap()
        .render(&node_persistence(true))
    }

    fn ml_size(nodes: u32, disk: &str) -> crate::topology::TierSize {
        crate::topology::TierSize {
            nodes,
            memory: "4Gi".into(),
            disk: disk.into(),
            cpu: None,
        }
    }

    /// ADR-077 amendment 4: a create adds the dedicated pool, and a CPU named
    /// for it in the same request is its CPU; a save's `null` removes it.
    #[test]
    fn topology_for_apply_adds_dedicated_on_create() {
        use crate::tiers::{CpuMap, CpuPool};
        use crate::topology::PoolKind;
        let ded = BTreeMap::from([(PoolKind::Ml, Some(ml_size(1, "20Gi")))]);
        let cpu: CpuMap = [(
            CpuPool::Pool(PoolKind::Ml),
            ("3".to_string(), "6".to_string()),
        )]
        .into();
        let t = topology_for_apply(
            None,
            None,
            3,
            "30Gi",
            "4Gi",
            ("1", "2"),
            1,
            "abc",
            &cpu,
            &ded,
        )
        .unwrap();
        let ml = t.pools().iter().find(|p| p.kind == PoolKind::Ml).unwrap();
        assert_eq!((ml.cpu_request.as_str(), ml.cpu_limit.as_str()), ("3", "6"));
        let cr = serde_json::json!({ "spec": { "nodePools": t.render(&node_persistence(false)) } });
        let read = crate::topology::Topology::from_cr(&cr).unwrap();
        let gone = topology_for_apply(
            read,
            None,
            3,
            "30Gi",
            "4Gi",
            ("1", "2"),
            1,
            "abc",
            &CpuMap::new(),
            &BTreeMap::from([(PoolKind::Ml, None)]),
        )
        .unwrap();
        assert!(gone.pools().iter().all(|p| p.kind != PoolKind::Ml));
    }

    /// The Overview lists Dashboards' pods beside the OpenSearch nodes: each
    /// with its readiness, what it uses (metrics.k8s.io, summed over its
    /// containers; unknown when metrics are off) and its limits.
    #[test]
    fn dashboards_pods_carry_readiness_usage_and_limits() {
        let pod = |name: &str, ready: &str, phase: &str| -> Pod {
            serde_json::from_value(serde_json::json!({
                "metadata": { "name": name },
                "spec": { "containers": [{ "name": "dashboards",
                    "resources": { "limits": { "cpu": "500m", "memory": "1Gi" } } }] },
                "status": { "phase": phase,
                    "conditions": [{ "type": "Ready", "status": ready }] }
            }))
            .unwrap()
        };
        let pods = [
            pod("d-dashboards-b", "False", "Pending"),
            pod("d-dashboards-a", "True", "Running"),
        ];
        let metrics: Vec<DynamicObject> = vec![serde_json::from_value(serde_json::json!({
            "apiVersion": "metrics.k8s.io/v1beta1", "kind": "PodMetrics",
            "metadata": { "name": "d-dashboards-a" },
            "containers": [
                { "name": "dashboards", "usage": { "cpu": "120m", "memory": "300Mi" } },
                { "name": "sidecar", "usage": { "cpu": "5000000n", "memory": "10Mi" } }
            ]
        }))
        .unwrap()];
        let usage = pod_usage(&metrics);
        let rows = dashboards_pod_stats(&pods, &usage);
        assert_eq!(rows.len(), 2);
        let a = &rows[0];
        assert_eq!(
            (a.name.as_str(), a.ready, a.phase.as_str()),
            ("d-dashboards-a", true, "Running")
        );
        assert_eq!(a.cpu_used_millis, Some(125));
        assert_eq!(a.mem_used_bytes, Some(310 << 20));
        assert_eq!((a.cpu_limit_millis, a.mem_limit_bytes), (500, 1 << 30));
        let b = &rows[1];
        assert_eq!(
            (b.ready, b.cpu_used_millis, b.mem_used_bytes),
            (false, None, None)
        );
        let labels = BTreeMap::from([
            ("b".to_string(), "2".to_string()),
            ("a".to_string(), "1".to_string()),
        ]);
        assert_eq!(selector_of(&labels), "a=1,b=2");
    }

    /// The save's early refusal sees the pools the same request adds: a CPU
    /// named for a pool added in this save is its CPU, not a refusal; one
    /// named for a pool neither held nor added is a 400.
    #[test]
    fn a_save_names_the_cpu_of_a_pool_it_adds() {
        use crate::tiers::{CpuMap, CpuPool};
        use crate::topology::PoolKind;
        let t = crate::topology::Topology::untiered(3, "30Gi", "4Gi", "1", "2");
        let cpu: CpuMap = [(
            CpuPool::Pool(PoolKind::Ml),
            ("2".to_string(), "4".to_string()),
        )]
        .into();
        let adds = BTreeMap::from([(PoolKind::Ml, Some(ml_size(1, "20Gi")))]);
        assert!(save_pool_check(&t, &adds, &cpu).is_ok());
        let e = save_pool_check(&t, &BTreeMap::new(), &cpu).unwrap_err();
        assert!(e.downcast_ref::<crate::topology::PoolEditError>().is_some());
        // removing a pool the deployment lacks is refused early as well
        let e = save_pool_check(
            &t,
            &BTreeMap::from([(PoolKind::Coord, None)]),
            &CpuMap::new(),
        )
        .unwrap_err();
        assert!(e.downcast_ref::<crate::topology::PoolEditError>().is_some());
    }

    /// A save that sizes nothing of Dashboards keeps the replicas the CR
    /// runs — a legacy CR scaled by hand is not reset to 1 by a memory edit.
    #[test]
    fn a_save_nobody_sized_keeps_the_stored_replicas() {
        assert_eq!(dashboards_replicas_for_apply(0, false, None), 0);
        assert_eq!(dashboards_replicas_for_apply(2, false, None), 2);
        assert_eq!(dashboards_replicas_for_apply(1, false, Some(3)), 3);
        assert_eq!(dashboards_replicas_for_apply(0, true, Some(3)), 0);
        let ann = BTreeMap::from([(LABEL_DASHBOARDS_REPLICAS.to_string(), "2".to_string())]);
        assert_eq!(dashboards_recorded_of(Some(&ann)), Some(2));
        assert_eq!(dashboards_recorded_of(None), None);
    }

    /// #160 race on a create that asked for 2: a replica went Ready under
    /// the hold while the operator stored 1. Clearing the stale hold brings
    /// Dashboards up to the desired count; it never scales one down.
    #[test]
    fn a_stale_hold_clear_brings_dashboards_up_to_the_desired() {
        let p = hold_step_patch(HoldStep::ClearStale, "42", 2, 1).unwrap();
        assert_eq!(p["spec"]["dashboards"]["replicas"], 2);
        assert!(p["metadata"]["annotations"][LABEL_DASHBOARDS_HOLD].is_null());
        let p = hold_step_patch(HoldStep::ClearStale, "42", 1, 3).unwrap();
        assert!(
            p.get("spec").is_none(),
            "never scales a serving Dashboards down"
        );
    }

    /// Fewer Dashboards replicas at the same size start nothing; more start
    /// only the added ones.
    #[test]
    fn dashboards_replica_changes_demand_only_what_they_add() {
        let res = |replicas: u32| DashboardsRes {
            cpu: "250m".into(),
            memory: "1Gi".into(),
            replicas,
        };
        assert!(dashboards_demand(&res(1), Some(&res(2))).is_empty());
        assert_eq!(dashboards_demand(&res(3), Some(&res(1))).len(), 2);
    }

    /// A dedicated pool's disk only grows, like the hot pool's (#16) — and a
    /// refusal is the request's fault (a 400).
    #[test]
    fn a_dedicated_disk_never_shrinks() {
        use crate::topology::PoolKind;
        let before = crate::topology::Topology::untiered(3, "30Gi", "4Gi", "1", "2")
            .with_new_dedicated(Some(&ml_size(1, "20Gi")), None);
        let ded = |disk: &str| BTreeMap::from([(PoolKind::Ml, Some(ml_size(1, disk)))]);
        let e = dedicated_disk_check(Some(&before), &ded("10Gi"), None).unwrap_err();
        assert!(e.to_string().contains("cannot shrink"), "{e}");
        assert!(e.downcast_ref::<crate::topology::PoolEditError>().is_some());
        assert!(dedicated_disk_check(Some(&before), &ded("30Gi"), Some(false)).is_err());
        assert!(dedicated_disk_check(Some(&before), &ded("30Gi"), None).is_ok());
        assert!(dedicated_disk_grows(Some(&before), &ded("30Gi")));
        assert!(!dedicated_disk_grows(Some(&before), &ded("20Gi")));
        assert!(!dedicated_disk_grows(None, &ded("30Gi")));
    }

    #[test]
    fn a_save_without_cpu_keeps_every_pool_as_read() {
        let none = crate::tiers::CpuMap::new();
        let legacy = cr_of(legacy_pools(3, "10Gi", "2Gi", "500m", "2"));
        assert_eq!(
            save_of(&legacy, 3, "10Gi", "2Gi", &none),
            legacy["spec"]["nodePools"].as_array().unwrap().clone(),
            "a preset change must not rewrite a legacy CPU"
        );
        let tiered = tiered_cr();
        assert_eq!(
            save_of(&tiered, 3, "128Gi", "8Gi", &none),
            tiered["spec"]["nodePools"].as_array().unwrap().clone()
        );
    }

    #[test]
    fn a_save_with_cpu_changes_only_that_pool() {
        use crate::tiers::CpuPool;
        use crate::topology::PoolKind;
        let tiered = tiered_cr();
        let cpu: crate::tiers::CpuMap = [(
            CpuPool::Pool(PoolKind::Warm),
            ("1".to_string(), "2".to_string()),
        )]
        .into();
        let saved = save_of(&tiered, 3, "128Gi", "8Gi", &cpu);
        let before = tiered["spec"]["nodePools"].as_array().unwrap();
        for (b, a) in before.iter().zip(&saved) {
            if a["component"] == "warm" {
                assert_eq!(a["resources"]["requests"]["cpu"], "1");
                assert_eq!(a["resources"]["limits"]["cpu"], "2");
                let (mut a, mut b) = (a.clone(), b.clone());
                a["resources"] = serde_json::Value::Null;
                b["resources"] = serde_json::Value::Null;
                assert_eq!(a, b, "only the warm CPU moves");
            } else {
                assert_eq!(a, b, "{}", a["component"]);
            }
        }
    }

    #[test]
    fn a_save_memory_change_keeps_cpu_unless_named() {
        let none = crate::tiers::CpuMap::new();
        let tiered = tiered_cr();
        let saved = save_of(&tiered, 3, "128Gi", "16Gi", &none);
        let hot_before = &tiered["spec"]["nodePools"][0];
        assert_eq!(saved[0]["resources"]["requests"]["memory"], "16Gi");
        assert_eq!(
            saved[0]["resources"]["requests"]["cpu"],
            hot_before["resources"]["requests"]["cpu"]
        );
        assert_eq!(
            saved[0]["resources"]["limits"]["cpu"],
            hot_before["resources"]["limits"]["cpu"]
        );
    }
}
