# Console admin password change Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The installation admin changes the console password from Settings.

**Architecture:** A pure validator plus a write in `auth.rs` (verify current, bcrypt new, rotate `session_secret`, patch `veloxsearch-credentials`), one `AdminOnly` handler in `api.rs` that answers with a fresh session cookie, and an "Account" block in `views_settings.jsx`.

**Tech Stack:** Rust (axum, kube, bcrypt 0.19), React 19.

**Spec:** `docs/superpowers/specs/2026-12-18-topology-and-admin-password-design.md` (section "Console admin password").

## Global Constraints

- Two-line licence header on any new file.
- Every `/api` path needs a `api::ROUTES` entry or startup panics.
- UI strings only in `i18n.jsx`, pt + en + es.
- API errors: 400 for validation and wrong current password (a 401 would read as "session gone" to the SPA), 500 for the cluster write.
- Minimum 8 characters (same as `/setup`); maximum 72 bytes (bcrypt silently truncates beyond).

## Review Focus

1. Env credentials (`VELOX_ADMIN_PASSWORD`, no managed Secret) — the change is refused with a message saying where the password lives; nothing is written.
2. A tenant session (multi-tenant flag on) — 404 from `require_admin`, like every AdminOnly route.
3. Wrong current password — 400, the Secret is not touched.
4. New password equal to the current one — refused (400), so "changed" always means changed.
5. After a change the caller stays logged in (new cookie signed with the new secret) while any other open session is logged out.

---

### Task 1: Backend — validation, write, endpoint

**Files:**
- Modify: `src/auth.rs` (new fns after `complete_setup`; tests in its `mod tests`)
- Modify: `src/api.rs` (DTO next to `SetupReq`, handler after `setup_admin`, `ROUTES` row in auth/account group, `.route(...)` next to `setup_admin`)

**Interfaces:**
- Produces: `pub fn validate_new_password(current: &str, new: &str, confirm: &str) -> Result<(), &'static str>`; `pub enum ChangePasswordError { NotManaged, WrongCurrent, Invalid(&'static str), Internal(anyhow::Error) }`; `pub async fn change_password(user: &str, current: &str, new: &str, confirm: &str) -> Result<(), ChangePasswordError>`; `POST /api/change_password` body `{current, password, confirm}` → 200 + `Set-Cookie`.

- [ ] **Step 1: Failing tests** in `auth.rs`: `new_password_rules` — `validate_new_password("old-pass1","short","short")` is Err; mismatch confirm Err; `"a"*73` Err; same as current Err; `("old-pass1","new-pass-1","new-pass-1")` Ok. In `api.rs` tests: `change_password_route_is_admin_only` — the ROUTES row for `/change_password` has `AdminOnly`.
- [ ] **Step 2:** `cargo test new_password_rules change_password_route` — FAIL (not defined).
- [ ] **Step 3:** Implement. `change_password`: `load_state()`; `Env`/other non-Managed → `NotManaged`; user mismatch or `bcrypt::verify` false → `WrongCurrent`; validate; hash; `random_hex(32)` new session secret; server-side apply the Secret with the same three keys and field manager as `complete_setup`; `cache_state(Managed{..})`. Handler: `scope.require_admin()?`, session user from cookie, map errors (NotManaged/WrongCurrent/Invalid → 400, Internal → 500), on Ok `cookie_response(session_cookie(&make_token(&user)))`.
- [ ] **Step 4:** `cargo test` (all) and `cargo clippy --all-targets -- -D warnings` — PASS.
- [ ] **Step 5:** Commit `feat(auth): let the console admin change their password`.

### Task 2: Frontend — Account block in Settings

**Files:**
- Modify: `frontend/api.jsx` (`changePassword(current, password, confirm)` next to `setupAdmin`)
- Modify: `frontend/views_settings.jsx` (`AccountBlock`, first `FormSection` for `!isTenant`, testid `set-account`)
- Modify: `frontend/i18n.jsx` (keys `set_h_account`, `set_d_account`, `acct_current`, `acct_new`, `acct_confirm`, `acct_submit`, `acct_done`, `acct_mismatch`, `acct_short` in pt/en/es)

- [ ] **Step 1:** Three password fields + submit; client-side checks mirror the server (≥ 8, confirm matches) and disable submit; on success clear fields and toast `acct_done`; on error toast the server message.
- [ ] **Step 2:** `cd frontend && npm run build` — PASS, no warnings about missing keys.
- [ ] **Step 3:** Commit `feat(settings): account section to change the admin password`.

### Task 3: Live check

- [ ] Run against the local k3s core (see the local k3s loop): change the password, confirm the old one fails at `/api/login`, the new one works, and a second browser session was logged out. Then open the PR against `develop`.
