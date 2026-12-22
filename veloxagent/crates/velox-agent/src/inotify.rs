// Copyright (C) 2026 Tornis Desenvolvimento
// SPDX-License-Identifier: AGPL-3.0-only
//! Can the kernel carry the configuration this host was given?
//!
//! Fluent Bit's `tail` input is the one input whose cost is paid to the
//! kernel before a single record flows. In `plugins/in_tail/tail_fs_inotify.c`
//! each tail input creates **one inotify instance** (`flb_tail_fs_inotify_init`
//! → `inotify_init1`) and `inotify_add_watch` is called for **every file** it
//! tails. Both are charged to the user the engine runs as, and both have a
//! per-user ceiling: `fs.inotify.max_user_instances` (kernel default 128) and
//! `fs.inotify.max_user_watches` (8192 on older kernels, 65536 on recent ones).
//!
//! When the ceiling is reached `inotify_init1` fails with `EMFILE`, Fluent Bit
//! aborts, the agent restarts it, and it aborts again — the crash loop of
//! #206, where the Mesh showed the agent healthy and the revision APPLIED
//! while no logs flowed. The engine's failure arrives *after* the apply, so no
//! dry-run can catch it; this module measures it before it happens, from the
//! configuration the agent has on disk, for `velox-agent doctor` (and through
//! it, `deploy/install.sh`).
//!
//! What this cannot know is a policy that does not exist yet: a fresh install
//! has no configuration to measure, so the check says so instead of inventing
//! a number. The engine re-checked here is the one that will run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The engine configuration formats the agent writes. The file extension picks
/// the parser in Fluent Bit, so it picks the reader here (ADR-074).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Spec 2.0: a Fluent Bit YAML document (`pipeline.inputs[]`).
    Yaml,
    /// Classic `.conf` (`[INPUT]` sections), still what Spec 1.0 policies
    /// compile to.
    Classic,
}

/// Room above the measured demand for what this check cannot see: the rotated
/// file Fluent Bit keeps watched for `rotate_wait` (5 s) after a rotation, and
/// any other inotify user of the same uid — a second engine started by hand,
/// a shell that ran `fluent-bit` directly. 16 is small next to the values it
/// recommends and larger than one rotation campaign on a single tail input.
pub const HEADROOM: u64 = 16;

/// What one configuration asks of the kernel, counted from the declaration
/// and from the host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Demand {
    /// `tail` inputs with the inotify watcher on — one inotify instance each.
    pub inputs: u64,
    /// Files the configured `path` patterns match right now — one inotify
    /// watch each. A lower bound when a pattern cannot be enumerated.
    pub watches: u64,
}

/// The per-user ceilings this host has, or `None` when they are not there to
/// read (not Linux, a hardened `/proc`). Absent is not "fine": the message
/// says it was not checked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    pub instances: Option<u64>,
    pub watches: Option<u64>,
}

impl Limits {
    fn read() -> Limits {
        Limits {
            instances: read_limit("/proc/sys/fs/inotify/max_user_instances"),
            watches: read_limit("/proc/sys/fs/inotify/max_user_watches"),
        }
    }
}

fn read_limit(path: &str) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A configuration on disk, or the fact that there is none, plus the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// `false` when no configuration exists yet — nothing is claimed then.
    pub configured: bool,
    pub demand: Demand,
    pub limits: Limits,
    /// Which ceilings the policy cannot fit, if any.
    pub short: Vec<&'static str>,
}

impl Check {
    /// The policy fits, or there is nothing to check. Only a configuration the
    /// host actually has can make this false.
    pub fn ok(&self) -> bool {
        self.short.is_empty()
    }

    /// The value each ceiling should carry: the demand plus [`HEADROOM`],
    /// never below what is already set — this is advice to raise a limit, not
    /// to lower one.
    pub fn recommended(&self) -> (u64, u64) {
        let instances = (self.demand.inputs + HEADROOM).max(self.limits.instances.unwrap_or(0));
        let watches = (self.demand.watches + HEADROOM).max(self.limits.watches.unwrap_or(0));
        (instances, watches)
    }

    /// The lines `velox-agent doctor` prints. One line when all is well, and
    /// when it is not, the exact commands — a limit the operator has to look
    /// up in a manual is a limit that stays where it was.
    pub fn message(&self) -> String {
        let (instances, watches) = match (self.limits.instances, self.limits.watches) {
            (Some(i), Some(w)) => (i, w),
            _ => {
                return "inotify: not checked — the kernel does not expose \
                        /proc/sys/fs/inotify/{max_user_instances,max_user_watches}"
                    .into()
            }
        };
        if !self.configured {
            return format!(
                "inotify: no configuration on this host yet — kernel allows {instances} inotify \
                 instance(s) and {watches} watch(es) per user; checked against the policy's tail \
                 inputs once one is applied"
            );
        }
        let fits = format!(
            "inotify: {} tail input(s), {} watched file(s) — {} inotify instance(s) and {} watch(es) \
             with {} of headroom; kernel allows {instances} and {watches}",
            self.demand.inputs,
            self.demand.watches,
            self.demand.inputs + HEADROOM,
            self.demand.watches + HEADROOM,
            HEADROOM,
        );
        if self.ok() {
            return fits;
        }
        let (need_i, need_w) = self.recommended();
        format!(
            "{fits} — NOT ENOUGH: the engine's tail inputs will fail with EMFILE/ENOSPC and the \
             engine will exit. As root:\n  \
             sysctl -w fs.inotify.max_user_instances={need_i} fs.inotify.max_user_watches={need_w}\n  \
             printf 'fs.inotify.max_user_instances = {need_i}\\nfs.inotify.max_user_watches = {need_w}\\n' \
             > /etc/sysctl.d/90-velox-agent.conf"
        )
    }
}

/// Check the configuration at `live` (absent is a valid answer) against this
/// host's limits.
pub fn check_file(live: &Path) -> Check {
    let limits = Limits::read();
    let (configured, demand) = match std::fs::read_to_string(live) {
        Ok(text) => {
            let format = match live.extension().and_then(|e| e.to_str()) {
                Some("yaml" | "yml") => Format::Yaml,
                _ => Format::Classic,
            };
            (true, demand(&text, format))
        }
        Err(_) => (false, Demand::default()),
    };
    let mut short = Vec::new();
    if let Some(limit) = limits.instances {
        if configured && demand.inputs + HEADROOM > limit {
            short.push("fs.inotify.max_user_instances");
        }
    }
    if let Some(limit) = limits.watches {
        if configured && demand.watches + HEADROOM > limit {
            short.push("fs.inotify.max_user_watches");
        }
    }
    Check {
        configured,
        demand,
        limits,
        short,
    }
}

/// What a configuration declares. Pure: `demand` is measured against the
/// filesystem, but the parsing is a function of the text and its format.
pub fn demand(text: &str, format: Format) -> Demand {
    let inputs = match format {
        Format::Yaml => yaml_tail_inputs(text).unwrap_or_default(),
        Format::Classic => classic_tail_inputs(text),
    };
    let mut d = Demand {
        inputs: inputs.len() as u64,
        watches: 0,
    };
    for input in &inputs {
        for pattern in input.paths.split(',').map(str::trim) {
            if !pattern.is_empty() {
                d.watches += count_matches(pattern);
            }
        }
    }
    d
}

/// One tail input, reduced to what the kernel limits care about.
struct TailInput {
    /// The `path` value: one or more patterns separated by commas.
    paths: String,
}

/// Spec 2.0 (`pipeline.inputs[]`). A YAML document is parsed, never
/// line-matched: a multi-line `path`, a quoted glob or a nested processor
/// would all defeat a reader that looks for `name: tail`.
fn yaml_tail_inputs(text: &str) -> Option<Vec<TailInput>> {
    let doc: serde_yaml::Value = serde_yaml::from_str(text).ok()?;
    let inputs = doc.get("pipeline")?.get("inputs")?.as_sequence()?;
    let mut out = Vec::new();
    for input in inputs {
        // A malformed entry is skipped, not allowed to blind the whole check:
        // under-counting is the one direction this must not take by accident.
        let Some(map) = input.as_mapping() else {
            continue;
        };
        if map.get("name").and_then(|v| v.as_str()) != Some("tail") {
            continue;
        }
        if !watcher_on(map.get("inotify_watcher")) {
            continue;
        }
        // `path` is a comma-joined string in the compiled document; a YAML
        // sequence is accepted too, because Fluent Bit accepts both.
        let paths = match map.get("path") {
            Some(serde_yaml::Value::String(s)) => s.clone(),
            Some(serde_yaml::Value::Sequence(seq)) => seq
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(","),
            _ => String::new(),
        };
        out.push(TailInput { paths });
    }
    Some(out)
}

/// Classic `.conf`: `[INPUT]` sections, keys case-insensitive, first
/// occurrence wins (Fluent Bit's own rule for a repeated key).
fn classic_tail_inputs(text: &str) -> Vec<TailInput> {
    let mut out = Vec::new();
    let mut section: Option<BTreeMap<String, String>> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if let Some(map) = section.take() {
                push_classic_tail(&mut out, &map);
            }
            if line.eq_ignore_ascii_case("[INPUT]") {
                section = Some(BTreeMap::new());
            }
            continue;
        }
        if let Some(map) = section.as_mut() {
            if let Some((key, value)) = line.split_once(char::is_whitespace) {
                map.entry(key.to_ascii_lowercase())
                    .or_insert_with(|| value.trim().to_string());
            }
        }
    }
    if let Some(map) = section.take() {
        push_classic_tail(&mut out, &map);
    }
    out
}

fn push_classic_tail(out: &mut Vec<TailInput>, map: &BTreeMap<String, String>) {
    if !map
        .get("name")
        .is_some_and(|n| n.eq_ignore_ascii_case("tail"))
    {
        return;
    }
    if !watcher_word_on(map.get("inotify_watcher")) {
        return;
    }
    out.push(TailInput {
        paths: map.get("path").cloned().unwrap_or_default(),
    });
}

/// YAML `inotify_watcher: false` — absent means on, the plugin's default.
fn watcher_on(value: Option<&serde_yaml::Value>) -> bool {
    match value {
        None => true,
        Some(serde_yaml::Value::Bool(b)) => *b,
        Some(serde_yaml::Value::String(s)) => !is_off(s),
        Some(serde_yaml::Value::Number(n)) => n.as_u64().is_none_or(|n| n != 0),
        Some(_) => true,
    }
}

/// Classic `Inotify_Watcher off|false|no|0` — absent means on.
fn watcher_word_on(value: Option<&String>) -> bool {
    value.is_none_or(|v| !is_off(v))
}

fn is_off(word: &str) -> bool {
    matches!(
        word.trim().to_ascii_lowercase().as_str(),
        "off" | "false" | "no" | "0"
    )
}

/// A bound on the walk, so `doctor` stays a few milliseconds on a host with a
/// pathological pattern. Reaching it makes the count a lower bound, which is
/// the safe direction for a limit check.
const MAX_MATCHES: u64 = 100_000;
const MAX_DIRS: usize = 4096;

/// How many files one `path` pattern matches on this host right now: one
/// inotify watch per tailed file is what Fluent Bit opens. `*` and `?` are
/// matched per component and wildcard directories are walked; a component
/// with other metacharacters is treated literally (Fluent Bit's own glob is
/// richer, and reading a pattern literally over-counts nothing it would
/// under-count).
fn count_matches(pattern: &str) -> u64 {
    let parts: Vec<&str> = pattern.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return 0;
    }
    // A relative pattern is resolved against the engine's working directory,
    // which `doctor` does not share: one watch is the honest lower bound (and
    // a Windows path, where there is no inotify to check, lands here too).
    if !pattern.starts_with('/') {
        return 1;
    }
    let mut frontier: Vec<PathBuf> = vec![PathBuf::from("/")];
    let mut count = 0u64;
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let wildcard = part.contains(['*', '?']);
        let mut next = Vec::new();
        for dir in &frontier {
            if !wildcard {
                let candidate = dir.join(part);
                if last {
                    if candidate.is_file() {
                        count += 1;
                    }
                } else if candidate.is_dir() {
                    next.push(candidate);
                }
                continue;
            }
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if !matches_pattern(part, &name.to_string_lossy()) {
                    continue;
                }
                let candidate = entry.path();
                if last {
                    if candidate.is_file() {
                        count += 1;
                        if count >= MAX_MATCHES {
                            return count;
                        }
                    }
                } else if candidate.is_dir() {
                    next.push(candidate);
                }
            }
            if next.len() >= MAX_DIRS {
                break;
            }
        }
        frontier = next;
        if frontier.is_empty() {
            break;
        }
    }
    count
}

/// `*` (any run, including none) and `?` (one character) against one path
/// component, by backtracking — no regex, no allocation per entry.
fn matches_pattern(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape the Spec 2.0 compiler emits (ADR-074), trimmed to what the
    /// check reads. Two tail inputs, one of them with a comma-joined multi
    /// path; a non-tail input and a YAML document section that must not be
    /// counted.
    const YAML: &str = r#"
pipeline:
  inputs:
    - name: tail
      tag: logs.nginx
      path: /var/log/nginx/access.log,/var/log/nginx/error.log
      db: "${VELOX_STATE_DIR}/tail-nginx.db"
    - name: dummy
      tag: logs.dummy
      dummy: "{ \"message\": \"x\" }"
    - name: tail
      tag: logs.syslog
      path: /var/log/syslog
  outputs:
    - name: opensearch
      match: "*"
  processors:
    - name: lua
      path: /etc/not-a-log-path.lua
"#;

    /// The classic form of the same thing, with the casing a hand-written
    /// configuration uses.
    const CLASSIC: &str = r#"
[SERVICE]
    Flush        1
    storage.path ${VELOX_STATE_DIR}/storage

[INPUT]
    Name            tail
    Path            /var/log/nginx/access.log,/var/log/nginx/error.log
    DB              tail-nginx.db

[INPUT]
    name            tail
    path            /var/log/syslog

[INPUT]
    Name            cpu
    Tag             cpu

[OUTPUT]
    Name            opensearch
"#;

    #[test]
    fn both_formats_declare_the_same_tail_inputs() {
        let yaml = yaml_tail_inputs(YAML).expect("a pipeline");
        assert_eq!(
            yaml.len(),
            2,
            "one dummy input and the outputs are not tails"
        );
        assert_eq!(
            yaml[0].paths,
            "/var/log/nginx/access.log,/var/log/nginx/error.log"
        );
        let classic = classic_tail_inputs(CLASSIC);
        assert_eq!(classic.len(), 2);
        assert_eq!(
            classic[0].paths,
            "/var/log/nginx/access.log,/var/log/nginx/error.log"
        );
        // `cpu` is an input, not a tail: it creates no inotify instance.
        assert!(!classic.iter().any(|t| t.paths.contains("cpu")));
    }

    /// A tail input that turned the watcher off polls instead of watching and
    /// must not inflate the demand.
    #[test]
    fn a_tail_input_without_the_inotify_watcher_asks_nothing_of_the_kernel() {
        let yaml = r#"
pipeline:
  inputs:
    - name: tail
      path: /var/log/a.log
      inotify_watcher: false
    - name: tail
      path: /var/log/b.log
      inotify_watcher: true
"#;
        assert_eq!(yaml_tail_inputs(yaml).unwrap().len(), 1);
        let classic = "[INPUT]\n Name tail\n Path /var/log/a.log\n Inotify_Watcher off\n";
        assert!(classic_tail_inputs(classic).is_empty());
    }

    /// A configuration that is not YAML, or a YAML document without a
    /// pipeline, is no tail demand — never a panic.
    #[test]
    fn unreadable_configurations_do_not_claim_a_demand() {
        assert!(yaml_tail_inputs("[INPUT]\n Name tail\n").is_none());
        assert!(yaml_tail_inputs("just a string").is_none());
        assert_eq!(classic_tail_inputs("").len(), 0);
        assert_eq!(
            demand("[INPUT]\n Name tail\n", Format::Classic),
            Demand {
                inputs: 1,
                watches: 0
            }
        );
    }

    /// One watch per matched file, counted on a real directory: the `*.log`
    /// glob matches exactly the two log files, and the pattern that names a
    /// file matches it.
    #[test]
    fn the_watch_demand_is_counted_from_the_files_that_are_there() {
        let dir = std::env::temp_dir().join(format!("velox-inotify-count-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("app")).unwrap();
        for f in ["app/a.log", "app/b.log", "app/c.txt"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let base = dir.display();
        assert_eq!(count_matches(&format!("{base}/app/*.log")), 2);
        assert_eq!(count_matches(&format!("{base}/app/?.log")), 2);
        assert_eq!(count_matches(&format!("{base}/app/a.log")), 1);
        assert_eq!(count_matches(&format!("{base}/app/*.txt")), 1);
        assert_eq!(count_matches(&format!("{base}/missing/*.log")), 0);
        // A wildcard directory is walked, not guessed at.
        assert_eq!(count_matches(&format!("{base}/*/*.log")), 2);
        // Directories are not tailed files: `app` is the only entry here.
        assert_eq!(count_matches(&format!("{base}/*")), 0);
        // A relative pattern is not resolvable from here: one watch, not zero.
        assert_eq!(count_matches("logs/*.log"), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `path` written as a YAML sequence, and a malformed input entry: the
    /// second must not blind the check to the first.
    #[test]
    fn a_sequence_path_and_a_malformed_input_are_read_sanely() {
        let yaml = r#"
pipeline:
  inputs:
    - name: tail
      path: [/var/log/a.log, /var/log/b.log]
    - just a scalar where a mapping belongs
    - name: tail
      path: /var/log/c.log
"#;
        let inputs = yaml_tail_inputs(yaml).expect("a pipeline");
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].paths, "/var/log/a.log,/var/log/b.log");
        assert_eq!(inputs[1].paths, "/var/log/c.log");
    }

    #[test]
    fn the_glob_is_a_star_and_a_question_mark_and_nothing_else() {
        assert!(matches_pattern("*.log", "a.log"));
        assert!(matches_pattern("*", "anything"));
        assert!(matches_pattern("a?c", "abc"));
        assert!(!matches_pattern("a?c", "abbc"));
        assert!(matches_pattern("a*b*c", "axxbyyc"));
        assert!(!matches_pattern("a*b*c", "axxbyyd"));
        assert!(matches_pattern("literal", "literal"));
        assert!(!matches_pattern("literal", "literals"));
    }

    /// The verdict the operator sees: a comfortable host passes, a host whose
    /// policy exceeds a ceiling does not, and the message carries the exact
    /// sysctl line — including a watch value that is never below what is
    /// already set.
    #[test]
    fn a_policy_that_does_not_fit_fails_with_the_sysctl_line() {
        let fits = Check {
            configured: true,
            demand: Demand {
                inputs: 4,
                watches: 40,
            },
            limits: Limits {
                instances: Some(128),
                watches: Some(8192),
            },
            short: vec![],
        };
        assert!(fits.ok());
        let m = fits.message();
        assert!(m.contains("4 tail input(s)"), "{m}");
        assert!(m.contains("40 watched file(s)"), "{m}");
        assert!(!m.contains("sysctl"), "{m}");

        let short = Check {
            configured: true,
            demand: Demand {
                inputs: 4,
                watches: 9000,
            },
            limits: Limits {
                instances: Some(128),
                watches: Some(8192),
            },
            short: vec!["fs.inotify.max_user_watches"],
        };
        assert!(!short.ok());
        let m = short.message();
        assert!(m.contains("NOT ENOUGH"), "{m}");
        assert!(m.contains("EMFILE"), "{m}");
        assert!(
            m.contains("sysctl -w fs.inotify.max_user_instances=128"),
            "a limit already high enough is never lowered: {m}"
        );
        assert!(
            m.contains("fs.inotify.max_user_watches=9016"),
            "demand + headroom: {m}"
        );
        assert!(m.contains("/etc/sysctl.d/90-velox-agent.conf"), "{m}");

        // No configuration: no claim, whatever the limits are.
        let none = Check {
            configured: false,
            demand: Demand::default(),
            limits: Limits {
                instances: Some(128),
                watches: Some(8192),
            },
            short: vec![],
        };
        assert!(none.ok());
        assert!(
            none.message().contains("no configuration"),
            "{}",
            none.message()
        );
    }

    /// The check reads the file the engine will be started with, and its
    /// extension decides the parser — a `.yaml` document and a `.conf` one
    /// carrying the same policy give the same demand.
    #[test]
    fn the_check_reads_the_live_file_and_its_format() {
        let dir = std::env::temp_dir().join(format!("velox-inotify-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("fluent-bit")).unwrap();
        let log = dir.join("app.log");
        std::fs::write(&log, "x").unwrap();

        let yaml = dir.join("fluent-bit/fluent-bit.yaml");
        std::fs::write(
            &yaml,
            format!(
                "pipeline:\n  inputs:\n    - name: tail\n      path: {}\n",
                log.display()
            ),
        )
        .unwrap();
        let check = check_file(&yaml);
        assert!(check.configured);
        assert_eq!(
            check.demand,
            Demand {
                inputs: 1,
                watches: 1
            }
        );

        let conf = dir.join("fluent-bit/fluent-bit.conf");
        std::fs::write(
            &conf,
            format!("[INPUT]\n    Name tail\n    Path {}\n", log.display()),
        )
        .unwrap();
        assert_eq!(check_file(&conf).demand, check.demand);

        // The engine's staging/previous files are not what is running.
        assert!(!check_file(&dir.join("fluent-bit/fluent-bit.staging.yaml")).configured);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
