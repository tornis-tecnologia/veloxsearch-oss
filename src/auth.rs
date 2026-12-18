// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! Server-only authentication: a single admin credential + signed-cookie session.
//!
//! Credential resolution (ADR-023, first-run journey):
//!   1. **Managed Secret** `veloxsearch-credentials` (created by the first-run
//!      `/setup` screen): bcrypt password hash + a generated session secret.
//!   2. **Env** `VELOX_ADMIN_USER`/`VELOX_ADMIN_PASSWORD` (legacy/break-glass).
//!   3. Neither → **first-run mode**: every route is gated to `/setup`.
//! The session is a stateless HMAC-signed cookie. The Axum middleware gates ALL
//! routes — including the dangerous `/api/create_cluster` — except the login
//! page, the login endpoint, and static assets.

use anyhow::{bail, Context, Result};
use axum::{
    extract::Request,
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use hmac::{Hmac, KeyInit, Mac};
use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, Patch, PatchParams};
use sha2::Sha256;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const COOKIE_NAME: &str = "velox_session";
const SESSION_TTL_SECS: u64 = 60 * 60 * 24; // 24h
/// The managed credentials Secret (ADR-003: K8s as the datastore).
const CREDS_SECRET: &str = "veloxsearch-credentials";

type HmacSha256 = Hmac<Sha256>;

/// Where credentials come from, cached after first load.
#[derive(Clone)]
enum AuthState {
    /// Not yet probed (or probe failed — retried next request).
    Unknown,
    /// No managed Secret and no env password → onboarding must run.
    FirstRun,
    /// Managed Secret present: bcrypt hash + persisted session secret.
    Managed {
        user: String,
        hash: String,
        session_secret: String,
    },
    /// Env-provided credentials (legacy/break-glass).
    Env,
}

/// The cached credential, when it was stored, and a generation that every
/// write of the Secret bumps. One lock for all three, so a reader never sees a
/// state from one probe stamped with another's time.
struct AuthCache {
    state: AuthState,
    /// Epoch milliseconds of the last store (0 = never).
    probed_at_ms: u64,
    generation: u64,
}

impl AuthCache {
    const fn new() -> Self {
        Self {
            state: AuthState::Unknown,
            probed_at_ms: 0,
            generation: 0,
        }
    }

    /// Keep a probe's result only if nothing wrote the Secret since the probe
    /// started (`started` = the generation read before it). A probe is a K8s
    /// GET: one that began before a password change and ended after it read
    /// the old Secret, and storing it would bring the old password and the old
    /// session secret back for another `RECHECK_MS`. Returns whether it stored.
    fn store_probed(&mut self, st: AuthState, started: u64, now: u64) -> bool {
        if started != self.generation {
            return false;
        }
        self.state = st;
        self.probed_at_ms = now;
        true
    }

    /// What this process just wrote to the Secret: always stored, and it
    /// outdates every probe already in flight.
    fn store_written(&mut self, st: AuthState, now: u64) {
        self.generation += 1;
        self.state = st;
        self.probed_at_ms = now;
    }
}

static CACHE: RwLock<AuthCache> = RwLock::new(AuthCache::new());

/// How long a cached first-run verdict is trusted. Short: the Secret can be
/// created by something other than this process — another replica's `/setup`,
/// an operator restoring it, an install whose pod started before it existed —
/// and a pod that cached "first run" for good kept serving `/setup` (and
/// refusing every login) until it was restarted, with nothing in its log.
const FIRST_RUN_RECHECK_MS: u64 = 2_000;
/// How long a cached credential is trusted: a password changed through
/// another replica reaches this one within this window.
const RECHECK_MS: u64 = 30_000;

/// Must the cached state be probed again? Pure, so the policy is unit-tested.
fn needs_probe(state: &AuthState, age_ms: u64) -> bool {
    match state {
        AuthState::Unknown => true,
        AuthState::FirstRun => age_ms >= FIRST_RUN_RECHECK_MS,
        AuthState::Managed { .. } | AuthState::Env => age_ms >= RECHECK_MS,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Store a state this process wrote to the Secret.
fn cache_written(st: AuthState) {
    CACHE.write().unwrap().store_written(st, now_ms());
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}
fn admin_user() -> String {
    env_or("VELOX_ADMIN_USER", "admin")
}
fn admin_password() -> Option<String> {
    std::env::var("VELOX_ADMIN_PASSWORD").ok()
}
/// Session-signing secret: managed (persisted in the Secret) > env > dev default.
fn secret() -> String {
    if let AuthState::Managed { session_secret, .. } = &CACHE.read().unwrap().state {
        return session_secret.clone();
    }
    env_or("VELOX_SESSION_SECRET", "dev-insecure-change-me")
}
/// The key the ADR-060 cluster profile derives its pseudonyms from. The same
/// secret that signs sessions, so pseudonyms are stable for the life of the
/// installation's credentials and change when they are rotated (stated in
/// the profile schema doc). Never serialized anywhere.
pub(crate) fn pseudonym_key() -> String {
    secret()
}
fn secure_cookie() -> bool {
    cookie_secure_from(std::env::var("VELOX_COOKIE_SECURE").ok().as_deref())
}
/// Pure parse of `VELOX_COOKIE_SECURE`; absent means "0" (#128).
pub(crate) fn cookie_secure_from(v: Option<&str>) -> bool {
    v.unwrap_or("0") == "1"
}

fn secret_str(s: &Secret, key: &str) -> Option<String> {
    s.data
        .as_ref()
        .and_then(|d| d.get(key))
        .and_then(|b| String::from_utf8(b.0.clone()).ok())
}

/// Probe the managed Secret / env and cache the result for a while
/// (`needs_probe`). Probe failures are NOT cached (cluster might be briefly
/// unreachable): a state already known is kept, otherwise they fall back to
/// Env rules for that request only.
async fn load_state() -> AuthState {
    let (cur, age, started) = {
        let c = CACHE.read().unwrap();
        let age = now_ms().saturating_sub(c.probed_at_ms);
        (c.state.clone(), age, c.generation)
    };
    if !needs_probe(&cur, age) {
        return cur;
    }
    match probe().await {
        Ok(st) => {
            let mut c = CACHE.write().unwrap();
            if c.store_probed(st.clone(), started, now_ms()) {
                st
            } else {
                // A write landed while this probe ran: it is newer.
                c.state.clone()
            }
        }
        Err(e) => {
            tracing::warn!("auth state probe failed (not cached): {e:#}");
            match cur {
                AuthState::Unknown if admin_password().is_some() => AuthState::Env,
                AuthState::Unknown => AuthState::FirstRun,
                known => known,
            }
        }
    }
}

async fn probe() -> Result<AuthState> {
    let client = crate::k8s::client().await?;
    let api: Api<Secret> = Api::namespaced(client, crate::k8s::ns());
    if let Some(s) = api.get_opt(CREDS_SECRET).await? {
        let (user, hash, session_secret) = (
            secret_str(&s, "username"),
            secret_str(&s, "password_hash"),
            secret_str(&s, "session_secret"),
        );
        if let (Some(user), Some(hash), Some(session_secret)) = (user, hash, session_secret) {
            return Ok(AuthState::Managed {
                user,
                hash,
                session_secret,
            });
        }
        tracing::warn!("managed credentials secret is malformed; ignoring it");
    }
    Ok(if admin_password().is_some() {
        AuthState::Env
    } else {
        AuthState::FirstRun
    })
}

/// Is the app waiting for the first-run admin account to be created?
pub async fn is_first_run() -> bool {
    matches!(load_state().await, AuthState::FirstRun)
}

fn random_hex(bytes: usize) -> Result<String> {
    use std::io::Read;
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .context("opening /dev/urandom")?
        .read_exact(&mut buf)
        .context("reading entropy")?;
    Ok(hex::encode(buf))
}

/// First-run completion: validate, bcrypt-hash, persist the managed Secret,
/// refresh the cache. Only callable while in FirstRun state.
pub async fn complete_setup(username: &str, password: &str) -> Result<()> {
    if !matches!(load_state().await, AuthState::FirstRun) {
        bail!("setup has already been completed");
    }
    let username = username.trim();
    if username.is_empty() || username.len() > 64 {
        bail!("username must be 1-64 characters");
    }
    if password.len() < 8 {
        bail!("password must be at least 8 characters");
    }
    let hash = bcrypt::hash(password, bcrypt::DEFAULT_COST).context("hashing password")?;
    let session_secret = random_hex(32)?;
    write_credentials(username, hash, session_secret).await
}

/// Persist the managed credentials Secret whole and refresh the cache. The one
/// writer of `veloxsearch-credentials`: the first-run setup and a password
/// change both land here, so the Secret's shape cannot drift between them.
async fn write_credentials(username: &str, hash: String, session_secret: String) -> Result<()> {
    let client = crate::k8s::client().await?;
    let api: Api<Secret> = Api::namespaced(client, crate::k8s::ns());
    let manifest = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": { "name": CREDS_SECRET, "namespace": crate::k8s::ns() },
        "type": "Opaque",
        "stringData": {
            "username": username,
            "password_hash": hash,
            "session_secret": session_secret,
        }
    });
    api.patch(
        CREDS_SECRET,
        &PatchParams::apply("veloxsearch").force(),
        &Patch::Apply(&manifest),
    )
    .await
    .context("persisting credentials secret")?;

    cache_written(AuthState::Managed {
        user: username.to_string(),
        hash,
        session_secret,
    });
    Ok(())
}

/// Longest password bcrypt actually reads: it silently ignores every byte past
/// the 72nd, so a longer one would "work" while only its prefix protects it.
const MAX_PASSWORD_BYTES: usize = 72;

/// The rules a new console password must meet. Pure, so they are unit-tested.
/// The minimum is the one `/setup` enforces; refusing an unchanged password
/// keeps "changed" meaning changed.
pub fn validate_new_password(
    current: &str,
    new: &str,
    confirm: &str,
) -> std::result::Result<(), &'static str> {
    if new != confirm {
        return Err("passwords do not match");
    }
    if new.len() < 8 {
        return Err("password must be at least 8 characters");
    }
    if new.len() > MAX_PASSWORD_BYTES {
        return Err("password must be at most 72 bytes");
    }
    if new == current {
        return Err("the new password is the same as the current one");
    }
    Ok(())
}

/// Why a password change was refused. Every variant but `Internal` is the
/// caller's to fix; `api.rs` maps them onto status codes.
#[derive(Debug)]
pub enum ChangePasswordError {
    /// The credential comes from `VELOX_ADMIN_PASSWORD` (or nothing is set up):
    /// it lives in the install's environment, not in a Secret this process
    /// owns, so it is changed there.
    NotManaged,
    /// The current password (or the session's user) does not match.
    WrongCurrent,
    Invalid(&'static str),
    Internal(anyhow::Error),
}

impl std::fmt::Display for ChangePasswordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotManaged => f.write_str(
                "the admin password is set by VELOX_ADMIN_PASSWORD in the installation's \
                 environment; change it there",
            ),
            Self::WrongCurrent => f.write_str("the current password is incorrect"),
            Self::Invalid(why) => f.write_str(why),
            Self::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

/// Change the managed admin password.
///
/// The session secret is rotated in the same write: every session signed with
/// the old one ends, so a password changed because it leaked also cuts off
/// whoever was using it. That is EVERY console session — tenant cookies (#79)
/// are signed with the same secret, so with multi-tenant auth on, every
/// organization user signs in again too; the UI says so. An open event stream
/// ends at its next tick (`api::sse_events` re-verifies its cookie). The
/// caller mints a fresh cookie with the new secret.
/// Another replica trusts its cached credential for up to `RECHECK_MS`. The
/// ADR-060 profile pseudonyms derive from this secret and change with it, as
/// the profile schema doc already states for a rotation.
pub async fn change_password(
    user: &str,
    current: &str,
    new: &str,
    confirm: &str,
) -> std::result::Result<(), ChangePasswordError> {
    // Read the Secret itself, not the cache, so the current password is checked
    // against what is stored now. (Two changes racing on different replicas are
    // still last-write-wins; the install runs one replica.)
    let state = probe().await.map_err(ChangePasswordError::Internal)?;
    let AuthState::Managed {
        user: owner, hash, ..
    } = state
    else {
        return Err(ChangePasswordError::NotManaged);
    };
    let user_ok = constant_eq(user.as_bytes(), owner.as_bytes());
    if !(user_ok && bcrypt::verify(current, &hash).unwrap_or(false)) {
        return Err(ChangePasswordError::WrongCurrent);
    }
    validate_new_password(current, new, confirm).map_err(ChangePasswordError::Invalid)?;
    let hash = bcrypt::hash(new, bcrypt::DEFAULT_COST)
        .context("hashing password")
        .map_err(ChangePasswordError::Internal)?;
    let session_secret = random_hex(32).map_err(ChangePasswordError::Internal)?;
    write_credentials(&owner, hash, session_secret)
        .await
        .map_err(ChangePasswordError::Internal)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn sign(data: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret().as_bytes()).expect("HMAC key");
    mac.update(data.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut r = 0u8;
    for (x, y) in a.iter().zip(b) {
        r |= x ^ y;
    }
    r == 0
}

pub async fn check_credentials(user: &str, pass: &str) -> bool {
    match load_state().await {
        AuthState::Managed { user: u, hash, .. } => {
            let user_ok = constant_eq(user.as_bytes(), u.as_bytes());
            // bcrypt::verify is constant-time on the hash comparison.
            let pass_ok = bcrypt::verify(pass, &hash).unwrap_or(false);
            user_ok && pass_ok
        }
        AuthState::Env => {
            let user_ok = constant_eq(user.as_bytes(), admin_user().as_bytes());
            let pass_ok = admin_password()
                .map(|p| constant_eq(pass.as_bytes(), p.as_bytes()))
                .unwrap_or(false);
            user_ok && pass_ok
        }
        // FirstRun/Unknown: nothing to log into yet.
        _ => false,
    }
}

/// Who a valid cookie says you are.
///
/// `tenant` is the seam #80 builds ownership enforcement on: a handler that
/// must scope by tenant reads it here rather than trusting anything in the
/// request body. The admin session has no tenant — it is the installation
/// operator, not a member of an org — so `None` means "not tenant-scoped",
/// never "any tenant".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Admin username, or the user's email for a control-plane account.
    pub user: String,
    /// `tenants.id`, present only on a multi-tenant session (#79).
    pub tenant: Option<String>,
}

/// Marks a tenant-carrying token. A v1 token has three colon-separated fields
/// and a v2 token has five, so the two are told apart by shape and no admin
/// username can be mistaken for a version tag.
const TOKEN_V2: &str = "v2";

/// Admin token (unchanged, v1): `user:exp:hexsig`, signed over `user:exp`.
///
/// This is deliberately byte-identical to what shipped before #79: sessions
/// issued by the previous build stay valid across the upgrade, and with the
/// multi-tenant flag off it is the only shape ever minted.
pub fn make_token(user: &str) -> String {
    let data = format!("{user}:{}", now() + SESSION_TTL_SECS);
    let sig = sign(&data);
    format!("{data}:{sig}")
}

/// Tenant token (v2): `v2:user:tenant:exp:hexsig`, signed over everything
/// before the signature.
///
/// The tenant id is INSIDE the signed payload — a cookie whose tenant field
/// was edited fails the HMAC check, so the identity a handler reads is as
/// trustworthy as the session itself. `user` is an email and `tenant` a uuid,
/// neither of which can contain a colon, so the encoding stays unambiguous.
pub fn make_tenant_token(user: &str, tenant: &str) -> String {
    let data = format!("{TOKEN_V2}:{user}:{tenant}:{}", now() + SESSION_TTL_SECS);
    let sig = sign(&data);
    format!("{data}:{sig}")
}

/// Parse and verify a token: signature first, then expiry. `None` for anything
/// malformed, forged or stale — one answer, so a caller cannot accidentally
/// treat "expired" as "almost valid".
pub fn parse_token(token: &str) -> Option<Session> {
    let parts: Vec<&str> = token.split(':').collect();
    let (session, exp, sig) = match parts.as_slice() {
        [user, exp, sig] => (
            Session {
                user: (*user).to_string(),
                tenant: None,
            },
            *exp,
            *sig,
        ),
        [tag, user, tenant, exp, sig] if *tag == TOKEN_V2 => (
            Session {
                user: (*user).to_string(),
                tenant: Some((*tenant).to_string()),
            },
            *exp,
            *sig,
        ),
        _ => return None,
    };
    // The signed payload is everything up to the last field, so re-signing
    // never has to re-derive the format it is checking.
    let signed = &token[..token.len() - sig.len() - 1];
    if !constant_eq(sig.as_bytes(), sign(signed).as_bytes()) {
        return None;
    }
    matches!(exp.parse::<u64>(), Ok(e) if e > now()).then_some(session)
}

pub fn verify_token(token: &str) -> bool {
    parse_token(token).is_some()
}

/// The session carried by a `Cookie` header, if any. The one place cookie
/// splitting is implemented, so the middleware and the handlers cannot drift.
pub fn session_from_cookies(cookie_header: &str) -> Option<Session> {
    let prefix = format!("{COOKIE_NAME}=");
    cookie_header
        .split(';')
        .filter_map(|c| c.trim().strip_prefix(&prefix))
        .find_map(parse_token)
}

pub fn session_cookie(token: &str) -> String {
    let mut c = format!(
        "{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECS}"
    );
    if secure_cookie() {
        c.push_str("; Secure");
    }
    c
}

pub fn clear_cookie() -> String {
    let mut c = format!("{COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if secure_cookie() {
        c.push_str("; Secure");
    }
    c
}

/// Static files served from the SPA bundle (tower-http `ServeDir`). Vite emits
/// everything under `/assets/` plus a handful of root files (favicon, manifest);
/// they all carry an extension, so "the last path segment contains a dot" is a
/// robust catch-all that never matches the extensionless SPA routes (/, /login,
/// /setup, /d/:name).
fn is_asset(path: &str) -> bool {
    path == "/favicon.ico"
        || path.starts_with("/assets/")
        || path.rsplit('/').next().is_some_and(|seg| seg.contains('.'))
}

fn is_public(path: &str) -> bool {
    path == "/login"
        || path == "/api/login"
        // The SPA probes auth state before it can show anything.
        || path == "/api/auth_state"
        || is_tenant_auth_public(path)
        || is_asset(path)
}

/// The self-serve account endpoints (#79). Necessarily unauthenticated — a
/// stranger has no session — so they are opened ONLY while the multi-tenant
/// flag is on. With the flag off the guard does not know these paths exist and
/// they 401/redirect like any other unknown API route, which is what keeps
/// this card shippable on `develop` with no reachable new surface.
fn is_tenant_auth_public(path: &str) -> bool {
    matches!(
        path,
        "/api/signup" | "/api/verify_email" | "/api/request_password_reset" | "/api/reset_password"
    ) && crate::tenants::enabled()
}

/// Paths reachable in first-run mode — ONLY the setup flow (plus the auth probe
/// the SPA uses to discover it IS first-run). Everything else (especially
/// cluster-mutating APIs) stays sealed until an admin exists.
fn is_setup(path: &str) -> bool {
    path == "/setup" || path == "/api/setup_admin" || path == "/api/auth_state" || is_asset(path)
}

fn has_valid_session(req: &Request) -> bool {
    req.headers()
        .get(header::COOKIE)
        .and_then(|c| c.to_str().ok())
        .and_then(session_from_cookies)
        .is_some()
}

/// Where to send a browser that landed on an in-app page without a session.
/// The page it wanted rides along as `?next=` so the SPA can return to it
/// after the login — a deep link into a deployment (an alert, a ticket) must
/// not dead-end on the list. Only a plain in-app path qualifies: the value is
/// echoed into a redirect, so anything with a scheme, a query or a character
/// outside the SPA's own route alphabet is dropped rather than carried.
fn login_redirect(path: &str) -> String {
    let plain = path.starts_with('/')
        && !path.starts_with("//")
        && path != "/"
        && path != "/login"
        && path.len() <= 200
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'/' || b == b'-' || b == b'_');
    if plain {
        format!("/login?next={path}")
    } else {
        "/login".to_string()
    }
}

/// Axum middleware. First-run mode funnels everything to /setup; afterwards,
/// allow public paths and valid sessions, redirect browser navigations to
/// /login (keeping the page they wanted), and reject API calls with 401.
pub async fn auth_guard(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if is_asset(&path) {
        return next.run(req).await;
    }
    if is_first_run().await {
        return if is_setup(&path) {
            next.run(req).await
        } else if path.starts_with("/api/") {
            StatusCode::UNAUTHORIZED.into_response()
        } else {
            Redirect::to("/setup").into_response()
        };
    }
    if path == "/setup" {
        // Setup is done — never show it again.
        return Redirect::to("/").into_response();
    }
    if is_public(&path) || has_valid_session(&req) {
        next.run(req).await
    } else if path.starts_with("/api/") {
        StatusCode::UNAUTHORIZED.into_response()
    } else {
        Redirect::to(&login_redirect(&path)).into_response()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_first_run_verdict_is_rechecked_within_seconds() {
        // A pod that started before the credentials Secret existed must not
        // serve /setup forever.
        assert!(!needs_probe(&AuthState::FirstRun, 0));
        assert!(needs_probe(&AuthState::FirstRun, FIRST_RUN_RECHECK_MS));
        const { assert!(FIRST_RUN_RECHECK_MS <= 5_000) };
    }

    #[test]
    fn known_credentials_are_rechecked_but_not_on_every_request() {
        let managed = AuthState::Managed {
            user: "admin".into(),
            hash: "h".into(),
            session_secret: "s".into(),
        };
        for st in [managed, AuthState::Env] {
            assert!(!needs_probe(&st, RECHECK_MS - 1));
            assert!(needs_probe(&st, RECHECK_MS));
        }
        assert!(needs_probe(&AuthState::Unknown, 0));
    }

    use super::*;

    /// The admin token is the one shape that existed before #79. Sessions
    /// minted by the previous build must still parse after the upgrade, so its
    /// encoding is pinned here rather than merely exercised.
    #[test]
    fn admin_token_shape_is_unchanged_and_carries_no_tenant() {
        let token = make_token("admin");
        assert_eq!(token.split(':').count(), 3, "v1 is user:exp:sig");
        assert!(token.starts_with("admin:"));
        assert_eq!(
            parse_token(&token),
            Some(Session {
                user: "admin".to_string(),
                tenant: None,
            })
        );
    }

    /// The seam #80 builds on: the tenant id comes back out of the cookie.
    #[test]
    fn tenant_token_round_trips_the_tenant_id() {
        let token = make_tenant_token("ops@acme.com", "7f1c2a3e-0000-4000-8000-000000000001");
        assert_eq!(
            parse_token(&token),
            Some(Session {
                user: "ops@acme.com".to_string(),
                tenant: Some("7f1c2a3e-0000-4000-8000-000000000001".to_string()),
            })
        );
    }

    /// The whole reason the tenant lives inside the signed payload: swapping it
    /// for someone else's must invalidate the cookie, not re-scope the session.
    #[test]
    fn editing_the_tenant_field_invalidates_the_token() {
        let token = make_tenant_token("ops@acme.com", "tenant-a");
        let forged = token.replace("tenant-a", "tenant-b");
        assert_ne!(forged, token);
        assert!(
            parse_token(&forged).is_none(),
            "a re-tenanted cookie must not verify"
        );
        // Same for the user field, and for the signature itself.
        assert!(parse_token(&token.replace("ops@", "root@")).is_none());
        assert!(parse_token(&format!("{token}0")).is_none());
    }

    #[test]
    fn expired_tokens_are_refused_in_both_versions() {
        // Signed correctly, but with an expiry in the past.
        let v1 = format!("admin:1:{}", sign("admin:1"));
        assert!(parse_token(&v1).is_none());
        let v2_data = format!("{TOKEN_V2}:ops@acme.com:tenant-a:1");
        let v2 = format!("{v2_data}:{}", sign(&v2_data));
        assert!(parse_token(&v2).is_none());
    }

    #[test]
    fn malformed_tokens_are_refused() {
        for bad in [
            "",
            "admin",
            "admin:123",
            "admin:notanumber:deadbeef",
            // Five fields but not tagged v2 — must not be read as a tenant token.
            "v1:ops@acme.com:tenant-a:99999999999:deadbeef",
        ] {
            assert!(parse_token(bad).is_none(), "{bad:?} must not parse");
        }
    }

    /// Cookie headers carry more than ours; the session must be found among
    /// them and unaffected by neighbours that happen to look token-shaped.
    #[test]
    fn session_is_picked_out_of_a_shared_cookie_header() {
        let token = make_tenant_token("ops@acme.com", "tenant-a");
        let header = format!("theme=dark; {COOKIE_NAME}={token}; other=a:b:c");
        assert_eq!(
            session_from_cookies(&header).map(|s| s.tenant),
            Some(Some("tenant-a".to_string()))
        );
        assert!(session_from_cookies("theme=dark; other=a:b:c").is_none());
        assert!(session_from_cookies(&format!("{COOKIE_NAME}=garbage")).is_none());
    }

    /// The flag is what keeps this card inert on `develop`: with it off the
    /// account endpoints are not public, so the guard treats them like any
    /// other unauthenticated API call.
    #[test]
    fn account_endpoints_are_not_public_while_the_flag_is_off() {
        assert!(!crate::tenants::enabled(), "flag must default to OFF");
        for path in [
            "/api/signup",
            "/api/verify_email",
            "/api/request_password_reset",
            "/api/reset_password",
        ] {
            assert!(
                !is_public(path),
                "{path} must stay sealed with the flag off"
            );
        }
        // The pre-existing public set is untouched either way.
        assert!(is_public("/api/login"));
        assert!(is_public("/api/auth_state"));
        assert!(is_public("/login"));
    }

    #[test]
    fn login_redirect_keeps_a_plain_in_app_path_and_drops_the_rest() {
        assert_eq!(
            login_redirect("/deployments/logs-a1b2/backup"),
            "/login?next=/deployments/logs-a1b2/backup"
        );
        assert_eq!(login_redirect("/capacity"), "/login?next=/capacity");
        // Nothing to come back to.
        assert_eq!(login_redirect("/"), "/login");
        assert_eq!(login_redirect("/login"), "/login");
        // Not an in-app path: a scheme-relative URL, a query, a dot, a space.
        assert_eq!(login_redirect("//evil.example"), "/login");
        assert_eq!(login_redirect("/deployments?x=1"), "/login");
        assert_eq!(login_redirect("/a.b"), "/login");
        assert_eq!(login_redirect("/a b"), "/login");
        assert_eq!(login_redirect(&format!("/{}", "x".repeat(300))), "/login");
    }

    fn managed(secret: &str) -> AuthState {
        AuthState::Managed {
            user: "admin".into(),
            hash: format!("hash-{secret}"),
            session_secret: secret.into(),
        }
    }

    fn secret_of(c: &AuthCache) -> &str {
        match &c.state {
            AuthState::Managed { session_secret, .. } => session_secret,
            _ => "",
        }
    }

    /// A probe that started before a password change and finished after it
    /// read the OLD Secret: caching it would bring the old password and the
    /// old session secret back for another `RECHECK_MS`.
    #[test]
    fn a_probe_older_than_a_write_does_not_overwrite_it() {
        let mut c = AuthCache::new();
        c.store_probed(managed("old"), c.generation, 1);
        let started = c.generation; // a probe starts here...
        c.store_written(managed("new"), 2); // ...the change lands...
        assert!(!c.store_probed(managed("old"), started, 3)); // ...the probe ends
        assert_eq!(secret_of(&c), "new");
        assert_eq!(c.probed_at_ms, 2);
    }

    #[test]
    fn a_probe_with_no_write_in_between_is_cached() {
        let mut c = AuthCache::new();
        let started = c.generation;
        assert!(c.store_probed(managed("s"), started, 7));
        assert_eq!(secret_of(&c), "s");
        assert_eq!(c.probed_at_ms, 7);
    }

    #[test]
    fn new_password_rules() {
        use super::validate_new_password as v;
        assert!(
            v("old-pass1", "short", "short").is_err(),
            "below the /setup minimum"
        );
        assert!(
            v("old-pass1", "new-pass-1", "new-pass-2").is_err(),
            "confirm must match"
        );
        let long = "a".repeat(73);
        assert!(
            v("old-pass1", &long, &long).is_err(),
            "bcrypt truncates past 72 bytes"
        );
        assert!(
            v("old-pass1", "old-pass1", "old-pass1").is_err(),
            "unchanged is not a change"
        );
        assert!(v("old-pass1", "new-pass-1", "new-pass-1").is_ok());
        let max = "b".repeat(72);
        assert!(
            v("old-pass1", &max, &max).is_ok(),
            "72 bytes is the bcrypt limit, inclusive"
        );
    }
}
