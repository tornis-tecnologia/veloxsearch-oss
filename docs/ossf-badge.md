# OpenSSF Best Practices badge — Passing-tier self-assessment

Prepared for the [OpenSSF Best Practices badge](https://www.bestpractices.dev)
([#236](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/236)):
every Passing-tier criterion, our answer, and where the evidence lives in this
repository. A maintainer submits the answers through the badge form — the last
section is that procedure. This is a public self-assessment; a wrong "yes"
would be worse than a gap, so the gaps are stated plainly.

**Answer vocabulary** — the words below map onto the badge form's buttons:

| This doc | The form | Meaning |
| --- | --- | --- |
| **Met** | Met | Satisfied today; the evidence column says where |
| **N/A** | Not applicable | Cannot apply to this software; reason in the row |
| **In flight** | Unmet | Under way in this same effort; issue linked |
| **Unmet** | Unmet | Honest gap, stated with the reason |

**How the tier is scored** (read from the BadgeApp source, not assumed —
`app/models/project.rb`, `WHAT_IS_ENOUGH`/`get_unmet_result`): a criterion
counts toward the badge when it is Met, N/A, or Unmet *with a written
justification* — and a plain Unmet counts only for SUGGESTED criteria. Every
criterion at the tier must count. In this assessment every MUST is Met or
N/A; the Unmet and In-flight rows are all SUGGESTED, so the Passing tier is
submittable as it stands.

**Criteria source.** The criteria and their wording below come from the live
canonical source, not from memory: `criteria/criteria.yml` (level `'0'`,
67 active criteria) and `config/locales/en.yml` of
[ossf/best-practices-badge@880f1cb9](https://github.com/ossf/best-practices-badge/tree/880f1cb943a815f4418980391360d47e707321fa)
(2026-06-25) — the same files the site loads. `bestpractices.dev/criteria.json`
rejects non-browser clients (HTTP 406), which is why the repository is cited.

**Live checks** (issue window, releases, advisories, HTTPS) were run on
2026-12-02; rows that depend on them say so, and the commands to re-derive
them are in [Keeping this honest](#keeping-this-honest) below.

## Summary

| Answer | Count | Which |
| --- | --- | --- |
| Met | 61 | all 43 MUST criteria except the two N/A below, and most SHOULD/SUGGESTED |
| N/A | 3 | `release_notes_vulns`, `dynamic_analysis_unsafe`, `dynamic_analysis_fixed` |
| In flight (SUGGESTED) | 1 | `static_analysis_common_vulnerabilities` — CodeQL, [#233](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/233) |
| Unmet (SUGGESTED) | 2 | `test_most`, `dynamic_analysis` |

Work from this same effort that will upgrade rows when it lands:
[SAST/CodeQL #233 / PR #245](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/233)
(→ `static_analysis*`),
[signed release assets #232 / PR #247](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/232)
(hardens `delivery_mitm`/`delivery_unsigned` further),
[DCO enforcement in CI #234 / PR #244](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/234)
(the DCO rule `contribution` cites already exists in CONTRIBUTING.md; this
makes CI enforce it), and
[REUSE #235](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/235)
(formalises what `license_location` already shows).

## Basics

### Basic project website content

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `description_good` | Site succinctly says what the software does | **Met** | `README.md` (what VeloxSearch is, first paragraph); [get.veloxsearch.ai](https://get.veloxsearch.ai) |
| `interact` | Site says how to obtain, give feedback, contribute | **Met** | `README.md` (Install, Community & support, Contributing); `SUPPORT.md` |
| `contribution` | Contribution process explained (PRs used?) | **Met** | `CONTRIBUTING.md` § *Making a change* — branch from `develop`, one concern per PR, DCO sign-off; `.github/PULL_REQUEST_TEMPLATE.md` |
| `contribution_requirements` | Requirements for acceptable contributions | **Met** | `CONTRIBUTING.md` § *Code conventions* (fmt/clippy clean, SPDX headers, comments explain *why*, dependency justification) and § *Developer Certificate of Origin* |

### FLOSS license

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `floss_license` | Software released as FLOSS | **Met** | `LICENSE` (GNU AGPL-3.0-only); `README.md` § *License* |
| `floss_license_osi` | License OSI-approved | **Met** | AGPL-3.0 is on the [OSI list](https://opensource.org/licenses/AGPL-3.0) |
| `license_location` | License posted in a standard location | **Met** | `LICENSE` and `NOTICE` at the repository root; every source file carries `SPDX-License-Identifier: AGPL-3.0-only`, enforced by `.github/scripts/check-headers.sh` in CI; `Cargo.toml` `license` field. REUSE formalisation in flight: [#235](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/235) |

### Documentation

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `documentation_basics` | Basic documentation provided | **Met** | `docs/` corpus — `INSTALL.md`, `REQUIREMENTS.md`, `ARCHITECTURE.md`, `DEVELOPMENT.md`, `SECRETS.md`, `ROADMAP.md` — plus the [user guide](https://get.veloxsearch.ai/docs/en) |
| `documentation_interface` | External interface (input/output) documented | **Met** — with a caveat stated plainly | Every externally-usable interface is documented: the web UI end to end ([user guide](https://get.veloxsearch.ai/docs/en), including troubleshooting), the `velox` CLI (`docs/INSTALLER.md`), `install.sh` (`docs/INSTALL.md`), the manifest and every env var (`docs/INSTALL.md`, `docs/SECRETS.md`). The console's JSON API is session-authenticated SPA plumbing, explicitly **not** offered as a public API (`docs/COMPARISON.md` says so); the endpoints that are contracted are specified in ADRs (e.g. `docs/adr/ADR-060-cluster-profile-export.md`, `docs/adr/ADR-066-operator-upgrade-from-settings.md`) |

### Other

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `sites_https` | Site, repository and download URLs support HTTPS | **Met** | [github.com/tornis-tecnologia/veloxsearch-oss](https://github.com/tornis-tecnologia/veloxsearch-oss) and [get.veloxsearch.ai](https://get.veloxsearch.ai) over TLS (checked 2026-12-02); release downloads are `https://github.com/.../releases/download/...` |
| `discussion` | Searchable, URL-addressable discussion mechanism | **Met** | [GitHub Discussions](https://github.com/tornis-tecnologia/veloxsearch-oss/discussions) plus issue/PR threads — public, searchable, no proprietary client |
| `english` | Documentation in English, English bug reports accepted | **Met** | English docs are canonical (`README.md`, `CONTRIBUTING.md`, `docs/`); pt-BR and es mirrors; `SUPPORT.md` accepts reports in pt, en or es |
| `maintained` | Project is maintained | **Met** | 21 releases from v0.8.0 (2026-08-24) to v0.16.1 (2026-12-01); `CHANGELOG.md`; CI runs on every PR |

## Change Control

### Public version-controlled source repository

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `repo_public` | Publicly readable version-controlled repo with URL | **Met** | The GitHub repository itself |
| `repo_track` | Repo tracks what, who, when | **Met** | Git history — every commit records author and date |
| `repo_interim` | Interim versions available between releases | **Met** | `develop` integration branch plus per-change feature branches; releases are promotion PRs from `develop` (`.github/workflows/release.yml`, `CONTRIBUTING.md` § *Branch model*) |
| `repo_distributed` | Common distributed VCS (e.g. git) | **Met** | git |

### Unique version numbering

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `version_unique` | Unique version identifier per release | **Met** | `vX.Y.Z` tags; CI enforces that `deploy/install.yaml` pins exactly the `Cargo.toml` version (`.github/workflows/ci.yml`, job `manifest-version`) |
| `version_semver` | SemVer or CalVer format | **Met**, with the pre-1.0 caveat stated | Releases are `0.major.minor[-patch]`; `GOVERNANCE.md` § *Releases* and `CHANGELOG.md` say minor versions may carry breaking changes before 1.0, called out explicitly |
| `version_tags` | Each release identified in the VCS | **Met** | `release.yml` creates tag `v$version` at the released commit (`target_commitish`) |

### Release notes

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `release_notes` | Human-readable release notes per release | **Met** | `CHANGELOG.md` (Keep a Changelog); the GitHub release notes are extracted from it and prepended with the upgrade impact — `.github/workflows/release.yml`, jobs `release` → *Extract the changelog section*, *State the upgrade impact* |
| `release_notes_vulns` | Notes identify publicly known vulns fixed in the release | **N/A** | No publicly known run-time vulnerability has been fixed in any release to date — zero advisories exist (checked 2026-12-02). The criterion's own text: choose N/A when there have been no publicly known vulnerabilities. When one exists, `SECURITY.md`'s advisory process feeds the `CHANGELOG.md` entry |

## Reporting

### Bug-reporting process

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `report_process` | Process for users to submit bug reports | **Met** | `SUPPORT.md`; structured issue forms — `.github/ISSUE_TEMPLATE/bug_report.yml`, `install_report.yml` |
| `report_tracker` | Issue tracker used | **Met** | GitHub Issues (labelled, triaged — `bug_report.yml` applies `needs-triage`) |
| `report_responses` | Majority of bug reports in the last 2–12 months acknowledged | **Met** (live check, 2026-12-02) | All 43 issues in the 2–12 month window are closed; 16 carry explicit discussion, and the rest were closed by commits/PRs referencing them (verified on a sample: #141, #134, #104, #46). A fix is a stronger acknowledgement than a comment — re-derive with the command in [Keeping this honest](#keeping-this-honest) |
| `enhancement_responses` | Majority of enhancement requests responded to | **Met** | Same window: feature requests were shipped or answered (e.g. #22 roadmap discussion, #20 Spanish UI — shipped); `SUPPORT.md` commits to first triage within three business days |
| `report_archive` | Publicly available archive of reports and responses | **Met** | GitHub Issues and Discussions — public, searchable, URL-addressable |

### Vulnerability report process

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `vulnerability_report_process` | Vulnerability reporting process published | **Met** | `SECURITY.md` — private GitHub Security Advisory, email fallback with `SECURITY` in the subject |
| `vulnerability_report_private` | Reports can be made privately | **Met** | [GitHub Security Advisories](https://github.com/tornis-tecnologia/veloxsearch-oss/security/advisories/new) — private over HTTPS |
| `vulnerability_report_response` | Commitment to respond to vulnerability reports | **Met** | `SECURITY.md` § *What to expect*: acknowledgement ≤ 5 business days, initial assessment ≤ 10, fix plan with the assessment, coordinated disclosure |

## Quality

### Working build system

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `build` | Working build system | **Met** | `cargo build` (control plane), `frontend/` `npm run build`, `deploy/Dockerfile`; all exercised in CI (`.github/workflows/ci.yml` jobs `rust`, `frontend`, `image`) and documented in `CONTRIBUTING.md`, `docs/DEVELOPMENT.md` |
| `build_common_tools` | Buildable with common tools | **Met** | cargo, npm, Docker — nothing bespoke |
| `build_floss_tools` | Buildable with FLOSS tools only | **Met** | rustc/cargo, Node/npm, Docker — all FLOSS |

### Automated test suite

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `test` | Automated test suite, publicly released as FLOSS, documented how to run | **Met** | Inline `#[cfg(test)]` suites in 35 of 42 `src/` modules plus the `veloxagent/` workspace's own suites; Python acceptance scripts in `tests/`; how to run them: `CONTRIBUTING.md`, `docs/DEVELOPMENT.md`, `.github/workflows/ci.yml` |
| `test_invocation` | Suite invocable in a standard way for the language | **Met** | `cargo test` |
| `test_most` | Majority of functionality covered by tests | **Unmet** | Coverage is not measured, so no claim is made. The suites are broad (inline unit + Postgres-gated integration + registry golden tests + CI minikube smoke), but "broad" is not a number; a coverage measurement would turn this row into a claim |
| `test_continuous_integration` | Tests run in CI | **Met** | `.github/workflows/ci.yml` job `rust`: `cargo test --all-targets`, plus the `#[ignore]`d Postgres-dependent tests against a live service |

### New functionality testing

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `test_policy` | Policy: tests added as major new functionality is added | **Met** | House rule in `CONTRIBUTING.md` § *Code conventions* — tests live inline in the module they test — and the PR checklist requires `cargo test` green; the criterion accepts an informal policy |
| `tests_are_added` | Evidence the policy was followed in recent major changes | **Met** | The newest majors ship with their tests: 0.15 Velox Mesh/Agent — `src/mesh.rs` (15 test fns), the `veloxagent/` workspace with its own CI job; `src/otel_stack.rs` (41), `src/upgrade.rs` (16), `src/tenants.rs` (18) |
| `tests_documented_added` | How to run the tests documented | **Met** | `docs/DEVELOPMENT.md` — the local loop, including the Postgres- and registry-gated tests |

### Warning flags

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `warnings` | Build without serious warnings | **Met** | `RUSTFLAGS: "-D warnings"` and `cargo clippy --all-targets -- -D warnings` in CI (`.github/workflows/ci.yml` env + job `rust`) — a warning is a build failure, so none can accumulate |
| `warnings_fixed` | Warnings fixed promptly | **Met** | Same mechanism: a PR with a warning cannot merge, so the answer to "how fast are they fixed" is "before they land" |
| `warnings_strict` | Maximally strict with warnings | **Met** | Global `-D warnings` plus clippy on all targets. Honest scope: clippy's default lint set, not `clippy::pedantic`; deny-by-default on everything that is enabled |

## Security

### Secure development knowledge

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `know_secure_design` | At least one primary developer knows how to design secure software | **Met** | The corpus the project itself produced: `SECURITY.md`'s threat model; `CONTRIBUTING.md`'s two load-bearing security conventions (ownership enforced by the type system, anti-enumeration by construction); the ADR trail under `docs/adr/`. `MAINTAINERS.md` names the primary developer |
| `know_common_errors` | A primary developer knows the common error classes for this kind of software | **Met** | `SECURITY.md` enumerates them for this domain: signature-verification bypass, token-set escape, enumeration, RBAC creep, credential leakage, MITM, dev-default secrets — each with what counts as a finding |

### Use basic good cryptographic practices

The control plane is an application that *calls* cryptography; it implements none of its own.

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `crypto_published` | Only published, expert-reviewed algorithms by default | **Met** | TLS (rustls + aws-lc-rs, process-wide — `Cargo.toml`, `src/main.rs`), SHA-256 (`sha2`), HMAC-SHA256 session cookies (`src/auth.rs`), ed25519 package signatures (aws-lc-rs, `src/catalog.rs`), bcrypt password hashing |
| `crypto_call` | Non-crypto application only *calls* crypto libraries | **Met** | `rustls`/`aws-lc-rs`, `bcrypt`, `sha2`, `getrandom` — no hand-rolled primitives anywhere in `src/` |
| `crypto_floss` | All crypto functionality implementable with FLOSS | **Met** | aws-lc-rs (Apache-2.0/ISC), rustls (Apache-2.0/ISC/MIT), bcrypt/sha2/getrandom (MIT/Apache-2.0) — all inside `deny.toml`'s license allowlist |
| `crypto_keylength` | Default keylengths meet the NIST 2030 minimums | **Met** | Defaults: TLS 1.3 AES-128/256-GCM and X25519, ed25519, SHA-256 — all above the 112/224-bit floors. Weaker suites are not a configuration of this software: the TLS policy is rustls's fixed set |
| `crypto_working` | No broken algorithms (MD4, MD5, DES…) by default | **Met** | The rustls/aws-lc-rs default set contains none of them |
| `crypto_weaknesses` | No algorithms with known serious weaknesses | **Met** | rustls's supported set excludes RC4/3DES; TLS 1.2 is ECDHE-only |
| `crypto_pfs` | Perfect forward secrecy for key agreement | **Met** | TLS 1.3 is PFS-always; rustls's TLS 1.2 requires ECDHE (no static RSA) |
| `crypto_password_storage` | Passwords stored as iterated, salted hashes (bcrypt-class) | **Met** | `bcrypt::hash(password, DEFAULT_COST)` — per-user salt, key stretching — for the admin account (`src/auth.rs`) and tenant accounts (`src/tenants.rs`, `DUMMY_HASH` timing equalisation); documented as "bcrypt hash plus a session secret" in the user guide |
| `crypto_random` | Keys and nonces from a CSPRNG | **Met** | `getrandom` (OS CSPRNG) generates per-cluster admin passwords — `Cargo.toml` names it "OS CSPRNG for per-cluster admin password generation (security: no hardcoded default)"; the managed path generates and persists the session secret (`src/auth.rs`) |

### Secured delivery against man-in-the-middle (MITM) attacks

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `delivery_mitm` | Delivery counters MITM (https or ssh+scp) | **Met** | Everything users fetch is HTTPS: release assets on github.com, `https://get.veloxsearch.ai/install.sh` and `/install.yml` (README § *Install*); the container image via Docker Hub over TLS |
| `delivery_unsigned` | No hash over plain http used without a signature | **Met** | No plain-http retrieval anywhere; the image is cosign-signed (keyless, Rekor — `release.yml` job `publish`) and every release ships `SHA256SUMS`. Signing the checksums/assets themselves is in flight: [#232 / PR #247](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/232) |

### Publicly known vulnerabilities fixed

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `vulnerabilities_fixed_60_days` | No unpatched medium+ vuln publicly known > 60 days | **Met** (live check, 2026-12-02) | Zero published advisories against the project. The standing gate: `cargo deny check` advisories in CI (`deny.toml` — `yanked = "deny"`, and an advisory with no fix must be a visible, reasoned `ignore` entry to ship at all) plus monthly Dependabot |
| `vulnerabilities_critical_fixed` | Critical vulns fixed rapidly | **Met** | Same evidence; `SECURITY.md` commits to a fix-or-mitigation plan with the initial assessment |

### Other security issues

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `no_leaked_credentials` | No valid private credential leaked in the public repo | **Met** | No known leaks; the registry signing key is documented as never entering the repository or the image (`SECURITY.md`, `keys/README.md`); GitHub secret scanning runs on the public repository |

## Analysis

### Static code analysis

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `static_analysis` | At least one static analysis tool beyond compiler warnings, applied before each release | **Met** | clippy (`cargo clippy --all-targets -D warnings` — a linter with its own lint set beyond rustc's warnings) and cargo-deny (advisories, licenses, bans, sources) run on every PR and every `develop` push; every release is a PR that passed them, and the release `verify` job re-runs clippy at the release commit. Dedicated taint-style SAST is in flight: [#233 / PR #245](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/233) |
| `static_analysis_common_vulnerabilities` | A tool looks for common vulnerability classes | **In flight** | CodeQL (rust + javascript), with vulnerability rule sets — [#233](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/233), [PR #245](https://github.com/tornis-tecnologia/veloxsearch-oss/pull/245). SUGGESTED, so this does not block the tier |
| `static_analysis_fixed` | Medium+ findings from static analysis fixed in a timely way | **Met** | No medium+ finding has been confirmed to date; the gates make an unaddressed finding unmergeable (`-D warnings`, cargo-deny). The three `deny.toml` advisory ignores are visible, reasoned decisions — unfixable upstream, not exploitable in our graph — each with its exit named |
| `static_analysis_often` | Analysis on every commit or at least daily | **Met** | Every pull request and every `develop` push — per change, which is stricter than daily |

### Dynamic code analysis

| Criterion | Requirement (short) | Answer | Evidence |
| --- | --- | --- | --- |
| `dynamic_analysis` | A dynamic analysis tool (fuzzing, scanner, or ≥80% coverage suite) applied before major releases | **Unmet** | No fuzzing or coverage-measured dynamic analysis today. The minikube smoke lane (`.github/workflows/ci.yml` job `smoke`) is genuine runtime verification of the released artifact, but it does not vary inputs looking for failure classes — claimed honestly as not meeting the criterion |
| `dynamic_analysis_unsafe` | Memory-unsafe language parts get dynamic analysis | **N/A** | The project's own sources are Rust, JS and Python — no C/C++; memory safety is the language's job here |
| `dynamic_analysis_enable_assertions` | A dynamic-analysis configuration enables many assertions | **Met** | `cargo test` runs in the test profile, which enables debug assertions by default; the inline suites assert heavily |
| `dynamic_analysis_fixed` | Medium+ findings from dynamic analysis fixed in a timely way | **N/A** | No dynamic analysis tool has been run, so none has found anything — the criterion's own guidance for this case is N/A |

## URLs the form will ask for

Eight criteria require a URL in the justification (`met_url_required`). These
are the paste-ready ones — `main` URLs, since that is what the public reads:

| Criterion | URL |
| --- | --- |
| `contribution` | https://github.com/tornis-tecnologia/veloxsearch-oss/blob/main/CONTRIBUTING.md |
| `contribution_requirements` | https://github.com/tornis-tecnologia/veloxsearch-oss/blob/main/CONTRIBUTING.md#code-conventions |
| `license_location` | https://github.com/tornis-tecnologia/veloxsearch-oss/blob/main/LICENSE |
| `release_notes` | https://github.com/tornis-tecnologia/veloxsearch-oss/blob/main/CHANGELOG.md |
| `report_process` | https://github.com/tornis-tecnologia/veloxsearch-oss/blob/main/SUPPORT.md |
| `report_archive` | https://github.com/tornis-tecnologia/veloxsearch-oss/issues |
| `vulnerability_report_process` | https://github.com/tornis-tecnologia/veloxsearch-oss/blob/main/SECURITY.md |
| `vulnerability_report_private` | https://github.com/tornis-tecnologia/veloxsearch-oss/security/advisories/new |

## How to submit

Submission is a maintainer act — the form needs a human GitHub login, which is
why this document exists: everything else is prepared here.

1. Log in at <https://www.bestpractices.dev> with the GitHub account (a
   maintainer — `MAINTAINERS.md`).
2. **Add** the project and paste the repository URL
   (`https://github.com/tornis-tecnologia/veloxsearch-oss`). The badge app
   autofills what it can from GitHub; disagree with its guesses where this
   document does.
3. Work the Passing level question by question; the tables above are in the
   form's own order. For each row: the radio button from the *Answer* column,
   the evidence path or URL from the *Evidence* column as the justification,
   and the paste-ready URLs from the previous section where the form demands
   one. The three N/A rows need their reason typed in — it is in the row.
4. The live percentage must reach 100% at the Passing level; with every MUST
   Met or N/A and the SUGGESTED gaps marked Unmet (they count), it will.
5. When the badge is earned, add it to `README.md` next to the Scorecard badge
   (the image URL is on the project's badge page), and close
   [#236](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/236).

## Keeping this honest

This document is a snapshot. Rows that cite live checks were true on
2026-12-02; re-derive them before submitting or whenever the badge goes stale:

```sh
# Bug reports in the last 2–12 months (report_responses / enhancement_responses)
#   — today's window is 2025-12-02..2026-10-02; move both dates with the calendar
curl -s "https://api.github.com/search/issues?q=repo:tornis-tecnologia/veloxsearch-oss+is:issue+created:2025-12-02..2026-10-02" \
  | jq '.total_count, ([.items[] | select(.comments > 0)] | length)'

# Published security advisories (release_notes_vulns, vulnerabilities_fixed_60_days)
curl -s https://api.github.com/repos/tornis-tecnologia/veloxsearch-oss/security-advisories | jq 'length'

# The criteria themselves, from the canonical source
curl -s https://raw.githubusercontent.com/ossf/best-practices-badge/main/criteria/criteria.yml
```

The in-flight rows will flip when their PRs merge — re-read those rows after
[#233](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/233),
[#232](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/232),
[#234](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/234) and
[#235](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/235) land,
and update this file in the same breath, not later.
