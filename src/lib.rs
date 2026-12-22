// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
pub mod api;

/// The log filter when `RUST_LOG` is absent. Upgrades keep the operator's
/// `veloxsearch-env`, so a key may be missing there; the binary's default must
/// then match what `deploy/install.yaml` ships (#128, `install_env`).
pub const DEFAULT_LOG_FILTER: &str = "info";

#[cfg(feature = "ssr")]
pub mod k8s;

#[cfg(feature = "ssr")]
pub mod auth;

// #80: per-request ownership enforcement — the Scope extractor, the Deployment
// capability token every deployment path takes instead of a raw name, and the
// tenant→namespace resolution behind them (ADR-044 layer 1).
#[cfg(feature = "ssr")]
pub mod scope;

#[cfg(feature = "ssr")]
pub mod discovery;

/// Telemetry a cluster ALREADY emits (#65) — the discovery half of the
/// sidecar marriage. Extends `discovery`, never replaces it.
#[cfg(feature = "ssr")]
pub mod telemetry;

#[cfg(feature = "ssr")]
pub mod recipes;

#[cfg(feature = "ssr")]
pub mod agents;

#[cfg(feature = "ssr")]
pub mod integrations;

// ADR-039 runtime catalog client (#75): fetch + verify + install packages from
// the external registry, with a compiled-in bootstrap floor for egress-less
// installs (ADR-047).
#[cfg(feature = "ssr")]
pub mod catalog;

/// Whether this installation has a Velox Mesh, so the console can open the
/// fleet screens or explain how to install one (ADR-068: a separate binary
/// the core never embeds).
#[cfg(feature = "ssr")]
pub mod mesh;

/// The least-privilege OpenSearch account a host agent's collector writes
/// with (ADR-068). Separate from `agents.rs`, which authenticates in-cluster
/// collectors with the admin login: a credential that leaves the cluster must
/// not be able to do anything but append.
#[cfg(feature = "ssr")]
pub mod os_agent_user;

// ADR-053: the OTel observability stack — the second collection option,
// additive to the Fluent Bit recipes above.
#[cfg(feature = "ssr")]
pub mod otel_stack;

// #74 golden gate: registry packages (external veloxsearch-registry repo,
// via VELOX_REGISTRY_PATH — #105) are frozen byte-equivalents of the
// in-binary recipe catalog. Test-only — nothing ships from it.
#[cfg(all(test, feature = "ssr"))]
mod registry_golden;

// #128 / ADR-057: upgrades keep the operator's `veloxsearch-env`, so the
// binary must run on a ConfigMap an older install.yaml created. Test-only.
#[cfg(all(test, feature = "ssr"))]
mod install_env;

#[cfg(feature = "ssr")]
pub mod bootstrap;

// Operator upgrade from Settings, impact report first (#176, ADR-066).
pub mod operator_upgrade;

// #55: which build is serving — compiled-in version + commit, plus the image
// digest and operator image read back from the cluster.
#[cfg(feature = "ssr")]
pub mod build_info;

#[cfg(feature = "ssr")]
pub mod access;

#[cfg(feature = "ssr")]
pub mod profiles;

// ADR-062: the installation's default retention per purpose, and the
// per-deployment value stamped on the CR.
#[cfg(feature = "ssr")]
pub mod retention;

#[cfg(feature = "ssr")]
pub mod metrics;

#[cfg(feature = "ssr")]
pub mod capacity;

// ADR-060: the bounded, derived cluster profile — a read-only capacity export
// with its own DTOs, an allowlist of fields and keyed pseudonyms.
#[cfg(feature = "ssr")]
pub mod profile;

#[cfg(feature = "ssr")]
pub mod db;

// #79 (ADR-041): control-plane accounts on top of the datastore — self-serve
// signup, email verification, password reset, and the tenant a session
// carries. Flag-gated by VELOX_MULTITENANT_AUTH (default OFF).
#[cfg(feature = "ssr")]
pub mod tenants;

// ADR-038's corporate-email denylist, ported server-side so signup and the
// landing page's demo gate agree on who is a qualified user.
#[cfg(feature = "ssr")]
pub mod email_denylist;

// Transactional mail for the account flows above; logs the link when no SMTP
// relay is configured.
#[cfg(feature = "ssr")]
pub mod mail;

// ADR-045 (#56): pure generators for the per-deployment auth provider. No
// cluster calls — MR2 wires the artifacts onto the CR.
#[cfg(feature = "ssr")]
pub mod auth_provider;

// Pre-save reachability probe for the configured provider (ADR-045 MR2).
#[cfg(feature = "ssr")]
pub mod auth_probe;

// ADR-048 (#109): version catalog, upgrade pre-flight and the pure reduction of
// the CR's upgrade reporting. `k8s.rs` does the writes.
#[cfg(feature = "ssr")]
pub mod upgrade;

// ADR-050: what a deployment is doing right now and whether it has settled —
// the predicate that replaces `health == "green"` everywhere.
#[cfg(feature = "ssr")]
pub mod activity;

// #115 (ADR-064): the admin-password reset's gate, its applied-or-not verdict,
// and the backstop that undoes a reset whose securityconfig Job failed.
#[cfg(feature = "ssr")]
pub mod admin_reset;

// ADR-049: pure renderers and rules for the snapshot repository + the scheduled
// snapshot policy. `k8s.rs` owns the writes.
#[cfg(feature = "ssr")]
pub mod snapshot;

// ADR-052: the work a create/save defers until the cluster settles, the record
// of what has actually been applied (kept on the CR, never in memory), and the
// bounded retry schedule. `k8s.rs` owns the writes and runs the applier.
#[cfg(feature = "ssr")]
pub mod provisioning;

// ADR-077: a deployment's OpenSearch node pools as a typed set — parse them off
// the CR, render them back, tell which pool a pod is in. Pure; `k8s.rs` owns
// the writes, and a save carries every pool it does not edit.
#[cfg(feature = "ssr")]
pub mod topology;

// ADR-077 amendment 1: the hot/warm/cold tier rules — lifecycle days, RAM:disk
// ratios, CPU from memory, the dedicated-masters rule. Pure; `topology` builds
// the pools from them and `profiles` the tiered ISM policy.
#[cfg(feature = "ssr")]
pub mod tiers;

// ADR-048 rev. 2: the hourly upstream version check that turns into the
// "Upgrade v3.8.0" tag on a deployment. Suggestion only — the pre-flight and
// the catalog rules are unchanged.
#[cfg(feature = "ssr")]
pub mod version_feed;
