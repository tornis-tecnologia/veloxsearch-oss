# ADR-076 — Every index family we install is alias-fronted, or declared immutable

**Status:** proposed
**Date:** 2026-12-19
**Issue:** #201

## Context

`velox-retention` (`profiles.rs`) starts every managed index in `hot` with a
`rollover` action, then `snapshot`, then `delete`. ISM's `rollover` needs
`plugins.index_state_management.rollover_alias` on the index and a write alias
behind it. The 1.x integration collectors and the built-in recipes write a
**concrete** index (`veloxagent-<id>-<signal>-v<major>`), and their templates set
no alias. ISM fails `attempt_rollover` ("Missing rollover_alias index setting"),
the index never leaves `hot`, `delete` is never reached: retention is silently
"keep forever". `log_patterns()` attaches the policy to every recipe family
(`nginx`, `postgres`, `redis`, `kafka`, `k8s-audit`, ...), so all of them were
affected, not only the integrations.

`metrics.rs` (`velox-metrics-<deployment>-NNNNNN` behind a write alias) and the
OTel span indices (Data Prepper owns an alias) already do it right. Spec 2.0
packages write data streams, which roll over natively; they are not affected
and this ADR does not touch them.

## Decision

**Every index family we install is alias-fronted, or explicitly declared
immutable.** No family is allowed to carry a rollover policy without an alias.

1. Layout: write alias `<name>`, backing indices `<name>-NNNNNN`, where `<name>`
   is the family's artifact name (`veloxagent-nginx-logs-v1`). The collector's
   `Index <name>` and every Dashboards index pattern (`<name>*`) are unchanged:
   a bulk write to an alias reaches its write index, and the pattern matches the
   alias and the backing indices alike.
2. The index template carries `plugins.index_state_management.rollover_alias:
   <name>`, so every rolled index inherits it. A package with no template of
   its own gets a bare one (pattern plus that setting); `teardown_backend`
   removes it.
3. `install_backend` bootstraps `<name>-000001` with `is_write_index: true`
   before any collector writes. One implementation, `index_family`, shared with
   `metrics.rs` (which now calls it instead of its own copy).

## Migration

A live deployment already has a concrete index named `<name>`, and an alias
cannot share its name. `index_family::ensure_write_alias` converts it in place,
keeping the name, so no collector or agent config changes:

1. set `index.blocks.write: true` on `<name>`;
2. `_clone` it to `<name>-000001` (hard links on the same node; the clone does
   not inherit the block and gets `rollover_alias`);
3. wait for the clone (yellow, 60 s);
4. one atomic `_aliases` request: `remove_index <name>` + `add <name>-000001`
   as `<name>`, `is_write_index: true`.

Old data stays searchable under the same name. On a failure, if `<name>` is still the concrete legacy index, the partial clone
is deleted (if it is already the alias the swap landed and nothing is deleted;
if the probe fails nothing is) and the write block lifted, leaving the pre-migration state, and the
next apply retries. A `<name>-000001` found next to a concrete `<name>` is a
stale partial copy (the legacy index kept taking writes after it) and is always
deleted and re-cloned, never swapped in. Writes are rejected (and retried by Fluent Bit) only between 1 and 4.
Migration runs at the next apply of the integration, not at operator upgrade.

Retention clock: the clone is a new index, so its age restarts; legacy data may
live up to one retention window longer than before. This is accepted: before
this ADR the legacy index was never deleted at all.

Not handled: a superseded concrete version (`-v1` left behind when `-v2`
installed) keeps failing rollover until re-applied or removed. A no-rollover
policy cannot be attached blindly to a concrete index, because an index still
receiving writes would be deleted whole at the age limit.

## Consequences

- Retention reaches `delete` for every integration and recipe family.
- Installing needs the admin login to create/clone/alias, which it already used.
- A new index family must be an alias, or say why it never needs rollover.
- Proven live on a single-node OpenSearch 3.7.0 with `job_interval` of 1 minute
  (see the PR).
