// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! The hot/warm/cold data-tier rules (ADR-077 amendment 1, issue #291).
//!
//! A tiered deployment keeps fresh indices on fast, memory-rich `nodes` (hot),
//! moves them to `warm` once they stop taking writes, to `cold` once they are
//! rarely read, and deletes them at the end of the last tier. Hot is always
//! there; warm and cold are each optional, but a tiered deployment has at
//! least one of them (hot alone is the untiered deployment). Everything that
//! decides a number lives here, pure: the lifecycle days, how much disk a GB of
//! RAM may carry per tier, the CPU a pool gets from its memory, and when a
//! deployment gets dedicated masters. `topology` builds the pools from these
//! rules, `profiles` the ISM policy, `api` validates a create against them, and
//! the wizard reads the same values from `GET /api/tier_defaults`, so the form
//! and the server cannot disagree.
//!
//! Why these numbers:
//!
//!  * **RAM:disk** — the ratios of the managed offerings' hot/warm/cold
//!    profiles: an OpenSearch node can only keep so many shards' segment
//!    metadata and caches per GB of heap, and the read pattern of each tier
//!    (search-heavy → archive) sets how far that stretches. The maximum is
//!    enforced; there is no minimum (a small disk is only a small deployment).
//!  * **CPU from memory** — CPU follows the same ratio: a hot node indexes and
//!    searches, a cold one mostly sits. `request = memory GB ÷ divisor` with a
//!    500m floor (below that a JVM's GC alone starves the node), and the limit
//!    is twice the request so bursts (merges, recoveries) are not throttled.
//!  * **Minimum nodes 3 / 2 / 2** — an index keeps one replica, and a replica
//!    can only be placed on a second node *of the same tier*; one warm node
//!    would leave every warm index yellow forever. Hot keeps the 3 of ADR-016.
//!  * **Masters above 5 nodes** — the user's rule (ADR-077 decision 6): above
//!    5 OpenSearch nodes, 3 dedicated cluster managers; never 2 (the operator's
//!    restart guard lets the second drop quorum). With the tier minimums a
//!    hot + warm + cold deployment has at least 7 nodes, so it always gets
//!    them; hot + one tier at the minimums is 5 and keeps `cluster_manager`
//!    on hot, and a hot-only create above 5 nodes gets them too.

use serde::Serialize;

use crate::k8s::parse_mem_mib;
use crate::retention;
use crate::topology::PoolKind;

/// A data tier. Each is one node pool; `Hot` is the `nodes` pool every
/// deployment has (ADR-077 rule 1), so an untiered deployment is all-hot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Hot,
    Warm,
    Cold,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Hot, Tier::Warm, Tier::Cold];

    /// The value of the `temp` node attribute, the ISM allocation target and
    /// the wire name.
    pub fn name(self) -> &'static str {
        match self {
            Tier::Hot => "hot",
            Tier::Warm => "warm",
            Tier::Cold => "cold",
        }
    }

    pub fn kind(self) -> PoolKind {
        match self {
            Tier::Hot => PoolKind::Hot,
            Tier::Warm => PoolKind::Warm,
            Tier::Cold => PoolKind::Cold,
        }
    }
}

/// GB of disk per GB of RAM: the default the wizard proposes and the maximum
/// a create accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ratio {
    pub default: u32,
    pub max: u32,
}

pub fn ratio(t: Tier) -> Ratio {
    match t {
        Tier::Hot => Ratio {
            default: 16,
            max: 32,
        },
        Tier::Warm => Ratio {
            default: 128,
            max: 256,
        },
        Tier::Cold => Ratio {
            default: 512,
            max: 1500,
        },
    }
}

/// GB of memory per vCPU of request. Coordinating nodes merge result sets the
/// way hot nodes search, so they share hot's divisor; ML runs models on the
/// CPU, so it gets twice the hot share.
fn gb_per_vcpu(kind: PoolKind) -> u64 {
    match kind {
        PoolKind::Hot | PoolKind::Masters | PoolKind::Coord => 4,
        PoolKind::Warm => 8,
        PoolKind::Cold => 16,
        PoolKind::Ml => 2,
    }
}

/// Below this a JVM's own GC and the operator's sidecars starve the node.
const MIN_CPU_MILLIS: u64 = 500;

/// Millicores as a Kubernetes quantity: whole cores as `"N"` (what the size
/// presets write), else `"Nm"`.
fn cpu_quantity(millis: u64) -> String {
    if millis.is_multiple_of(1000) {
        (millis / 1000).to_string()
    } else {
        format!("{millis}m")
    }
}

/// A CPU quantity (`"2"`, `"1.5"`, `"1500m"`) in millicores.
pub fn parse_cpu_millis(q: &str) -> Option<u64> {
    let q = q.trim();
    let millis = match q.strip_suffix('m') {
        Some(m) => m.parse::<u64>().ok()?,
        None => {
            let v: f64 = q.parse().ok()?;
            if !v.is_finite() || v < 0.0 {
                return None;
            }
            (v * 1000.0).round() as u64
        }
    };
    Some(millis)
}

/// The `(request, limit)` for a CPU request chosen at create: the limit is
/// twice the request, like the derived one. Refused below the floor.
pub fn cpu_from_request(request: &str) -> Result<(String, String), String> {
    let millis = parse_cpu_millis(request)
        .ok_or_else(|| format!("invalid CPU '{request}': use a quantity like 2 or 1500m"))?;
    if millis < MIN_CPU_MILLIS {
        return Err(format!(
            "CPU {request} is below the {MIN_CPU_MILLIS}m minimum a node needs"
        ));
    }
    Ok((cpu_quantity(millis), cpu_quantity(millis * 2)))
}

/// The `(request, limit)` CPU a pool of `kind` gets from its memory. `None`
/// when `memory` is not a quantity (the caller's memory check reports that).
pub fn cpu_for(kind: PoolKind, memory: &str) -> Option<(String, String)> {
    let mib = parse_mem_mib(memory)?;
    let millis = (mib * 1000 / (1024 * gb_per_vcpu(kind))).max(MIN_CPU_MILLIS);
    Some((cpu_quantity(millis), cpu_quantity(millis * 2)))
}

/// Refuse a disk above `memory × max ratio` for the tier.
pub fn disk_check(t: Tier, memory: &str, disk: &str) -> Result<(), String> {
    let name = t.name();
    let mem =
        parse_mem_mib(memory).ok_or_else(|| format!("{name} tier: invalid memory '{memory}'"))?;
    let dsk = parse_mem_mib(disk)
        .ok_or_else(|| format!("{name} tier: invalid disk '{disk}': use a quantity like 64Gi"))?;
    let max = ratio(t).max;
    if dsk > mem * u64::from(max) {
        return Err(format!(
            "{name} tier: disk {disk} is above the 1:{max} RAM:disk maximum for \
             {memory} of memory ({}Gi at most)",
            mem * u64::from(max) / 1024
        ));
    }
    Ok(())
}

/// Pin an index template's indices to the hot tier (sets
/// `template.settings."index.routing.allocation.require.temp"`). For the
/// composable templates velox writes on a tiered deployment: a composable
/// template that matches an index shadows every legacy one, the catch-all
/// hot template included, so each must carry the requirement itself.
pub fn pin_hot(template: &mut serde_json::Value) {
    let Some(obj) = template.as_object_mut() else {
        return;
    };
    let tpl = obj
        .entry("template")
        .or_insert_with(|| serde_json::json!({}));
    if !tpl.is_object() {
        *tpl = serde_json::json!({});
    }
    let settings = tpl
        .as_object_mut()
        .expect("just made an object")
        .entry("settings")
        .or_insert_with(|| serde_json::json!({}));
    if !settings.is_object() {
        *settings = serde_json::json!({});
    }
    settings
        .as_object_mut()
        .expect("just made an object")
        .insert(
            "index.routing.allocation.require.temp".into(),
            serde_json::json!(Tier::Hot.name()),
        );
}

/// The CPU a save writes on a tiered deployment's hot pool: `None` (keep it
/// as read) unless the memory changed, then the CPU that memory derives —
/// the form has no CPU field, and a hot pool resized from 2Gi to 32Gi must
/// not keep 500m.
pub fn hot_cpu_on_save(current_memory: &str, memory: &str) -> Option<(String, String)> {
    if current_memory.trim() == memory.trim() {
        return None;
    }
    cpu_for(PoolKind::Hot, memory)
}

/// The tier rules a save must keep on a tiered deployment's hot pool: its
/// minimum nodes and its RAM:disk maximum (the create checked them; the edit
/// form does not know them).
pub fn hot_save_check(replicas: u32, memory: &str, disk: &str) -> Result<(), String> {
    let min = min_nodes(Tier::Hot);
    if replicas < min {
        return Err(format!(
            "hot tier: at least {min} nodes, so every index keeps a replica on a second \
             node of the tier"
        ));
    }
    disk_check(Tier::Hot, memory, disk)
}

/// The CR annotation that marks a deployment as tiered and carries its
/// lifecycle (ADR-041/062 pattern: the intent lives on the CR, never in
/// memory). Its total is also stamped as the deployment's retention.
pub const ANNOTATION: &str = "veloxsearch.ai/tiers";

/// How many days an index spends in each tier; it is deleted at the end of the
/// last tier present. Hot is always there; warm and cold are each optional,
/// but at least one of them is — hot alone is an untiered deployment (flat
/// ADR-062 retention), not a lifecycle. An absent tier is absent on the wire
/// too, so `GET /api/tier_defaults` and a create name only the tiers they mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Lifecycle {
    pub hot: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold: Option<u32>,
}

impl Lifecycle {
    pub const DEFAULT: Lifecycle = Lifecycle {
        hot: 3,
        warm: Some(7),
        cold: Some(14),
    };

    /// The tiers present, in the order an index walks them, with their days.
    pub fn tiers(&self) -> Vec<(Tier, u32)> {
        [
            (Tier::Hot, Some(self.hot)),
            (Tier::Warm, self.warm),
            (Tier::Cold, self.cold),
        ]
        .into_iter()
        .filter_map(|(t, d)| d.map(|d| (t, d)))
        .collect()
    }

    pub fn total(&self) -> u32 {
        self.tiers()
            .iter()
            .fold(0u32, |acc, (_, d)| acc.saturating_add(*d))
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.warm.is_none() && self.cold.is_none() {
            return Err("add a warm or cold tier: hot alone is not tiered".to_string());
        }
        for (t, d) in self.tiers() {
            if d == 0 {
                return Err(format!(
                    "{} tier: an index spends at least 1 day in each tier",
                    t.name()
                ));
            }
        }
        let total = self.total();
        if total > retention::MAX_DAYS {
            return Err(format!(
                "the tiers add up to {total} days; the retention maximum is {} days",
                retention::MAX_DAYS
            ));
        }
        Ok(())
    }

    /// `hot=3d,warm=7d,cold=14d` (or only the tiers present) — the annotation
    /// value.
    pub fn render(&self) -> String {
        self.tiers()
            .iter()
            .map(|(t, d)| format!("{}={}", t.name(), retention::render_age(*d)))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// The annotation value back. Anything but the keys velox writes, each
    /// once, with hot and at least one of warm/cold, reads as "not tiered" —
    /// the caller then treats the deployment as untiered rather than guessing
    /// a lifecycle.
    pub fn parse(value: &str) -> Option<Lifecycle> {
        let (mut hot, mut warm, mut cold) = (None, None, None);
        for part in value.trim().split(',') {
            let (k, v) = part.split_once('=')?;
            let slot = match k.trim() {
                "hot" => &mut hot,
                "warm" => &mut warm,
                "cold" => &mut cold,
                _ => return None,
            };
            if slot.is_some() {
                return None;
            }
            *slot = Some(retention::parse_age(v)?);
        }
        let l = Lifecycle {
            hot: hot?,
            warm,
            cold,
        };
        l.validate().ok().map(|_| l)
    }
}

/// The fewest nodes a tier may have (one replica needs a second node in it).
pub fn min_nodes(t: Tier) -> u32 {
    match t {
        Tier::Hot => 3,
        Tier::Warm | Tier::Cold => 2,
    }
}

pub const DEDICATED_MASTERS: u32 = 3;
/// Above this many OpenSearch nodes a deployment gets dedicated masters.
pub const MASTERS_ABOVE: u32 = 5;

/// `opensearch_nodes` counts every node of every pool except the dedicated
/// masters themselves; Dashboards is not an OpenSearch node (ADR-077 dec. 6).
pub fn needs_dedicated_masters(opensearch_nodes: u32) -> bool {
    opensearch_nodes > MASTERS_ABOVE
}

/// Dedicated masters hold cluster state only: small heap, small disk. Fixed
/// at create until PR4 makes them editable.
pub const MASTER_MEMORY: &str = "2Gi";
pub const MASTER_DISK: &str = "5Gi";

/// One tier's row of `GET /api/tier_defaults`.
#[derive(Debug, Serialize)]
pub struct TierDefaults {
    pub tier: &'static str,
    pub default_ratio: u32,
    pub max_ratio: u32,
    pub min_nodes: u32,
    pub gb_per_vcpu: u64,
}

#[derive(Debug, Serialize)]
pub struct MasterDefaults {
    pub above: u32,
    pub count: u32,
    pub memory: &'static str,
    pub disk: &'static str,
    pub gb_per_vcpu: u64,
}

/// The `GET /api/tier_defaults` payload: every number the wizard needs to
/// propose and check a tiered create the way the server will.
#[derive(Debug, Serialize)]
pub struct Defaults {
    pub lifecycle: Lifecycle,
    pub max_days: u32,
    pub min_cpu_millis: u64,
    pub tiers: Vec<TierDefaults>,
    pub masters: MasterDefaults,
}

pub fn defaults() -> Defaults {
    Defaults {
        lifecycle: Lifecycle::DEFAULT,
        max_days: retention::MAX_DAYS,
        min_cpu_millis: MIN_CPU_MILLIS,
        tiers: Tier::ALL
            .into_iter()
            .map(|t| TierDefaults {
                tier: t.name(),
                default_ratio: ratio(t).default,
                max_ratio: ratio(t).max,
                min_nodes: min_nodes(t),
                gb_per_vcpu: gb_per_vcpu(t.kind()),
            })
            .collect(),
        masters: MasterDefaults {
            above: MASTERS_ABOVE,
            count: DEDICATED_MASTERS,
            memory: MASTER_MEMORY,
            disk: MASTER_DISK,
            gb_per_vcpu: gb_per_vcpu(PoolKind::Masters),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::PoolKind;

    fn cpu(kind: PoolKind, mem: &str) -> Option<(String, String)> {
        cpu_for(kind, mem)
    }
    fn pair(r: &str, l: &str) -> Option<(String, String)> {
        Some((r.to_string(), l.to_string()))
    }

    #[test]
    fn ratios_are_the_spec_values() {
        assert_eq!(
            ratio(Tier::Hot),
            Ratio {
                default: 16,
                max: 32
            }
        );
        assert_eq!(
            ratio(Tier::Warm),
            Ratio {
                default: 128,
                max: 256
            }
        );
        assert_eq!(
            ratio(Tier::Cold),
            Ratio {
                default: 512,
                max: 1500
            }
        );
    }

    #[test]
    fn cpu_follows_memory_per_kind() {
        assert_eq!(cpu(PoolKind::Hot, "8Gi"), pair("2", "4"));
        assert_eq!(cpu(PoolKind::Warm, "8Gi"), pair("1", "2"));
        assert_eq!(cpu(PoolKind::Cold, "8Gi"), pair("500m", "1"));
        assert_eq!(cpu(PoolKind::Cold, "32Gi"), pair("2", "4"));
        assert_eq!(cpu(PoolKind::Ml, "3Gi"), pair("1500m", "3"));
        assert_eq!(cpu(PoolKind::Masters, "2Gi"), pair("500m", "1"));
        assert_eq!(cpu(PoolKind::Hot, "6Gi"), pair("1500m", "3"));
        assert_eq!(cpu(PoolKind::Hot, "nope"), None);
    }

    #[test]
    fn disk_above_the_maximum_ratio_is_refused() {
        assert!(disk_check(Tier::Hot, "2Gi", "64Gi").is_ok());
        let e = disk_check(Tier::Hot, "2Gi", "65Gi").unwrap_err();
        assert!(e.contains("1:32"), "{e}");
        assert!(disk_check(Tier::Cold, "2Gi", "3000Gi").is_ok());
        assert!(disk_check(Tier::Cold, "2Gi", "3001Gi").is_err());
        assert!(disk_check(Tier::Warm, "2Gi", "1Gi").is_ok());
    }

    #[test]
    fn lifecycle_round_trips_and_validates() {
        assert_eq!(Lifecycle::DEFAULT.render(), "hot=3d,warm=7d,cold=14d");
        assert_eq!(
            Lifecycle::parse("hot=3d,warm=7d,cold=14d"),
            Some(Lifecycle::DEFAULT)
        );
        assert_eq!(Lifecycle::DEFAULT.total(), 24);
        assert!(Lifecycle {
            hot: 0,
            warm: Some(7),
            cold: Some(14)
        }
        .validate()
        .is_err());
        assert!(Lifecycle {
            hot: 3000,
            warm: Some(600),
            cold: Some(51)
        }
        .validate()
        .is_err());
        assert!(Lifecycle::DEFAULT.validate().is_ok());
        assert_eq!(Lifecycle::parse("hot=3d"), None);
        assert_eq!(Lifecycle::parse("garbage"), None);
    }

    #[test]
    fn a_lifecycle_may_skip_warm_or_cold() {
        let hc = Lifecycle {
            hot: 3,
            warm: None,
            cold: Some(14),
        };
        assert_eq!(hc.render(), "hot=3d,cold=14d");
        assert_eq!(Lifecycle::parse("hot=3d,cold=14d"), Some(hc));
        assert_eq!(hc.total(), 17);
        let hw = Lifecycle {
            hot: 3,
            warm: Some(7),
            cold: None,
        };
        assert_eq!(Lifecycle::parse("hot=3d,warm=7d"), Some(hw));
        assert_eq!(hw.tiers(), vec![(Tier::Hot, 3), (Tier::Warm, 7)]);
    }

    #[test]
    fn hot_alone_is_not_a_lifecycle() {
        assert_eq!(Lifecycle::parse("hot=3d"), None);
        let e = Lifecycle {
            hot: 3,
            warm: None,
            cold: None,
        }
        .validate()
        .unwrap_err();
        assert!(e.contains("warm or cold"), "{e}");
    }

    #[test]
    fn absent_tiers_are_absent_on_the_wire() {
        let l: Lifecycle = serde_json::from_str(r#"{"hot":3,"cold":14}"#).unwrap();
        assert_eq!(
            l,
            Lifecycle {
                hot: 3,
                warm: None,
                cold: Some(14)
            }
        );
        assert_eq!(serde_json::to_string(&l).unwrap(), r#"{"hot":3,"cold":14}"#);
        assert!(Lifecycle {
            hot: 3,
            warm: Some(0),
            cold: None
        }
        .validate()
        .is_err());
    }

    #[test]
    fn masters_rule_is_strictly_above_five() {
        assert!(!needs_dedicated_masters(5));
        assert!(needs_dedicated_masters(6));
    }

    #[test]
    fn minimum_nodes_per_tier() {
        assert_eq!(min_nodes(Tier::Hot), 3);
        assert_eq!(min_nodes(Tier::Warm), 2);
        assert_eq!(min_nodes(Tier::Cold), 2);
    }

    #[test]
    fn pin_hot_adds_the_requirement_and_keeps_other_settings() {
        let mut t = serde_json::json!({
            "index_patterns": ["veloxagent-nginx-logs-v1*"],
            "template": { "settings": { "number_of_shards": 1 } }
        });
        pin_hot(&mut t);
        assert_eq!(t["template"]["settings"]["number_of_shards"], 1);
        assert_eq!(
            t["template"]["settings"]["index.routing.allocation.require.temp"],
            "hot"
        );
        let mut bare = serde_json::json!({ "index_patterns": ["x-*"] });
        pin_hot(&mut bare);
        assert_eq!(
            bare["template"]["settings"]["index.routing.allocation.require.temp"],
            "hot"
        );
    }

    /// Review finding: a save that changes a tiered hot pool's memory must
    /// re-derive its CPU; one that does not must keep it as read.
    #[test]
    fn a_tiered_hot_save_re_derives_cpu_only_when_memory_changes() {
        assert_eq!(hot_cpu_on_save("2Gi", "2Gi"), None);
        assert_eq!(
            hot_cpu_on_save("2Gi", "32Gi"),
            Some(("8".to_string(), "16".to_string()))
        );
    }

    /// Review finding: the save path enforced neither the hot minimum nor
    /// its RAM:disk maximum on a tiered deployment.
    #[test]
    fn a_tiered_hot_save_keeps_the_tier_rules() {
        assert!(hot_save_check(3, "1Gi", "32Gi").is_ok());
        let e = hot_save_check(2, "1Gi", "4Gi").unwrap_err();
        assert!(e.contains('3'), "{e}");
        let e = hot_save_check(3, "1Gi", "33Gi").unwrap_err();
        assert!(e.contains("1:32"), "{e}");
    }
}
