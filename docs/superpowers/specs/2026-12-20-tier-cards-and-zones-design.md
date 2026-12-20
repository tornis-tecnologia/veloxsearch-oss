# Tier cards and availability zones — design

Status: draft for approval (2026-12-20), builder-checked; the three open
questions answered by the user. Amends the tiers work of #291 / PR #305
(ADR-077 amendment 1) and adds availability zones as a new step.

## Intent

The create wizard's size step should read like Elastic ECE's *Advanced
settings*: the hot tier is always there, and warm and cold are capacity the
operator **adds** when they want it, one by one — not a single on/off toggle
that forces all three. Each tier can also be spread across the cluster's
physical servers ("zones"), so losing one server never loses both copies of a
shard. The aim is ECE parity in how topology is chosen, on a bare k3s/k8s
cluster.

## Goals

- Hot ("Hot / conteúdo") always present; warm and cold each optional and
  independent: hot only, hot+warm, hot+cold, hot+warm+cold.
- Each tier is a card: size, nodes per zone, the card's total.
- Zones = physical servers of the cluster, chosen **once per deployment** (user
  decision): one choice applies to every tier and to the dedicated masters.
  A zone count **multiplies**: total nodes of a tier = nodes per zone × zones
  (user decision, ECE semantics).
- "N zones" means **at least N servers** (user decision): pods spread over
  every eligible server, so on a cluster with more servers than N a tier may
  land on more than N of them. The card says so.
- The zone choice appears only when the cluster has more than one server.
- Each OpenSearch node learns its server through an environment variable
  (user decision), so shard copies are kept on different servers.

## Non-goals

- Changing tiers, days or zones on a live deployment (day-2: #293 / #294).
- Cloud zones from `topology.kubernetes.io/zone` labels (possible later through
  the operator's `nodeAttributes`; not now).
- Dedicated ML / coordinating / Dashboards cards (PR4, #292) — the card layout
  must leave room for them, nothing more.
- Searchable snapshots / frozen tier.

## Anti-goals

- On a cluster with fewer than 3 servers, the default path (open the wizard,
  press *Next* on every step) must create exactly what it creates today: one
  pool, the `small` preset, 3 nodes, flat ADR-062 retention, no tier
  attribute, no spread constraint. `tests/journey_check.py` drives that path
  on the single-server dev k3s. With 3 or more servers the default spreads
  (user decision, see Part B defaults).
- A single-server cluster must see no zone control and get no spread
  constraint (a constraint that cannot be met leaves pods Pending).
- No new cluster-scoped permission for deployment pods.

## Approaches considered

**Delivery.** (a) Amend PR #305 with the card layout and optional tiers, and
ship zones as a new PR stacked on it — *picked*: #305 is not merged, so the
toggle UI never ships only to be replaced, and zones (pool rendering, cluster
setting, server discovery) is separately reviewable. (b) Everything in #305 —
one very large PR. (c) Everything in a new PR — ships a UI that is replaced
immediately.

**How a node knows its server.** (1) Pool `env` `node.attr.zone` from the
downward API `spec.nodeName`, plus `topologySpreadConstraints` on
`kubernetes.io/hostname`, plus cluster awareness on `zone` — *picked by the
user*: no new RBAC, works on operator 3.0.0 and 3.0.0-alpha, zone = server
exactly. Verified: the OpenSearch image's entrypoint turns dotted env vars into
`-E` settings, and the operator starts pods through that entrypoint; the CRD's
pool `env` accepts `valueFrom.fieldRef`. (2) The operator's
`general.nodeAttributes` from a node label — needs `get nodes` cluster-wide for
every deployment's pods and operator 3.0.0 only. (3) One pool per zone pinned by
`nodeSelector` — pods cannot move off a dead server, pools multiply, breaks
ADR-077's pool kinds.

## Part A — card layout and optional tiers (amends PR #305)

### Screen (size step)

```
OpenSearch
Zonas  ○1 ○2 ●3   espalhado em pelo menos 3 servidores   (Part B, >1 server)
┌ Hot / conteúdo ─────────────────────────────── always on
│ Tamanho        [ Pequeno · 5 GB disco | 2 GB RAM | até 1 vCPU ▾ ]
│ Nós por zona   [ 3 ]
│ Total: 15 GB disco · 6 GB RAM · até 3 vCPU · 3 nós
│ Dias no hot [3]                            (only with warm or cold)
└──────────────────────────────────────────────────
┌ Warm ─ dados pouco consultados, custo menor      [Remover]
│ Tamanho [ 256 GB disco | 2 GB RAM | até 0,5 vCPU ▾ ]
│ Nós por zona [2]   Total …   Dias no warm [7]
└──────────────────────────────────────────────────
┌ Cold ─ dados raramente consultados
│ + Adicionar capacidade
└──────────────────────────────────────────────────
Masters dedicados: 3 × 2 GB RAM · 5 GB disco   (only when the rule applies)
Ciclo de vida: hot 3d → warm 7d → apagado (10 dias)   (only with warm or cold)
```

- The `tiers-toggle` checkbox goes away. Warm and cold cards start collapsed
  with *+ Adicionar capacidade*; an added card has *Remover*.
- The `search` purpose shows only the hot card: no add buttons, no days (it
  has no retention, ADR-028).
- **Hot size** select: the three presets (`small` / `medium` / `large`, as
  today, each showing disk | RAM | CPU) plus *Personalizado*, which opens
  memory, disk, CPU and the extra-config textarea (today's *advanced* block).
  The hot RAM:disk rules (1:32 max) apply only when warm or cold is added, as
  today.
- **Warm / cold size** select: a memory ladder 2 / 4 / 8 / 16 / 32 GB, each with
  disk = memory × the tier's default ratio (warm 1:128, cold 1:512) and CPU
  derived; plus *Personalizado* (memory, disk up to the max ratio, CPU).
  Initial value = `GET /api/tier_defaults`.
- **Nós por zona**: a number. Tier minimums apply to the tier's **total**
  (hot 3, warm 2, cold 2). In Part A zones is always 1, so per zone = total.
- Every card shows its total; the existing capacity-after-create preview sums
  every pool, masters included.
- The masters line appears by itself when the rule applies (unchanged rule:
  more than 5 OpenSearch nodes ⇒ 3 dedicated masters). It now also applies to
  a hot-only deployment whose hot total is above 5.
- The retention field on the first step stays for hot-only; with warm or cold
  it is disabled and shows the lifecycle total (as #305 does today).
- Review step: one line per pool and the lifecycle walk (as today).

### Lifecycle

- Days exist for hot and for each **added** tier; each ≥ 1; total ≤ 3650. The
  index is deleted at the end of the last added tier.
- Annotation `veloxsearch.ai/tiers` lists only the added tiers, in order:
  `hot=3d,warm=7d`, `hot=3d,cold=14d`, `hot=3d,warm=7d,cold=14d`. Hot plus at
  least one other is required; anything else parses as "not tiered" (as now).
- ISM policy: states only for added tiers. The actions #305 runs on entering
  warm (read-only, force-merge to 1 segment, snapshot) run on entering the
  **first** non-hot tier, whichever it is. Allocation per state as today.
- Defaults when a tier is added: warm 7 days, cold 14 days, hot 3.

### Request / server

- `TiersReq.warm` and `TiersReq.cold` become optional; `days` carries a day
  count only for present tiers (a day count for an absent tier, or a missing
  one for a present tier, is a 400).
- The wizard sends `tiers` only when warm or cold is added. Hot-only sends
  today's fields (`size`, `nodes`, `memory`, `disk`, `config`). A hot-only
  total above 5 builds the pool set with dedicated masters (no tier attribute,
  flat retention).
- `Topology::tiered` takes optional warm/cold; `temp` attributes only when at
  least one of them is present.
- All other #305 behaviour stands (hot pinning, sweep, save rules, retention
  gate), keyed on "tiered" = the annotation parses.

### Test hooks

New `data-testid`s: `tier-card-<t>`, `tier-add-<t>`, `tier-remove-<t>`,
`tier-<t>-size`, `tier-<t>-per-zone`, `zones-<n>` (Part B),
`tier-<t>-total`, `tier-days-<t>`, `tier-masters`, `tier-days-total`. Kept:
`wizard-next`, `create-submit`, `review-tiers`, `size-advanced` (now the hot
card's *Personalizado*). Removed: `tiers-toggle`, `tiers-editor`.

## Part B — availability zones (new PR, new issue)

### Which servers count

A server is a Kubernetes node that is Ready, not cordoned, and — when Longhorn
is the storage — has a Longhorn node that allows scheduling. The capacity
endpoint already lists nodes (`NodeCapacity`); it gains what the wizard needs
to count servers (cordon state). Zones offered: 1 … min(3, servers). Fewer than
2 servers: no zone control at all.

Zones are offered to the console admin only: the node list behind the count
(`GET /api/cluster_capacity`) is `AdminOnly`, and showing a tenant the
cluster's shape would weaken ADR-044's isolation. Under
`VELOX_MULTITENANT_AUTH` a tenant scope asking for zones > 1 gets a 400; its
deployments are created with 1 zone, as today.

### Defaults

- Fewer than 3 servers: 1 zone (today's behaviour).
- 3 or more servers: 3 zones (user decision); hot 1 node per zone (still 3
  hot nodes, now one per server); an added warm or cold: 1 node per zone (3).
  Cost the user accepted: if a server is down while the deployment is
  created, its pods stay Pending until the server returns (`minDomains`).
- With zones > 1, a tier's minimum applies to its total, and each tier has at
  least one node per zone, so every tier spans at least 2 servers. (A tier on
  one server under cluster-wide awareness would leave its replicas
  unassigned; one choice per deployment rules that out.)

### What is rendered

For every pool of a deployment where any tier has zones > 1:

- `env`: `node.attr.zone` ← `valueFrom.fieldRef.fieldPath: spec.nodeName`
  (every pool, masters included, so every node carries the attribute).
- `general.additionalConfig`: `cluster.routing.allocation.awareness.attributes: zone`.

For **every** pool of such a deployment (data tiers and dedicated masters):

- `topologySpreadConstraints`: `maxSkew: 1`,
  `topologyKey: kubernetes.io/hostname`, `whenUnsatisfiable: DoNotSchedule`,
  `minDomains: <zones>`, `nodeTaintsPolicy: Honor` (a cordoned or tainted
  server is not a spread target), `labelSelector` on
  `opensearch.org/opensearch-cluster: <deployment>` and
  `opensearch.org/opensearch-nodepool: <component>`.

The deployment's zone count is read back from the hot pool's `minDomains` — no
extra annotation. A save carries all of it as read (ADR-077); the Config tab's
save, which rebuilds `general.additionalConfig` from its textarea, keeps the
awareness key.

### Request / validation

One `zones` field on the create request (default 1), for hot-only and tiered
requests alike; tier `nodes` become nodes per zone. Server-side: 1 ≤ zones ≤
min(3, servers counted at request time) — otherwise 400 naming the server
count; tier minimums on totals (nodes per zone × zones); zones > 1 from a
tenant scope is a 400.

### Warnings (not blocks)

Exactly 2 servers and any zones > 1: a banner on the size step — losing the
server holding the majority of masters stops the deployment (masters on hot
with ≤ 5 nodes, or 3 dedicated masters as 2 + 1).

### Testing

Unit tests for rendering and validation. Live: a throwaway multi-node k3d
cluster on the dev host with its own kubeconfig and the vendored operator
3.0.0; never the full installer, never `~/.kube/config`. Single-server k3s: no
zone control appears and the manifest is unchanged.

## Calls made while writing (not user decisions)

- Tenants get no zones in this step (see "Which servers count").
- `nodeTaintsPolicy: Honor` on every spread constraint.
- The dedicated masters spread over the same servers as the data tiers.
- The Config-tab save keeps the awareness setting.
- A later save that changes the hot node count does not have to be a multiple
  of the zone count: the spread still holds; day-2 zone changes are #293/#294.

## Left to the builder

Component structure of the cards, the exact CPU shown per preset, how the
capacity endpoint exposes the server count, unit wording (pt/en/es) and how
ADR-077 records this (an amendment 2 is expected).
