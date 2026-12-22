// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! Velox Mesh — the fleet controller.
//!
//! Two faces, deliberately unalike:
//!
//! * **Agent-facing** (`/v1/*`): enrollment and OpAMP check-ins. The agent
//!   always initiates — nothing is pushed into a host, which is what lets an
//!   agent live behind NAT and a firewall that allows only outbound HTTPS.
//!   Authentication is the per-agent credential minted at enrollment.
//! * **Console-facing** (`/api/mesh/*`): what an operator does. The core owns
//!   the login, so this side trusts a service token the operator configures
//!   on both ends (`VELOX_MESH_SERVICE_TOKEN`); the Mesh never sees a user
//!   password and never issues a session. Every call names a **deployment**
//!   (ADR-072): the Mesh is one service, but its policies, agents and tokens
//!   are a deployment's, and the core has already checked the caller owns the
//!   one it names before the request gets here.
//!
//! Stateless: Postgres holds everything (`store.rs`), so replicas are
//! interchangeable behind a Service. Same licence as the core
//! (AGPL-3.0-only) but a separate workspace, binary and image (ADR-068): the
//! Mesh scales and releases on its own cadence, and a core upgrade never
//! restarts the fleet's controller.
//!
//! **The Mesh does not compile policies and does not talk to the registry.**
//! The core does both, because it is the only side that holds the signing
//! keyring, and hands the compiled bodies here to be stored and served
//! (ADR-039: signature verification is the whole security boundary, and one
//! implementation of it is one attack surface).

mod fleet;
mod store;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use fleet::{AgentFacts, ConfigStatus, Status};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio_postgres::Client;

const ADDR_VAR: &str = "VELOX_MESH_ADDR";
const DEFAULT_ADDR: &str = "127.0.0.1:4320";
const DB_VAR: &str = "VELOX_MESH_PG_URL";
const SERVICE_TOKEN_VAR: &str = "VELOX_MESH_SERVICE_TOKEN";

struct AppState {
    pg: Client,
    /// Shared with the core's console. Unset ⇒ the console face is refused
    /// outright rather than left open: a controller that manages a fleet is
    /// not something to leave unauthenticated by default.
    service_token: Option<String>,
}

type App = State<Arc<AppState>>;

/// `{"error": "..."}`, the core's convention, so one client handles both.
fn err(code: StatusCode, msg: impl std::fmt::Display) -> (StatusCode, Json<serde_json::Value>) {
    (code, Json(serde_json::json!({ "error": msg.to_string() })))
}
type ApiResult<T> = Result<T, (StatusCode, Json<serde_json::Value>)>;

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// Guard the console face. Refusing when the token is unset is the point: a
/// controller that manages a fleet must not be open because someone forgot a
/// variable.
fn console_auth(st: &AppState, headers: &HeaderMap) -> ApiResult<()> {
    let Some(expected) = st.service_token.as_deref() else {
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{SERVICE_TOKEN_VAR} is not set; the console API is disabled"),
        ));
    };
    match bearer(headers) {
        Some(t) if t == expected => Ok(()),
        _ => Err(err(StatusCode::UNAUTHORIZED, "service token required")),
    }
}

// ---------------------------------------------------------------------------
// Agent face
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct EnrolReq {
    token: String,
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    attributes: serde_json::Value,
}

/// Exchange an enrollment token for this agent's own identity and credential.
async fn enrol(State(st): App, Json(req): Json<EnrolReq>) -> ApiResult<Json<store::Enrolled>> {
    let attrs = if req.attributes.is_null() {
        serde_json::json!({})
    } else {
        req.attributes
    };
    store::enrol(&st.pg, &req.token, &req.hostname, &attrs)
        .await
        .map(Json)
        .map_err(|e| match e {
            store::Error::Refused(m) => err(StatusCode::UNAUTHORIZED, m),
            other => err(StatusCode::INTERNAL_SERVER_ERROR, other),
        })
}

/// What the Mesh keeps about an agent's configuration: the revision and hash
/// the agent confirmed `APPLIED`, plus the verdict of its last report
/// (`config_status`, `config_error`) — four columns of `mesh_agents`, folded
/// here so the rule that separates them is a test instead of a comment in the
/// handler.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigFacts {
    applied_revision: Option<u64>,
    applied_hash: Option<String>,
    status: ConfigStatus,
    error: String,
}

impl ConfigFacts {
    /// The row as it is stored, ready to fold the check-in into it.
    fn from_row(a: &store::AgentRow) -> Self {
        Self {
            applied_revision: a.applied_revision,
            applied_hash: a.applied_hash.clone(),
            status: ConfigStatus::parse(&a.config_status),
            error: a.config_error.clone(),
        }
    }

    #[cfg(test)]
    fn unset() -> Self {
        Self {
            applied_revision: None,
            applied_hash: None,
            status: ConfigStatus::Unset,
            error: String::new(),
        }
    }

    /// Fold one check-in into the stored facts.
    ///
    /// **Only `APPLIED` speaks about what the agent runs.** In OpAMP
    /// `last_remote_config_hash` identifies the last config *received*, and
    /// the agent reports it with `FAILED` and `APPLYING` too. So those
    /// verdicts keep the stored revision+hash: a host that refused rev 7 is
    /// still running rev 6, and the fleet view must say exactly that instead
    /// of crediting it with the config it refused (#208). The refusal is not
    /// lost — it lands in [`Self::status`]/[`Self::error`], against the
    /// revision the operator sees as current.
    fn fold(
        &self,
        report: Option<&velox_opamp::RemoteConfigStatus>,
        current: Option<(u64, &str)>,
    ) -> Self {
        let (status, error) = match report {
            Some(r) => (ConfigStatus::from(r.status), r.error_message.clone()),
            None => (ConfigStatus::Unset, String::new()),
        };
        // The echoed hash resolves to a revision only against the revision
        // that compiled it — and only when the agent said it applied it.
        let applied = match (status, report, current) {
            (ConfigStatus::Applied, Some(r), Some((rev, compiled)))
                if r.last_remote_config_hash == compiled =>
            {
                Some((rev, r.last_remote_config_hash.as_str()))
            }
            _ => None,
        };
        let (applied_revision, applied_hash) = match applied {
            Some((rev, hash)) => (Some(rev), Some(hash.to_string())),
            None => (self.applied_revision, self.applied_hash.clone()),
        };
        Self {
            applied_revision,
            applied_hash,
            status,
            error,
        }
    }
}

/// The check-in. The agent reports what it is running and how it is; the
/// answer carries a new configuration **only when the hash differs**, so a
/// steady fleet costs one small request per agent per poll and no bodies.
async fn opamp(
    State(st): App,
    headers: HeaderMap,
    Json(msg): Json<velox_opamp::AgentToServer>,
) -> ApiResult<Json<velox_opamp::ServerToAgent>> {
    let credential =
        bearer(&headers).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "credential required"))?;
    let agent = store::authenticate(&st.pg, credential)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "credential required"))?;

    // What the agent told us about the config it last received — and, when it
    // said APPLIED, what it is running. `current` is the revision that hash
    // can resolve against, so the rollout view is counted from the agent's
    // own echo rather than from what we hoped it got.
    let current = match &agent.policy_id {
        Some(p) => store::current_config(&st.pg, p).await.ok(),
        None => None,
    };
    let facts = ConfigFacts::from_row(&agent).fold(
        msg.remote_config_status.as_ref(),
        current.as_ref().map(|(rev, _, hash)| (*rev, hash.as_str())),
    );
    // The echo decides whether to serve the config again. A refusal still
    // means the agent HAS this body, so re-sending it every poll would be a
    // hot loop that teaches nobody anything; `facts` is what we may call
    // applied.
    let reported_hash = msg
        .remote_config_status
        .as_ref()
        .map(|r| r.last_remote_config_hash.as_str());

    let health = msg
        .health
        .as_ref()
        .and_then(|h| serde_json::to_value(h).ok());
    // The description's two maps fold into the agent's attributes: the
    // identifying ones repeat what enrolment recorded, the non-identifying
    // ones (engine version, CPU, memory — velox-agent's usage.rs) are the
    // facts the fleet view shows per row.
    let attributes = msg.agent_description.as_ref().map(|d| {
        let mut m = serde_json::Map::new();
        for (k, v) in d
            .identifying_attributes
            .iter()
            .chain(d.non_identifying_attributes.iter())
        {
            m.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        serde_json::Value::Object(m)
    });
    store::checkin(
        &st.pg,
        &agent.instance_uid,
        &store::Checkin {
            applied_revision: facts.applied_revision,
            applied_hash: facts.applied_hash.as_deref(),
            config_status: facts.status.as_str(),
            config_error: &facts.error,
            health: health.as_ref(),
            attributes: attributes.as_ref(),
        },
    )
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    // Hand back the configuration only when it is not what the agent has.
    let remote_config = match current {
        Some((_, compiled, hash)) if reported_hash != Some(hash.as_str()) => {
            let map: std::collections::BTreeMap<String, String> =
                serde_json::from_value(compiled).unwrap_or_default();
            Some(velox_opamp::AgentRemoteConfig {
                config: velox_opamp::AgentConfigMap {
                    config_map: map
                        .into_iter()
                        .map(|(engine, body)| {
                            let yaml = engine.ends_with("_yaml");
                            (
                                engine,
                                velox_opamp::AgentConfigObject {
                                    // The key says the format: `fluent_bit`
                                    // is the classic one (no registered media
                                    // type), `fluent_bit_yaml` the Spec 2.0
                                    // compiler's YAML (ADR-074). The agent
                                    // picks the file extension — which is how
                                    // Fluent Bit picks its parser — from the
                                    // key, never from a guess at the body.
                                    content_type: if yaml {
                                        "application/yaml".into()
                                    } else {
                                        "text/plain".into()
                                    },
                                    body,
                                },
                            )
                        })
                        .collect(),
                },
                config_hash: hash,
            })
        }
        _ => None,
    };

    // The data-path credential, on every check-in rather than only alongside
    // a new configuration: a credential can be rotated without the policy
    // changing, and an agent that only learned about it with a new revision
    // would keep flushing with the old password until someone edited
    // something. The agent compares a fingerprint and restarts its engine
    // only when the value actually changed.
    let velox_output_credential = match &agent.policy_id {
        Some(p) => store::policy_credential(&st.pg, p)
            .await
            .ok()
            .flatten()
            .map(|(username, password)| velox_opamp::OutputCredential { username, password }),
        None => None,
    };

    // Integration secrets, on every check-in for the same reason as the
    // credential: a retyped password must reach the engine without a new
    // revision. A read failure sends none rather than failing the check-in.
    let velox_secrets = match &agent.policy_id {
        Some(p) => store::policy_secrets(&st.pg, p).await.unwrap_or_default(),
        None => Default::default(),
    };

    Ok(Json(velox_opamp::ServerToAgent {
        instance_uid: agent.instance_uid,
        remote_config,
        flags: vec![],
        error_response: None,
        velox_output_credential,
        velox_secrets,
    }))
}

// ---------------------------------------------------------------------------
// Console face
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct AgentView {
    instance_uid: String,
    hostname: String,
    policy_id: Option<String>,
    attributes: serde_json::Value,
    enrolled_at: u64,
    last_seen: u64,
    applied_revision: Option<u64>,
    applied_hash: Option<String>,
    current_revision: Option<u64>,
    config_status: String,
    config_error: String,
    status: Status,
    up: bool,
}

/// The deployment a console request is about. Flattened into every request
/// body as `deployment_ns` + `deployment`, so a call that forgets it fails to
/// deserialise rather than silently answering for everything.
#[derive(Deserialize)]
struct DepReq {
    #[serde(flatten)]
    dep: store::DeploymentRef,
}

/// `store::Error` → the console's status codes, in one place.
fn store_err(e: store::Error) -> (StatusCode, Json<serde_json::Value>) {
    match e {
        store::Error::Refused(m) => err(StatusCode::BAD_REQUEST, m),
        store::Error::NotFound => err(StatusCode::NOT_FOUND, "not found"),
        other => err(StatusCode::INTERNAL_SERVER_ERROR, other),
    }
}

async fn agent_views(pg: &Client, dep: &store::DeploymentRef) -> store::Result<Vec<AgentView>> {
    let rows = store::list_agents(pg, dep).await?;
    let revisions = store::current_revisions(pg, dep).await?;
    let now = store::now();
    Ok(rows
        .into_iter()
        .map(|a| {
            let current_revision = a.policy_id.as_ref().and_then(|p| revisions.get(p)).copied();
            // Health that was never reported is not a claim of health: a fresh
            // agent reads as updating, never as healthy.
            let engines_healthy = a
                .health
                .as_ref()
                .and_then(|h| h.get("healthy").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            let status = fleet::status(
                &AgentFacts {
                    unenrolled: a.unenrolled,
                    last_seen: a.last_seen,
                    applied_revision: a.applied_revision,
                    current_revision,
                    config_status: ConfigStatus::parse(&a.config_status),
                    engines_healthy,
                },
                now,
            );
            AgentView {
                instance_uid: a.instance_uid,
                hostname: a.hostname,
                policy_id: a.policy_id,
                attributes: a.attributes,
                enrolled_at: a.enrolled_at,
                last_seen: a.last_seen,
                applied_revision: a.applied_revision,
                applied_hash: a.applied_hash,
                current_revision,
                config_status: a.config_status,
                config_error: a.config_error,
                status,
                up: status.is_up(),
            }
        })
        .collect())
}

async fn agents(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<DepReq>,
) -> ApiResult<Json<Vec<AgentView>>> {
    console_auth(&st, &headers)?;
    agent_views(&st.pg, &req.dep)
        .await
        .map(Json)
        .map_err(store_err)
}

#[derive(Serialize)]
struct Overview {
    onboarding: fleet::OnboardingStep,
    policies: Vec<store::PolicyRow>,
    agents: Vec<AgentView>,
    rollout: std::collections::BTreeMap<String, fleet::Rollout>,
}

/// Everything the deployment's Mesh tab needs on first paint, in one call:
/// where the operator is in the guided onboarding, the deployment's policies,
/// its fleet and each policy's rollout.
async fn overview(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<DepReq>,
) -> ApiResult<Json<Overview>> {
    console_auth(&st, &headers)?;
    let dep = &req.dep;
    // Development databases from before ADR-072 hold rows with the name and
    // no namespace; the first time the core asks about this deployment it
    // tells us the namespace, and from then on this is a no-op UPDATE.
    store::adopt_legacy(&st.pg, dep).await.map_err(store_err)?;
    let policies = store::list_policies(&st.pg, dep).await.map_err(store_err)?;
    let agents = agent_views(&st.pg, dep).await.map_err(store_err)?;

    let mut rollout = std::collections::BTreeMap::new();
    for p in &policies {
        let statuses: Vec<Status> = agents
            .iter()
            .filter(|a| a.policy_id.as_deref() == Some(p.id.as_str()))
            .map(|a| a.status)
            .collect();
        rollout.insert(p.id.clone(), fleet::rollout(&statuses));
    }

    Ok(Json(Overview {
        // Reachable by definition: this request arrived.
        onboarding: fleet::onboarding(
            true,
            policies.len(),
            &agents.iter().map(|a| a.status).collect::<Vec<_>>(),
        ),
        rollout,
        policies,
        agents,
    }))
}

#[derive(Deserialize)]
struct PutPolicyReq {
    #[serde(flatten)]
    dep: store::DeploymentRef,
    /// The core's tenant for this deployment; the admin's deployments carry
    /// the schema default.
    #[serde(default)]
    tenant_id: Option<String>,
    id: String,
    name: String,
    /// The policy document, as `velox_policy::Policy` serialises it.
    body: serde_json::Value,
    /// Engine name → configuration body, compiled by the core.
    compiled: serde_json::Value,
    compiled_hash: String,
}

/// Create a policy or add a revision to it. **An update is a new revision**,
/// never a rewrite: agents on the old one show as updating until they echo
/// the new hash back, which is how a rollout is observed rather than assumed.
async fn put_policy(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<PutPolicyReq>,
) -> ApiResult<Json<serde_json::Value>> {
    console_auth(&st, &headers)?;
    let revision = store::put_policy(
        &st.pg,
        &req.dep,
        req.tenant_id.as_deref().unwrap_or("default"),
        &req.id,
        &req.name,
        &req.body,
        &req.compiled,
        &req.compiled_hash,
    )
    .await
    .map_err(store_err)?;
    Ok(Json(serde_json::json!({ "revision": revision })))
}

#[derive(Deserialize)]
struct PutCredentialReq {
    #[serde(flatten)]
    dep: store::DeploymentRef,
    policy_id: String,
    username: String,
    password: String,
}

/// Store the OpenSearch login the agents on a policy write with.
///
/// Written by the core, which is the side that holds the deployment's admin
/// credentials and creates the account. The Mesh is a courier here: it does
/// not mint this credential, cannot verify it, and serves it only to an agent
/// that authenticated on this policy.
async fn put_policy_credential(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<PutCredentialReq>,
) -> ApiResult<Json<serde_json::Value>> {
    console_auth(&st, &headers)?;
    store::put_policy_credential(
        &st.pg,
        &req.dep,
        &req.policy_id,
        &req.username,
        &req.password,
    )
    .await
    .map_err(store_err)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct PutSecretsReq {
    #[serde(flatten)]
    dep: store::DeploymentRef,
    policy_id: String,
    /// New or retyped values, by secret id.
    #[serde(default)]
    set: std::collections::BTreeMap<String, String>,
    /// Ids whose stored value stays as it is; any other id is dropped.
    #[serde(default)]
    keep: Vec<String>,
}

/// Store a policy's integration secrets (ADR-074 decision 5). Written by the
/// core on save, served only to agents authenticated on the policy, never
/// returned on this face — [`policy_secret_ids`] answers which ids exist.
async fn put_policy_secrets(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<PutSecretsReq>,
) -> ApiResult<Json<serde_json::Value>> {
    console_auth(&st, &headers)?;
    store::put_policy_secrets(&st.pg, &req.dep, &req.policy_id, &req.set, &req.keep)
        .await
        .map_err(store_err)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SecretIdsReq {
    #[serde(flatten)]
    dep: store::DeploymentRef,
    policy_id: String,
}

/// Which secret ids a policy holds a value for — ids only.
async fn policy_secret_ids(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<SecretIdsReq>,
) -> ApiResult<Json<serde_json::Value>> {
    console_auth(&st, &headers)?;
    let ids = store::policy_secret_ids(&st.pg, &req.dep, &req.policy_id)
        .await
        .map_err(store_err)?;
    Ok(Json(serde_json::json!({ "ids": ids })))
}

/// The deployment is gone: drop its policies and tokens, unenrol its agents
/// (ADR-072 §4). Called by the core from `delete_cluster`, best-effort there,
/// so this must be idempotent — a second call finds nothing and says so.
async fn forget_deployment(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<DepReq>,
) -> ApiResult<Json<store::Forgotten>> {
    console_auth(&st, &headers)?;
    store::forget_deployment(&st.pg, &req.dep)
        .await
        .map(Json)
        .map_err(store_err)
}

/// The policy document of the current revision, for the editor. The console
/// edits what is stored, never what it happens to have in a tab.
async fn policy(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<PolicyIdReq>,
) -> ApiResult<Json<serde_json::Value>> {
    console_auth(&st, &headers)?;
    let (revision, body) = store::policy_body(&st.pg, &req.dep, &req.policy_id)
        .await
        .map_err(store_err)?;
    Ok(Json(
        serde_json::json!({ "revision": revision, "body": body }),
    ))
}

async fn policies(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<DepReq>,
) -> ApiResult<Json<Vec<store::PolicyRow>>> {
    console_auth(&st, &headers)?;
    store::list_policies(&st.pg, &req.dep)
        .await
        .map(Json)
        .map_err(store_err)
}

#[derive(Deserialize)]
struct PolicyIdReq {
    #[serde(flatten)]
    dep: store::DeploymentRef,
    policy_id: String,
    #[serde(default)]
    expires_at: Option<u64>,
}

async fn mint_token(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<PolicyIdReq>,
) -> ApiResult<Json<serde_json::Value>> {
    console_auth(&st, &headers)?;
    let token = store::mint_enrollment_token(&st.pg, &req.dep, &req.policy_id, req.expires_at)
        .await
        .map_err(store_err)?;
    // Shown once. Only the hash is stored, so a lost token is reissued.
    Ok(Json(serde_json::json!({ "token": token })))
}

#[derive(Deserialize)]
struct AssignReq {
    #[serde(flatten)]
    dep: store::DeploymentRef,
    instance_uid: String,
    policy_id: String,
}

/// Move an agent to another policy of its deployment. There is no push: the
/// next check-in sees a different hash and applies it. Another deployment's
/// policy is a 400 that says to re-enrol (ADR-072 §3).
async fn assign(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<AssignReq>,
) -> ApiResult<StatusCode> {
    console_auth(&st, &headers)?;
    store::assign_policy(&st.pg, &req.dep, &req.instance_uid, &req.policy_id)
        .await
        .map(|_| StatusCode::OK)
        .map_err(store_err)
}

/// Delete one of the deployment's policies; refused (400, with the count)
/// while a live agent runs it.
async fn delete_policy(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<PolicyIdReq>,
) -> ApiResult<StatusCode> {
    console_auth(&st, &headers)?;
    store::delete_policy(&st.pg, &req.dep, &req.policy_id)
        .await
        .map(|_| StatusCode::OK)
        .map_err(store_err)
}

#[derive(Deserialize)]
struct AgentIdReq {
    #[serde(flatten)]
    dep: store::DeploymentRef,
    instance_uid: String,
}

async fn unenrol(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<AgentIdReq>,
) -> ApiResult<StatusCode> {
    console_auth(&st, &headers)?;
    store::unenrol(&st.pg, &req.dep, &req.instance_uid)
        .await
        .map(|_| StatusCode::OK)
        .map_err(store_err)
}

/// Remove an agent from the deployment's fleet: its row goes, and with it
/// the credential, so a host still running is refused on its next check-in
/// exactly as after `unenrol`. What the operator asks for when a decommissioned
/// or unenrolled host should stop showing at all.
async fn forget_agent(
    State(st): App,
    headers: HeaderMap,
    Json(req): Json<AgentIdReq>,
) -> ApiResult<StatusCode> {
    console_auth(&st, &headers)?;
    store::forget_agent(&st.pg, &req.dep, &req.instance_uid)
        .await
        .map(|_| StatusCode::OK)
        .map_err(store_err)
}

#[tokio::main]
async fn main() {
    let addr = std::env::var(ADDR_VAR).unwrap_or_else(|_| DEFAULT_ADDR.to_string());
    let Ok(db) = std::env::var(DB_VAR) else {
        eprintln!("velox-mesh: {DB_VAR} is required (Postgres is the Mesh's only state)");
        std::process::exit(1);
    };

    // Schema to head BEFORE serving, and a failure exits — the same
    // fail-closed bring-up the core does for its own Postgres.
    let pg = match store::connect(&db).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("velox-mesh: cannot bring up the database: {e}");
            std::process::exit(1);
        }
    };

    let service_token = std::env::var(SERVICE_TOKEN_VAR)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if service_token.is_none() {
        eprintln!(
            "velox-mesh: {SERVICE_TOKEN_VAR} is unset — the console API will refuse every call"
        );
    }

    // No agent limit (2026-11-12): the Mesh manages every host enrolled.
    eprintln!("velox-mesh {}", env!("CARGO_PKG_VERSION"));

    let state = Arc::new(AppState { pg, service_token });
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        // agent face
        .route("/v1/enroll", post(enrol))
        .route(velox_opamp::DEFAULT_PATH, post(opamp))
        // console face
        // Every console route is a POST with the deployment pair in the body
        // (ADR-072) — there is no "all deployments" read on this face.
        .route("/api/mesh/overview", post(overview))
        .route("/api/mesh/agents", post(agents))
        .route("/api/mesh/policies", post(policies))
        .route("/api/mesh/forget_deployment", post(forget_deployment))
        .route("/api/mesh/policy", post(policy))
        .route("/api/mesh/put_policy", post(put_policy))
        .route(
            "/api/mesh/put_policy_credential",
            post(put_policy_credential),
        )
        .route("/api/mesh/put_policy_secrets", post(put_policy_secrets))
        .route("/api/mesh/policy_secret_ids", post(policy_secret_ids))
        .route("/api/mesh/enrollment_token", post(mint_token))
        .route("/api/mesh/assign_policy", post(assign))
        .route("/api/mesh/unenrol", post(unenrol))
        .route("/api/mesh/forget_agent", post(forget_agent))
        .route("/api/mesh/delete_policy", post(delete_policy))
        .with_state(state);

    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("velox-mesh: cannot listen on {addr}: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("velox-mesh: listening on http://{addr}");
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("velox-mesh: server error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use velox_opamp::RemoteConfigStatuses::{Applied, Applying, Failed};

    fn report(
        status: velox_opamp::RemoteConfigStatuses,
        hash: &str,
        error: &str,
    ) -> velox_opamp::RemoteConfigStatus {
        velox_opamp::RemoteConfigStatus {
            last_remote_config_hash: hash.to_string(),
            status,
            error_message: error.to_string(),
        }
    }

    /// The card's sequence, not one report: rev 6 is applied, then rev 7 is
    /// handed over and refused. The fleet must read applied 6, current 7,
    /// failed — a host is never credited with a config it refused.
    #[test]
    fn a_refused_revision_is_never_the_applied_revision() {
        const NOW: u64 = 1_800_000_000;

        // Check-in 1 — rev 6 is current and the agent confirmed it APPLIED.
        let facts =
            ConfigFacts::unset().fold(Some(&report(Applied, "hash-6", "")), Some((6, "hash-6")));
        assert_eq!(facts.applied_revision, Some(6));
        assert_eq!(facts.applied_hash.as_deref(), Some("hash-6"));
        assert_eq!(facts.status, ConfigStatus::Applied);

        // Check-in 2 — rev 7 is current; the agent's dry-run refused it and it
        // kept running 6. The echo names 7 because that is the body the Mesh
        // HANDED it, which is exactly the trap: the hash is "received", not
        // "running".
        let facts = facts.fold(
            Some(&report(
                Failed,
                "hash-7",
                "fluent-bit: parser xyz not found",
            )),
            Some((7, "hash-7")),
        );
        assert_eq!(
            facts.applied_revision,
            Some(6),
            "the refused revision must not become the applied one"
        );
        assert_ne!(facts.applied_revision, Some(7));
        assert_eq!(
            facts.applied_hash.as_deref(),
            Some("hash-6"),
            "the stored hash is still the one the host runs"
        );
        assert_eq!(facts.status, ConfigStatus::Failed);
        assert_eq!(facts.error, "fluent-bit: parser xyz not found");

        // The derived fleet row: applied 6, current 7, refused.
        let s = fleet::status(
            &fleet::AgentFacts {
                unenrolled: false,
                last_seen: NOW,
                applied_revision: facts.applied_revision,
                current_revision: Some(7),
                config_status: facts.status,
                engines_healthy: true,
            },
            NOW,
        );
        assert_eq!(s, fleet::Status::Failed);

        // Check-in 3 — rev 8 arrives and is mid-apply. Still not a claim of
        // running it; the last good pair survives, the refusal clears.
        let facts = facts.fold(Some(&report(Applying, "hash-8", "")), Some((8, "hash-8")));
        assert_eq!(facts.applied_revision, Some(6));
        assert_eq!(facts.applied_hash.as_deref(), Some("hash-6"));
        assert_eq!(facts.status, ConfigStatus::Applying);
        assert_eq!(
            facts.error, "",
            "a refusal is the last report's, and a new report replaces it"
        );
    }

    /// An APPLIED echo naming an older revision is honest, not a rewind: the
    /// host says it still runs 6 while the policy is on 7, so it stays 6 and
    /// reads as behind rather than being bumped forward on a hash we cannot
    /// resolve.
    #[test]
    fn an_applied_echo_of_an_older_revision_keeps_the_older_one() {
        let facts =
            ConfigFacts::unset().fold(Some(&report(Applied, "hash-6", "")), Some((6, "hash-6")));
        let facts = facts.fold(Some(&report(Applied, "hash-6", "")), Some((7, "hash-7")));
        assert_eq!(facts.applied_revision, Some(6));
        assert_eq!(facts.applied_hash.as_deref(), Some("hash-6"));
        assert_eq!(facts.status, ConfigStatus::Applied);
    }

    /// A first-ever report that fails leaves nothing applied — no invented
    /// revision — and the failure is still visible.
    #[test]
    fn a_failure_before_anything_applied_invents_no_revision() {
        let facts = ConfigFacts::unset().fold(
            Some(&report(Failed, "hash-1", "refused")),
            Some((1, "hash-1")),
        );
        assert_eq!(facts.applied_revision, None);
        assert_eq!(facts.applied_hash, None);
        assert_eq!(facts.status, ConfigStatus::Failed);
    }
}
