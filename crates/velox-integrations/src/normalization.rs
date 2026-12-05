// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! Event normalization (registry spec §16, decisions 18–29): the contract a
//! Spec 2.0 stream opts into with `schema: {family, ocsf_classes}`.
//!
//! Two families, one per stream. `otel` documents are the OpenTelemetry log
//! model in the shape of Data Prepper's "standard" `logs-otel-v1` template
//! (semconv 1.45.0), so file logs collected by the agent and OTLP logs that
//! arrive through Data Prepper answer to the same field names. `ocsf`
//! documents are native OCSF 1.10.0 events. No ECS: the vocabularies are the
//! two open standards, generated from their sources by the registry.
//!
//! This module is pure — names, the vendored base and the correlation
//! aliases. The compilers ([`velox_policy`]'s `compile2` / `backend2`) turn it
//! into Fluent Bit and OpenSearch objects, and the registry's
//! `scripts/render.py` (with `normlib.py`) is the executable spec both are
//! gated against.
//!
//! The base — one component template per family/class and one final pipeline
//! per family — is vendored by `.github/scripts/vendor-normalization.sh`
//! ([`crate::spec2_base`]). No package carries it and the registry does not
//! sign it, so it ships inside the binary, like the plugin catalogue: a
//! compromised registry cannot change the mapping of every data stream.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// The only namespace of a Velox data stream (decision 29): `<type>-<dataset>-default`.
pub const NAMESPACE: &str = "default";

/// Who normalized the record: `instrumentationScope.name` (otel) and
/// `metadata.product.vendor_name` (ocsf) say VeloxSearch packages did.
pub const VENDOR_NAME: &str = "VeloxSearch";

/// The agent-side identity references the compiler stamps on normalized
/// records (spec §16.4); the agent exports both before starting Fluent Bit.
pub const HOST_NAME_ENV: &str = "VELOX_HOST_NAME";
pub const OS_TYPE_ENV: &str = "VELOX_OS_TYPE";
pub const HOST_NAME_REF: &str = "${VELOX_HOST_NAME}";
pub const OS_TYPE_REF: &str = "${VELOX_OS_TYPE}";

/// What the collector account may write besides `veloxagent-*` (amendment
/// to ADR-070): every normalized data stream and its backing indices, as ONE
/// static regex (OpenSearch security reads `/…/` as a Java regex, matched
/// whole). Static on purpose — a grant computed from the installed streams
/// would be a union the role module refuses, and Spec 2.0 has no backend
/// teardown to shrink it. The dataset's dot and the fixed `default` namespace
/// keep third parties out: Data Prepper's `logs-otel-v1-*` has no dot, the
/// OpenSearch OCSF integration's `ocsf-1.1.0-<class>` no `-default`, and
/// `ss4o_*` neither prefix.
pub const GRANT_PATTERN: &str =
    r"/(\.ds-)?(logs|ocsf)-[a-z][a-z0-9_]*\.[a-z0-9_]+-default(-[0-9]+)?/";

/// `schema.family` (spec §16.1).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    /// OpenTelemetry log model + semantic conventions (observability).
    Otel,
    /// OCSF (security).
    Ocsf,
}

impl Family {
    pub fn name(self) -> &'static str {
        match self {
            Family::Otel => "otel",
            Family::Ocsf => "ocsf",
        }
    }

    /// The data stream type: `logs-*` for otel, `ocsf-*` for ocsf.
    pub fn index_type(self) -> &'static str {
        match self {
            Family::Otel => "logs",
            Family::Ocsf => "ocsf",
        }
    }

    /// The final pipeline every index of the family runs (`index.final_pipeline`).
    pub fn final_pipeline(self) -> &'static str {
        match self {
            Family::Otel => "velox-otel-logs@final",
            Family::Ocsf => "velox-ocsf@final",
        }
    }

    /// The data stream's timestamp field: OCSF's `time` is epoch millis.
    pub fn timestamp_field(self) -> &'static str {
        match self {
            Family::Otel => "@timestamp",
            Family::Ocsf => "time",
        }
    }
}

/// A stream's `schema:` block (spec §16.2).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Schema {
    pub family: Family,
    /// OCSF only; the first is the primary class (correlation, §16.6).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ocsf_classes: Vec<u32>,
}

/// Every name one normalized stream owns (spec §16.3, `normlib.names`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Names {
    pub family: Family,
    /// `<package>.<stream>`, `-` → `_`.
    pub dataset: String,
    /// `<type>-<dataset>-default` — what the agent writes to.
    pub data_stream: String,
    /// `<type>-<dataset>`; also the ISM policy and the index pattern id.
    pub index_template: String,
    /// `<type>-<dataset>-*`.
    pub index_patterns: Vec<String>,
    pub package_template: String,
    pub custom_template: String,
    /// Composed first; for OCSF the primary class comes LAST so its mapping
    /// wins where two classes disagree on a field.
    pub base_templates: Vec<String>,
    /// `<type>-<dataset>-<version>`: every version installs its own and
    /// each agent's output names the one of its policy (decision 19).
    pub pipeline: String,
    pub custom_pipeline: String,
    pub final_pipeline: &'static str,
    pub timestamp_field: &'static str,
}

/// `<package>.<stream>` with `-` → `_` (spec §16.2).
pub fn dataset(package_id: &str, stream_id: &str) -> String {
    format!(
        "{}.{}",
        package_id.replace('-', "_"),
        stream_id.replace('-', "_")
    )
}

/// `velox.<package>`: `instrumentationScope.name` / `metadata.product.name`.
pub fn scope_name(package_id: &str) -> String {
    format!("velox.{package_id}")
}

pub fn names(package_id: &str, version: &str, stream_id: &str, schema: &Schema) -> Names {
    let ds = dataset(package_id, stream_id);
    let base = format!("{}-{ds}", schema.family.index_type());
    let base_templates = match schema.family {
        Family::Otel => vec!["velox-otel-logs@base".to_string()],
        Family::Ocsf => schema
            .ocsf_classes
            .iter()
            .rev()
            .map(|c| ocsf_base_template(*c))
            .collect(),
    };
    Names {
        family: schema.family,
        dataset: ds,
        data_stream: format!("{base}-{NAMESPACE}"),
        index_patterns: vec![format!("{base}-*")],
        package_template: format!("{base}@package"),
        custom_template: format!("{base}@custom"),
        base_templates,
        pipeline: format!("{base}-{version}"),
        custom_pipeline: format!("{base}@custom"),
        final_pipeline: schema.family.final_pipeline(),
        timestamp_field: schema.family.timestamp_field(),
        index_template: base,
    }
}

/// The base component template of one OCSF class.
pub fn ocsf_base_template(class_uid: u32) -> String {
    format!("velox-ocsf-{class_uid}@base")
}

/// Is `<package>.<stream>` an acceptable dataset (R25)? Lowercase words and
/// one dot, and never `otel.` — `logs-otel-v1-*` is Data Prepper's.
pub fn dataset_is_valid(ds: &str) -> bool {
    let Some((a, b)) = ds.split_once('.') else {
        return false;
    };
    let word = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    word(a) && word(b) && a != "otel"
}

// ---------------------------------------------------------------------------
// The vendored base
// ---------------------------------------------------------------------------

/// A base component template's body as OpenSearch takes it: the generator's
/// `_meta` is the registry's provenance note, not part of what is installed
/// (the registry's `install_backend.py` drops it the same way).
pub fn base_component_template(name: &str) -> Option<Value> {
    lookup(crate::spec2_base::COMPONENT_TEMPLATES, name)
}

/// A final pipeline's body, `_meta` dropped.
pub fn base_ingest_pipeline(name: &str) -> Option<Value> {
    lookup(crate::spec2_base::INGEST_PIPELINES, name)
}

/// Does the vendored base hold this component template? (A class without one
/// is unknown or deprecated in the vendored OCSF.)
pub fn has_base_component_template(name: &str) -> bool {
    crate::spec2_base::COMPONENT_TEMPLATES
        .iter()
        .any(|(n, _)| *n == name)
}

fn lookup(table: &[(&str, &str)], name: &str) -> Option<Value> {
    let (_, raw) = table.iter().find(|(n, _)| *n == name)?;
    let mut v: Value = serde_json::from_str(raw).expect("vendored base is valid JSON");
    if let Some(o) = v.as_object_mut() {
        o.remove("_meta");
    }
    Some(v)
}

// ---------------------------------------------------------------------------
// OCSF vocabulary and correlation (spec §16.6)
// ---------------------------------------------------------------------------

fn ocsf_vocab() -> &'static Value {
    static V: OnceLock<Value> = OnceLock::new();
    V.get_or_init(|| {
        serde_json::from_str(crate::spec2_base::OCSF_VOCAB).expect("vendored OCSF vocabulary")
    })
}

/// What a dotted path is in one of `classes` (`normlib.ocsf_resolve`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolved {
    /// A declared attribute of the class (or of an object below it).
    Attr,
    /// Below a free-form object (`unmapped`, `json_t`, an `object`).
    Free,
}

/// Resolve `path` against the first of `classes` that declares it, walking
/// the OCSF objects; deprecated attributes do not count.
pub fn ocsf_resolve(classes: &[u32], path: &str) -> Option<Resolved> {
    let voc = ocsf_vocab();
    let parts: Vec<&str> = path.split('.').collect();
    if parts[0] == "unmapped" {
        return Some(Resolved::Free);
    }
    'class: for c in classes {
        let Some(mut attrs) = voc["classes"][c.to_string()]["attributes"].as_object() else {
            continue;
        };
        for (i, seg) in parts.iter().enumerate() {
            let Some(a) = attrs.get(*seg) else {
                continue 'class;
            };
            if a.get("deprecated").is_some_and(truthy) {
                continue 'class;
            }
            if i == parts.len() - 1 {
                return Some(Resolved::Attr);
            }
            let ty = a["type"].as_str().unwrap_or_default();
            let obj = a["object_type"].as_str();
            if ty == "json_t" || (ty == "object_t" && obj == Some("object")) {
                return Some(Resolved::Free);
            }
            let next = obj.and_then(|o| voc["objects"][o]["attributes"].as_object());
            match (ty, next) {
                ("object_t", Some(n)) => attrs = n,
                _ => continue 'class,
            }
        }
    }
    None
}

/// Python truthiness of a JSON value, as `normlib` tests `deprecated`.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// The correlation keys of `base/correlation.json`.
fn correlation() -> &'static Vec<(String, Vec<String>)> {
    static C: OnceLock<Vec<(String, Vec<String>)>> = OnceLock::new();
    C.get_or_init(|| {
        // serde_json without `preserve_order` sorts keys; the registry
        // writes the file sorted too, and an alias set is order-free anyway.
        let v: BTreeMap<String, Value> = serde_json::from_str(crate::spec2_base::CORRELATION)
            .expect("vendored correlation.json");
        v.into_iter()
            .map(|(k, c)| {
                let cands = c["ocsf"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                (k, cands)
            })
            .collect()
    })
}

/// `alias → target` for an OCSF index (decision 22): a key that resolves in
/// any of the stream's classes is native and needs none; otherwise the first
/// candidate that is an attribute of the PRIMARY class. Known limit: events
/// of a secondary class holding the value elsewhere stay out of correlation.
pub fn correlation_aliases(classes: &[u32]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let primary = &classes[..classes.len().min(1)];
    for (alias, cands) in correlation() {
        if classes
            .iter()
            .any(|c| ocsf_resolve(std::slice::from_ref(c), alias).is_some())
        {
            continue;
        }
        if let Some(t) = cands
            .iter()
            .find(|c| ocsf_resolve(primary, c) == Some(Resolved::Attr))
        {
            out.insert(alias.clone(), t.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(family: Family, classes: &[u32]) -> Schema {
        Schema {
            family,
            ocsf_classes: classes.to_vec(),
        }
    }

    #[test]
    fn names_follow_spec_16_3() {
        let n = names("nginx", "1.0.0", "access", &schema(Family::Otel, &[]));
        assert_eq!(n.dataset, "nginx.access");
        assert_eq!(n.data_stream, "logs-nginx.access-default");
        assert_eq!(n.index_template, "logs-nginx.access");
        assert_eq!(n.index_patterns, ["logs-nginx.access-*"]);
        assert_eq!(n.package_template, "logs-nginx.access@package");
        assert_eq!(n.pipeline, "logs-nginx.access-1.0.0");
        assert_eq!(n.custom_pipeline, "logs-nginx.access@custom");
        assert_eq!(n.base_templates, ["velox-otel-logs@base"]);
        assert_eq!(n.final_pipeline, "velox-otel-logs@final");
        assert_eq!(n.timestamp_field, "@timestamp");

        let n = names(
            "custom-logs",
            "2.1.0",
            "auth",
            &schema(Family::Ocsf, &[3002, 1007, 0]),
        );
        assert_eq!(n.data_stream, "ocsf-custom_logs.auth-default");
        assert_eq!(n.pipeline, "ocsf-custom_logs.auth-2.1.0");
        // primary class composed last
        assert_eq!(
            n.base_templates,
            [
                "velox-ocsf-0@base",
                "velox-ocsf-1007@base",
                "velox-ocsf-3002@base"
            ]
        );
        assert_eq!(n.timestamp_field, "time");
    }

    #[test]
    fn dataset_rule_refuses_data_preppers_namespace() {
        assert!(dataset_is_valid("nginx.access"));
        assert!(dataset_is_valid("custom_logs.log"));
        assert!(!dataset_is_valid("otel.logs"));
        assert!(!dataset_is_valid("nginx"));
        assert!(!dataset_is_valid("nginx.access.x"));
        assert!(!dataset_is_valid("Nginx.access"));
    }

    #[test]
    fn vendored_base_has_both_families() {
        let otel = base_component_template("velox-otel-logs@base").unwrap();
        assert!(otel.get("_meta").is_none(), "_meta is dropped");
        assert!(otel["template"]["mappings"].is_object());
        assert!(has_base_component_template("velox-ocsf-3002@base"));
        assert!(!has_base_component_template("velox-ocsf-9999@base"));
        for f in [Family::Otel, Family::Ocsf] {
            let p = base_ingest_pipeline(f.final_pipeline()).unwrap();
            assert!(p["processors"].as_array().is_some_and(|a| !a.is_empty()));
        }
    }

    #[test]
    fn ocsf_paths_resolve_through_objects() {
        assert_eq!(
            ocsf_resolve(&[3002], "src_endpoint.ip"),
            Some(Resolved::Attr)
        );
        assert_eq!(ocsf_resolve(&[3002], "unmapped.x.y"), Some(Resolved::Free));
        assert_eq!(ocsf_resolve(&[3002], "no_such_field"), None);
        assert_eq!(ocsf_resolve(&[9999], "time"), None);
    }

    /// The vendored base is the registry's `base/` (and OCSF vocabulary),
    /// JSON for JSON — the files are minified on the way in, so bytes differ.
    #[test]
    fn vendored_normalization_matches_the_registry() {
        let Some(root) = std::env::var("VELOX_REGISTRY_PATH")
            .ok()
            .filter(|p| !p.trim().is_empty())
            .map(std::path::PathBuf::from)
        else {
            eprintln!("SKIPPED normalization base gate: VELOX_REGISTRY_PATH is not set");
            return;
        };
        let read = |rel: &str| -> Value {
            let raw =
                std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
            serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{rel}: {e}"))
        };
        let parse = |raw: &str| -> Value { serde_json::from_str(raw).unwrap() };
        let hint = "re-vendor: .github/scripts/vendor-normalization.sh <registry>";
        let index = read("base/index.json");
        assert_eq!(
            parse(crate::spec2_base::INDEX),
            index,
            "base/index.json; {hint}"
        );
        assert_eq!(
            parse(crate::spec2_base::CORRELATION),
            read("base/correlation.json"),
            "base/correlation.json; {hint}"
        );
        let ocsf = index["ocsf"].as_str().unwrap();
        assert_eq!(
            parse(crate::spec2_base::OCSF_VOCAB),
            read(&format!("vocab/ocsf-{ocsf}.json")),
            "OCSF vocabulary; {hint}"
        );
        let mut want: Vec<String> = index["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap().to_string())
            .filter(|p| p.starts_with("component-templates/") || p.starts_with("ingest-pipelines/"))
            .collect();
        want.sort();
        let mut got: Vec<String> = crate::spec2_base::COMPONENT_TEMPLATES
            .iter()
            .map(|(n, _)| format!("component-templates/{n}.json"))
            .chain(
                crate::spec2_base::INGEST_PIPELINES
                    .iter()
                    .map(|(n, _)| format!("ingest-pipelines/{n}.json")),
            )
            .collect();
        got.sort();
        assert_eq!(got, want, "{hint}");
        for (dir, table) in [
            (
                "component-templates",
                crate::spec2_base::COMPONENT_TEMPLATES,
            ),
            ("ingest-pipelines", crate::spec2_base::INGEST_PIPELINES),
        ] {
            for (n, raw) in table {
                let rel = format!("base/{dir}/{n}.json");
                assert_eq!(parse(raw), read(&rel), "{rel} drifted; {hint}");
            }
        }
    }

    /// Authentication declares `user.name` natively; `host.name` is an alias
    /// to `device.hostname`, `client.address` to `src_endpoint.ip`.
    #[test]
    fn authentication_correlates_by_alias() {
        let a = correlation_aliases(&[3002]);
        assert_eq!(
            a.get("host.name").map(String::as_str),
            Some("device.hostname")
        );
        assert_eq!(
            a.get("client.address").map(String::as_str),
            Some("src_endpoint.ip")
        );
        assert!(!a.contains_key("user.name"), "{a:?}");
        assert!(!a.contains_key("trace_id"), "{a:?}");
    }
}
