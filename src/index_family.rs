// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! Every index family we install is alias-fronted (ADR-076, #201).
//!
//! ISM's `rollover` action needs `plugins.index_state_management.rollover_alias`
//! on the managed index and a write alias behind it. A collector that writes a
//! concrete index never gets either, so the index sits in `hot` forever and the
//! retention policy never reaches `delete`. The shape here is the one
//! `metrics.rs` already used: a write alias `<name>`, backing indices
//! `<name>-NNNNNN`, and the template carrying `rollover_alias` so every rolled
//! index inherits it.
//!
//! A deployment that predates this has a CONCRETE index called `<name>`, and an
//! alias cannot share its name. [`ensure_write_alias`] converts it in place
//! (write block, `_clone`, one atomic `_aliases` swap), so the collector's
//! `Index <name>` and every Dashboards index pattern stay exactly as they were.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

/// The index setting ISM reads to find the alias it rolls over.
pub const ROLLOVER_ALIAS_SETTING: &str = "plugins.index_state_management.rollover_alias";

/// The first backing index behind a write alias.
pub fn first_index(alias: &str) -> String {
    format!("{alias}-000001")
}

/// Set `rollover_alias` in an index template's `template.settings`, creating
/// the path when the template has none. An existing value is overwritten: the
/// alias is the family's name, never something a package may choose.
pub fn with_rollover_alias(template: &mut Value, alias: &str) {
    if !template.is_object() {
        return;
    }
    let t = &mut template["template"];
    if !t.is_object() {
        *t = json!({});
    }
    let s = &mut t["settings"];
    if !s.is_object() {
        *s = json!({});
    }
    s[ROLLOVER_ALIAS_SETTING] = Value::String(alias.to_string());
}

/// A template for a family whose package ships none: the pattern plus the alias
/// setting, so rolled indices still carry `rollover_alias`.
pub fn bare_template(name: &str) -> Value {
    let mut t = json!({ "index_patterns": [format!("{name}*")] });
    with_rollover_alias(&mut t, name);
    t
}

/// Body of `PUT <alias>-000001`: the write alias, and the setting on the index
/// itself (a template only applies to indices created after it).
pub fn bootstrap_body(alias: &str) -> Value {
    json!({
        "aliases": { alias: { "is_write_index": true } },
        "settings": { ROLLOVER_ALIAS_SETTING: alias },
    })
}

/// Body of `POST <alias>/_clone/<alias>-000001`: the clone must not inherit the
/// write block the source needed for cloning.
pub fn clone_body(alias: &str) -> Value {
    json!({ "settings": { "index.blocks.write": null, ROLLOVER_ALIAS_SETTING: alias } })
}

/// Body of the atomic swap: the legacy concrete index goes away and its name
/// becomes the write alias of the clone, in one cluster-state update — no
/// window in which a collector write would auto-create `<alias>` again.
pub fn swap_body(alias: &str) -> Value {
    json!({ "actions": [
        { "remove_index": { "index": alias } },
        { "add": { "index": first_index(alias), "alias": alias, "is_write_index": true } },
    ]})
}

/// What exists under a name; the input of [`plan`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// `<name>` is already an alias.
    pub alias: bool,
    /// `<name>` is a concrete index (the pre-#201 layout).
    pub concrete: bool,
    /// `<name>-000001` exists.
    pub first: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Already alias-fronted.
    Nothing,
    /// Fresh install: create `<name>-000001` with the write alias.
    Create,
    /// Legacy concrete index: block writes, clone, wait, swap. A leftover
    /// `<name>-000001` next to the concrete index is a partial copy of an
    /// earlier failed attempt (the legacy index kept receiving writes after
    /// it), never trusted: `discard_stale` deletes it first.
    Migrate { discard_stale: bool },
}

pub fn plan(f: Found) -> Plan {
    if f.alias {
        Plan::Nothing
    } else if f.concrete {
        Plan::Migrate {
            discard_stale: f.first,
        }
    } else {
        Plan::Create
    }
}

/// What to do after a failed migration step, from what `<name>` is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// `<name>` is an alias: the swap landed, the response was lost.
    Swapped,
    /// `<name>` is still the concrete legacy index: undo the partial work.
    RollBack,
    /// Unknown or inconsistent: do nothing destructive, report the error.
    Leave,
}

pub fn after_failure(legacy_is_concrete: bool, legacy_is_alias: bool, probe_ok: bool) -> Failure {
    match (probe_ok, legacy_is_alias, legacy_is_concrete) {
        (false, _, _) => Failure::Leave,
        (true, true, _) => Failure::Swapped,
        (true, false, true) => Failure::RollBack,
        (true, false, false) => Failure::Leave,
    }
}

/// How [`ensure_write_alias`] left the family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Present,
    Created,
    Migrated,
}

async fn exists(c: &reqwest::Client, url: String, u: &str, p: &str) -> Result<bool> {
    let r = c
        .head(url)
        .basic_auth(u, Some(p))
        .send()
        .await
        .context("probing OpenSearch")?;
    Ok(r.status().is_success())
}

async fn ok(r: reqwest::RequestBuilder, what: &str) -> Result<()> {
    let r = r.send().await.with_context(|| what.to_string())?;
    let s = r.status();
    if !s.is_success() {
        let body = r.text().await.unwrap_or_default();
        bail!("{what}: HTTP {s}: {body}");
    }
    Ok(())
}

/// Make `name` an alias-fronted family. Idempotent. `base` is the OpenSearch
/// URL, `(u, p)` the admin login.
pub async fn ensure_write_alias(
    c: &reqwest::Client,
    base: &str,
    (u, p): (&str, &str),
    name: &str,
) -> Result<Outcome> {
    let first = first_index(name);
    let alias = c
        .get(format!("{base}/_alias/{name}"))
        .basic_auth(u, Some(p))
        .send()
        .await
        .context("checking the write alias")?
        .status()
        .is_success();
    // A concrete index shadows nothing in `_alias`, so ask for it by name.
    let concrete = !alias && exists(c, format!("{base}/{name}"), u, p).await?;
    let found = Found {
        alias,
        concrete,
        first: !alias && exists(c, format!("{base}/{first}"), u, p).await?,
    };
    match plan(found) {
        Plan::Nothing => Ok(Outcome::Present),
        Plan::Create => {
            ok(
                c.put(format!("{base}/{first}"))
                    .basic_auth(u, Some(p))
                    .json(&bootstrap_body(name)),
                "creating the first backing index",
            )
            .await?;
            Ok(Outcome::Created)
        }
        Plan::Migrate { discard_stale } => {
            let unblock = || async {
                // Best effort: leave the legacy index writable on any failure.
                let _ = c
                    .put(format!("{base}/{name}/_settings"))
                    .basic_auth(u, Some(p))
                    .json(&json!({ "index.blocks.write": null }))
                    .send()
                    .await;
            };
            let drop_first = || async {
                let _ = c
                    .delete(format!("{base}/{first}"))
                    .basic_auth(u, Some(p))
                    .send()
                    .await;
            };
            let r = async {
                if discard_stale {
                    ok(
                        c.delete(format!("{base}/{first}")).basic_auth(u, Some(p)),
                        "discarding a stale clone",
                    )
                    .await?;
                }
                ok(
                    c.put(format!("{base}/{name}/_settings"))
                        .basic_auth(u, Some(p))
                        .json(&json!({ "index.blocks.write": true })),
                    "blocking writes on the legacy index",
                )
                .await?;
                ok(
                    c.post(format!("{base}/{name}/_clone/{first}"))
                        .basic_auth(u, Some(p))
                        .json(&clone_body(name)),
                    "cloning the legacy index",
                )
                .await?;
                let h: Value = c
                    .get(format!(
                        "{base}/_cluster/health/{first}?wait_for_status=yellow&timeout=60s"
                    ))
                    .basic_auth(u, Some(p))
                    .send()
                    .await
                    .context("waiting for the clone")?
                    .json()
                    .await
                    .context("reading cluster health")?;
                if h["timed_out"].as_bool() != Some(false) {
                    bail!("the clone {first} did not become available in 60s");
                }
                ok(
                    c.post(format!("{base}/_aliases"))
                        .basic_auth(u, Some(p))
                        .json(&swap_body(name)),
                    "swapping the legacy index for the write alias",
                )
                .await
            }
            .await;
            if r.is_err() {
                // The swap may have landed with its response lost: ask the
                // cluster what `<name>` is before deleting anything.
                let probe = async {
                    let alias = c
                        .get(format!("{base}/_alias/{name}"))
                        .basic_auth(u, Some(p))
                        .send()
                        .await
                        .ok()?
                        .status()
                        .is_success();
                    let head = exists(c, format!("{base}/{name}"), u, p).await.ok()?;
                    Some((head && !alias, alias))
                }
                .await;
                let (concrete, alias) = probe.unwrap_or_default();
                match after_failure(concrete, alias, probe.is_some()) {
                    Failure::Swapped => return Ok(Outcome::Migrated),
                    Failure::RollBack => {
                        // Back to the pre-migration state: the partial clone
                        // goes first, then the block (the next run's
                        // stale-clone rule covers a failed delete here).
                        drop_first().await;
                        unblock().await;
                    }
                    Failure::Leave => {}
                }
            }
            r.map(|()| Outcome::Migrated)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_carries_rollover_alias() {
        let mut t = json!({ "index_patterns": ["x*"], "template": { "settings": { "index.default_pipeline": "p" } } });
        with_rollover_alias(&mut t, "x");
        assert_eq!(t["template"]["settings"][ROLLOVER_ALIAS_SETTING], "x");
        assert_eq!(t["template"]["settings"]["index.default_pipeline"], "p");
        // No template block at all, and a hostile pre-set value.
        let mut t = json!({ "index_patterns": ["x*"] });
        with_rollover_alias(&mut t, "x");
        assert_eq!(t["template"]["settings"][ROLLOVER_ALIAS_SETTING], "x");
        t["template"]["settings"][ROLLOVER_ALIAS_SETTING] = json!("other");
        with_rollover_alias(&mut t, "x");
        assert_eq!(t["template"]["settings"][ROLLOVER_ALIAS_SETTING], "x");
        assert_eq!(
            bare_template("x")["template"]["settings"][ROLLOVER_ALIAS_SETTING],
            "x"
        );
    }

    #[test]
    fn a_failed_migration_only_rolls_back_a_still_concrete_legacy_index() {
        // the swap landed and its response was lost: keep everything
        assert_eq!(after_failure(false, true, true), Failure::Swapped);
        // still the legacy concrete index: undo
        assert_eq!(after_failure(true, false, true), Failure::RollBack);
        // the probe itself failed: nothing destructive
        assert_eq!(after_failure(true, false, false), Failure::Leave);
        assert_eq!(after_failure(false, true, false), Failure::Leave);
        // neither alias nor concrete: unknown, leave it
        assert_eq!(after_failure(false, false, true), Failure::Leave);
    }

    #[test]
    fn bootstrap_creates_first_index_and_write_alias() {
        assert_eq!(first_index("a"), "a-000001");
        let b = bootstrap_body("a");
        assert_eq!(b["aliases"]["a"]["is_write_index"], true);
        assert_eq!(b["settings"][ROLLOVER_ALIAS_SETTING], "a");
        assert_eq!(plan(Found::default()), Plan::Create);
    }

    #[test]
    fn an_existing_alias_is_left_alone() {
        let f = Found {
            alias: true,
            ..Found::default()
        };
        assert_eq!(plan(f), Plan::Nothing);
    }

    #[test]
    fn a_legacy_concrete_index_is_migrated_in_place() {
        let f = Found {
            concrete: true,
            ..Found::default()
        };
        assert_eq!(
            plan(f),
            Plan::Migrate {
                discard_stale: false
            }
        );
        // A stale `-000001` beside the concrete index (a failed earlier
        // attempt) is discarded and cloned afresh, never swapped in.
        let f = Found {
            concrete: true,
            first: true,
            ..Found::default()
        };
        assert_eq!(
            plan(f),
            Plan::Migrate {
                discard_stale: true
            }
        );
        let s = swap_body("a");
        assert_eq!(s["actions"][0]["remove_index"]["index"], "a");
        assert_eq!(s["actions"][1]["add"]["index"], "a-000001");
        assert_eq!(s["actions"][1]["add"]["alias"], "a");
        assert_eq!(s["actions"][1]["add"]["is_write_index"], true);
        assert!(clone_body("a")["settings"]["index.blocks.write"].is_null());
    }
}
