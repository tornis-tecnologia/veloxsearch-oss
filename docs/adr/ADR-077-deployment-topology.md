# ADR-077 — Deployment topology: data tiers and dedicated node pools

**Status:** proposed
**Date:** 2026-12-18

## Context

A deployment has had exactly one OpenSearch node pool since the start: component
`nodes`, roles `cluster_manager`, `data`, `ingest`, three replicas by default
(ADR-016). `k8s.rs` rendered it as a literal and a dozen places read it back as
`spec.nodePools[0]`: the edit form's sizing, the disk-resize guard, the restart
stamp, the node count every screen shows, and the pod lookups that diagnose and
remediate a stuck node (they matched the prefix `<name>-nodes-`).

Operators asked for what Elastic Cloud Enterprise offers: hot/warm/cold data tiers
with a lifecycle, and dedicated master, machine-learning, coordinating and
Dashboards capacity — at create, and changed later on a live deployment, which they
called strategic for administration.

What the OpenSearch operator (3.0.0, the vendored one) does with pool changes
bounds the design:

- A new pool is a new StatefulSet `<name>-<component>`; its nodes join through
  `<name>-discovery`.
- A pool removed from the spec is drained one node at a time once every remaining
  pool is ready — an allocation exclusion, a wait for zero shards, a voting-config
  exclusion for masters — which needs `confMgmt.smartScaler: true` (velox sets it,
  #161). The removed pool's PVCs are left behind.
- A change of roles, `additionalConfig` or resources is a new pod template; the
  StatefulSets are `OnDelete` and the operator's rolling restart takes one pod at a
  time, non-masters first, and a master only while `ready > (total+1)/2`.
- OpenSearch refuses to start a node without the `data` role that still holds shards.

## Decision

1. **The pool set is a type** (`src/topology.rs`, pure): `PoolKind` is one of `nodes`
   (hot), `warm`, `cold`, `masters`, `ml`, `coord`; Dashboards stays
   `spec.dashboards`. `Topology` parses the pools off a CR, renders them back in a
   fixed order, and `pool_of_pod` says which pool a pod is in by its whole name
   (`<deployment>-<component>-<ordinal>`), so a neighbour deployment's pods never
   match.
2. **`nodes` is the hot / default data pool, forever.** Every existing deployment
   has it; renaming it would be a new StatefulSet and a full data move. A
   one-`nodes`-pool topology with the three legacy roles is the legacy topology, and
   renders exactly what it rendered before this ADR.
3. **A save restates every pool and edits only the hot one.** `create_cluster` is
   also the save path and server-side applies the manifest whole; `nodePools` is
   atomic, so a pool the save leaves out is drained and deleted. The form's sizing
   edits the hot pool; the others, their roles, and every pool's restart stamp are
   carried as read. A pool whose component this console does not know refuses the
   save with its name instead of being pruned.
4. **Every count is over every pool.** Desired nodes is the sum of the spec's
   replicas; ready and updated are summed over each pool's StatefulSet (one not
   created yet counts zero). The edit form still shows the hot pool's size.
5. **Tiers** (the `observability` and `security` purposes only; `search` has no
   retention, ADR-028): `node.attr.temp` = `hot` / `warm` / `cold` on the pools, and
   an ISM policy hot (rollover) → warm at the hot days → cold at hot + warm days →
   **delete** at hot + warm + cold days, which replaces the ADR-062 retention value
   for a tiered deployment. Defaults 3 / 7 / 14 days. RAM:disk per tier, default /
   maximum: hot 1:16 / 1:32, warm 1:128 / 1:256, cold 1:512 / 1:1500. CPU follows
   memory: 1 vCPU per 4 GB on hot, masters and coordinating, per 8 GB on warm, per
   16 GB on cold, per 2 GB on ML and Dashboards; limit = 2 × request, floor 500m.
6. **Masters:** above 5 OpenSearch nodes a deployment always has 3 dedicated
   masters; at 5 or fewer `cluster_manager` stays on the `nodes` pool. The count is
   every OpenSearch node of every pool (hot, warm, cold, ML, coordinating), not the
   data nodes only; the dedicated masters themselves and Dashboards (not an
   OpenSearch node) are not counted. Never 2 —
   the restart guard above lets the second restart drop quorum.
7. **Day-2 changes are intents on the CR** (ADR-052's shape), walked by a pure
   planner only while the deployment is settled (ADR-050), one at a time, each with
   the cheapest safe mechanism: an in-place rolling restart for what OpenSearch
   tolerates (adding a role, removing `cluster_manager` from a data node, adding
   `node.attr.temp`), a new pool plus the operator's drain whenever data must leave
   a pool, and allocation moves by index setting so that drain finds the pool empty.
   Never remove `data` from a pool in place.

## Consequences

- Delivered in six PRs: the admin password (unrelated, same design); this model with
  no behaviour change; the wizard's tiers; the wizard's dedicated pools and the
  masters rule; day-2 resize and add/remove of ML / coordinating / Dashboards; then,
  after a live k3s spike of the voting-exclusion path, day-2 tiers and masters.
- Removing a pool leaves its PVCs; the day-2 planner owns their cleanup.
- A hand-edited CR with a pool this console does not model can no longer be saved
  from the console until that pool is removed or renamed — chosen over silently
  deleting its nodes.
- The capacity planner's per-preset arithmetic (ADR-016's three nodes) stays as it is
  until the wizard offers pools; it then sums the pools.

## Amendment 1 — tiers at create (PR3, issue #291)

What decision 5 and 6 became in code, and the rules the implementation had to add.

1. **The rules are one pure module, `src/tiers.rs`.** Lifecycle days, RAM:disk
   ratios, CPU from memory, the per-tier minimum nodes and the masters rule live
   there; `GET /api/tier_defaults` serves the same values, so the wizard refuses
   exactly what `api::parse_tiers` would.
2. **Hot always; warm and cold each optional.** A tiered deployment is hot plus
   at least one of warm and cold — hot + warm, hot + cold, or all three. Hot
   alone is the untiered deployment: today's create, flat ADR-062 retention, no
   `temp` attribute. The wizard shows one card per tier (the layout of the
   managed offerings): hot always, warm and cold behind *Add capacity*, each
   removable; it sends `tiers` only when warm or cold is added, so the default
   path's request is unchanged.
3. **Minimum nodes: hot 3, warm 2, cold 2.** An index keeps one replica, and a
   replica is only placed on a second node *of the same tier*; one warm node would
   leave every warm index yellow. The masters rule counts every OpenSearch node:
   above 5, 3 dedicated masters (fixed at 2Gi memory and 5Gi disk until PR4
   makes them editable) and the data pools drop `cluster_manager` — `nodes`,
   `warm` and `cold` become `["data","ingest"]`, `["data"]`, `["data"]`. Hot +
   warm + cold at the minimums is 7 nodes, so it always gets them; hot + one
   tier at the minimums is 5 and keeps `cluster_manager` on hot. The rule also
   holds for a hot-only **create** above 5 nodes (`Topology::untiered`: a
   `["data","ingest"]` pool plus the masters, no tier); up to 5 that create is
   the legacy pool byte for byte. A save never adds masters.
4. **The lifecycle is stamped on the CR** as `veloxsearch.ai/tiers`, naming
   only the tiers present (`hot=3d,cold=14d`, `hot=3d,warm=7d,cold=14d`); hot
   alone, or anything else, reads as untiered — the ADR-041/062 pattern: the intent lives on the
   CR, never in memory — and carried by every apply like the retention keys. Its
   total is stamped as the retention, source `override`. A request whose
   `retention_days` differs from the total is refused, and so is a day count
   for a tier not added (or an added tier without one).
5. **The ISM policy keeps the id `velox-retention`.** One state per tier present:
   `hot` (allocation to `temp: hot` without waiting, rollover) → the **first**
   tier after hot, warm or cold, at the hot days (allocation, read-only,
   force-merge to one segment, the snapshot the flat policy takes) → `cold` at
   hot + warm when both are present (allocation) → `delete` at the total, the end
   of the last tier. Each tier set has its own description, so the unstamped
   heuristic still recognises velox's policy. Drift is judged on
   every transition, in order, so 3/7/14 and 4/6/14 (same total) differ, and the
   fields OpenSearch adds on a GET do not.
6. **New indices start on the hot tier.** The shard balancer equalises shard
   counts, so an index with no `temp` requirement lands on the emptiest node —
   a warm or cold one. Three mechanisms, all idempotent: a catch-all legacy
   template `velox-tier-hot` (`*`, order 0) for every index no composable template
   claims; a sweep, at every profile apply, that requires `temp: hot` on every
   index that has no tier yet (system indices excepted, data-stream backing
   indices `.ds-*` included); and `tiers::pin_hot` on the composable templates
   velox writes itself on a tiered deployment (integration packages, the Mesh's
   Spec 2.0 data-stream templates, the `velox-metrics-<deployment>` series),
   since a matching composable template shadows every legacy one.
7. **A save keeps a tiered deployment's tiers.** The hot pool keeps the CPU it was
   created with (`Topology::with_hot(.., None)`): the size preset the edit form
   sends would otherwise rewrite it and restart every hot node. A save that
   changes the hot memory re-derives the CPU from it, and a save keeps the hot
   tier's rules (at least 3 nodes, at most 1:32). The edit form sends the hot
   pool's own node count, never the sum of every pool. A purpose change
   to `search` is refused; observability ↔ security keeps the lifecycle rather
   than resetting the retention to the purpose's default.
8. **The retention actions leave a tiered deployment alone.** "Apply the default to
   existing deployments" skips it (outcome `tiered`); "reset to default" is
   refused — either would write a flat policy over the tiered one. The retention
   status reports the lifecycle and no default to reset to.
9. **Not in this amendment (follow-ups):** the OTel stack's own policies stay flat
   (hot until deleted at the total); the sweep runs at profile apply only, so an
   index created by a path velox does not pin waits for the next one (a periodic
   sweep would close that); the tier days cannot be edited after create.


## Amendment 2 — availability zones (issue to be opened with the PR)

A deployment can spread over the cluster's servers, so losing one server loses
no data and, from 3 servers, stops nothing.

1. **A zone is a server**, a Kubernetes node that is Ready, not cordoned,
   without a `NoSchedule`/`NoExecute` taint and — when Longhorn is the storage
   — with a Longhorn node (`capacity::servers`, carried as
   `ClusterCapacity.servers`). Zones offered: 1 … min(3, servers); below 2
   servers there is no choice at all and the request is today's.
2. **One choice per deployment, and it multiplies.** Every pool spreads over
   the same zones — data tiers and the dedicated masters alike. A tier's node
   count is per zone and its total is that times the zones; the minimums
   (hot 3, warm 2, cold 2) and the masters rule (above 5 in all) hold on the
   totals, and each tier keeps at least one node per zone. From 3 servers the
   wizard starts at 3 zones, one hot node per zone (still 3 hot nodes).
   "N zones" means at least N servers: the spread keeps pods apart, it does
   not confine them to N servers.
3. **How a node knows its server: the downward API.** Every pool of a zoned
   deployment gets the env `node.attr.zone` from `spec.nodeName` (the
   OpenSearch entrypoint turns dotted env vars into settings), a
   `topologySpreadConstraints` entry on `kubernetes.io/hostname`
   (`maxSkew 1`, `DoNotSchedule`, `minDomains` = zones, `nodeTaintsPolicy
   Honor`, selecting the cluster and the pool), and the cluster gets
   `cluster.routing.allocation.awareness.attributes: zone`, so a replica is
   never on its primary's server. No new RBAC, works on operator 3.0.0 and
   3.0.0-alpha. Rejected: the operator's `general.nodeAttributes` from a node
   label (needs `get nodes` cluster-wide for every deployment's pods, 3.0.0
   only); one pool per zone pinned by `nodeSelector` (pods cannot leave a dead
   server, pools multiply, breaks this ADR's pool kinds). Cloud zones from
   `topology.kubernetes.io/zone` are left for later.
4. **The zone count lives on the CR**, read back from the hot pool's
   `minDomains` — no annotation. A save restates every pool as read, env and
   spread included, and re-inserts the awareness key when the CR is zoned:
   the Config tab rebuilds `general.additionalConfig` from its textarea, and
   losing the key would let new replicas share a server with their primary.
   One zone renders exactly the manifest of amendment 1.
5. **Admin only.** The server list behind the count (`GET
   /api/cluster_capacity`) is `AdminOnly`, and showing a tenant the cluster's
   shape would weaken ADR-044's isolation: a tenant scope asking for more
   than one zone gets a 400, and its deployments are created on one zone, as
   before. The create handler counts the servers at request time and refuses,
   naming the count, more zones than there are servers (a server cordoned
   since the wizard loaded).
6. **Exactly 2 servers is a warning, not a block.** Two zones on two servers
   keep a copy of every shard on each, but the server holding the majority of
   the masters (2 of 3, on hot or dedicated) stops the deployment when it
   goes; the size step says so and suggests 3.
7. **Cost accepted:** with `minDomains`, a server that is down while the
   deployment is created leaves its pods Pending until it returns. Changing
   the zones of a live deployment is day-2 work (#293/#294); a later save that
   changes the hot node count need not be a multiple of the zones — the spread
   still holds.

## Amendment 3 — CPU per pool (issue to be opened with the PR)

Every pool's CPU is the operator's to choose, at create and on a live
deployment: the console suggests a value and leaves the field open.

1. **One number per pool: the CPU request; the limit is twice it.** The rule
   the tiers already used (amendment 1), now the only one. Rejected: a
   request and a limit field (twice the inputs, and pairs to refuse), and
   request = limit (Guaranteed CPU like memory — pods lose today's burst and
   the cluster packs fewer).
2. **One map, `ClusterReq.cpu`**, keyed by pool component (`nodes`, `warm`,
   `cold`, `masters`, …) or `dashboards`, carries the CPU through the same
   apply as everything else (`nodePools` is atomic). Create and save alike.
   Checked in pure code (`tiers::parse_cpu`): unknown key → 400; floors 500m
   for an OpenSearch pool, 100m for Dashboards. A known pool the deployment
   does not have is refused by `Topology::with_cpu` (a save before anything
   is written; a create through its rollback).
   **The fit** (the person's call, 2026-12-29: "check the total, what is
   allocated and what is free, keep a safe margin for the OS"). For an admin,
   the pods the apply starts must fit what the servers have free, CPU and
   memory together (`capacity::fit`), or the request is refused with a 400
   naming the pool, before the CR moves. A server's free room
   (`capacity::server_rooms`) is its allocatable, less what every pod on it
   requests, less a margin for what the scheduler does not see — on k3s
   allocatable ≈ capacity, and the k3s server, kubelet and containerd are not
   pods: **10%, at least 500m of CPU and 2Gi of memory**. Only servers a
   deployment can use count (Ready, schedulable, a Longhorn disk under
   Longhorn). The pods (`Topology::demand`): every replica of every pool on a
   create, plus one Dashboards pod; on a save, only the pools whose CPU,
   memory or replicas change, which give their running pods' requests back
   to the servers they run on (the operator deletes a pod before recreating
   it), and Dashboards when its CPU changes (its Deployment surges, so
   nothing is given back). Placement is best fit, largest first — packing,
   so a set that fits is not refused for its order. A tenant is never
   checked against the cluster's servers (ADR-044, as in amendment 2); when
   the servers cannot be listed the fit is skipped, not the request failed.
   Not modelled: zones' hard spread, anti-affinity, a tenant's quota.
3. **Suggestions**: a hot size preset keeps its own CPU when untiered
   (small 500m, medium/large 1 — an untouched create is byte-identical);
   hot Custom, tiered hot, warm, cold and masters follow memory
   (`tiers::cpu_for`); Dashboards 250m (limit 500m, the limit it always had).
   A blank field sends nothing.
4. **Dashboards' CPU is carried.** An existing CR keeps the CPU its
   `spec.dashboards` carries (the `200m`/`500m` every earlier version wrote);
   only a new deployment gets the 250m default, and only a named CPU moves it.
5. **On a live deployment (the Config tab)** every pool the CR has, and
   Dashboards, is a row — nodes, memory and disk as facts, the CPU editable,
   the limit beside it. The deployment's status carries the pools
   (`ClusterStatus.pools`, read off the CR) so the table needs no second call.
   A save sends the CPU of exactly the pools whose CPU in effect differs from
   what they run with, and the server keeps every other CPU **as read**: the
   save path no longer restates the hot CPU from the size preset or
   re-derives it from a changed memory (`hot_cpu_on_save` is gone). Instead
   the form's hot field follows the suggestion while untouched — the
   preset's CPU after a size change (from memory on a tiered deployment), the
   memory-derived one after a memory edit — so changing a size still moves
   the CPU, visibly, and a save that edits only extra settings rewrites no
   CPU. The confirm dialog names the pools whose CPU changes; the operator
   rolls those, one node at a time, and nothing else for this. The save stays
   locked while the deployment is not settled (ADR-050).
6. **The forms run the fit.** The wizard and the Config tab read the
   servers' free room (`cluster_capacity.rooms`, admin only), show it — the
   largest server and the total, with the system's 10% kept out — and run
   the same best fit on the pods the request would start, at the CPU in
   effect (typed, or the suggestion a blank field stands for) and each pool's
   memory: the pool with nowhere to go is marked and Next / Save is blocked.
   The Config tab does not know where a pool's pods run, so it gives their
   current requests back to the largest rooms — optimistic; the server, which
   lists the pods, is the exact stop.
   *Known gap:* a tenant is not fit-checked (it never sees the servers) and
   its ResourceQuota is not checked; the room is a snapshot, so a pod another
   deployment starts meanwhile can still leave a rolled pod Pending, and the
   save lock (ADR-050) then keeps the Config tab from undoing it. Follow-up:
   check a tenant's quota, and let a deployment stalled on an unschedulable
   pod edit its CPU.

## Amendment 4 — dedicated ML / coordinating pools and Dashboards sizing (part of #292 / #293)

The topology model already read, rendered and carried `ml` and `coord`, and
`tiers.rs` already had their CPU rule; nothing created or edited them, and
Dashboards' memory was a literal (512Mi request / 1Gi limit). Decisions:

1. **Dedicated pools are optional, sized field by field:** node count,
   memory (request = limit), disk, and CPU (suggested from memory — 1 vCPU
   per 2 GB on ML, per 4 GB on coordinating — limit 2×, floor 500m). Defaults
   ML 1 × 4Gi / 20Gi, coordinating 2 × 4Gi / 10Gi; 1–10 nodes, the node
   memory bounds, a disk of at least 5Gi (`tiers::DEDICATED_*`, served by
   `GET /api/tier_defaults` → `dedicated`). The count is the total, not per
   zone (they hold no shards); on a zoned deployment a new one gets the same
   hard spread as every new pool, at create and when a save adds it.
2. **Roles:** ML is `["ml"]`; coordinating is `[]`
   (`topology::COORD_ROLES`). The CRD wants `roles` present, not non-empty.
   Checked live on operator 3.0.0 before this shipped: a pool patched in with
   `roles: []` booted Ready with no restart, logged `roles []`, joined the
   cluster, and `_cat/nodes` shows its `node.roles` as `-` (coordinating
   only). `Pool::from_value` reads `[]` back as `[]`, so a save never turns it
   into a data node.
3. **The masters rule counts them at create** (#292): hot + warm + cold + ML +
   coordinating > 5 ⇒ 3 dedicated masters
   (`Topology::with_new_dedicated`). **A save never adds masters**: moving the
   cluster manager is #294's migration, so a save that adds or grows a
   dedicated pool past 5 nodes proceeds as it is.
4. **A save adds, resizes or removes** ML / coordinating
   (`Topology::with_dedicated` / `without`; the body's `dedicated` map, an
   object = add or resize, `null` = remove). A resize keeps the CPU as read
   unless one is named (amendment 3's rule); the disk obeys the hot pool's
   resize guard (#16) — never shrinks, grows only where volumes expand. A
   removed pool is drained by the operator (`smartScaler`) — fast, no shards
   — and its PVCs stay behind; re-adding it reuses them. An edit the
   deployment cannot take (another pool, a pool it lacks, a CPU named for a
   pool it neither has nor adds in the same save, a disk shrink) is a
   `topology::PoolEditError`: a 400, like the fit's refusal.
5. **Dashboards' memory is one number** (request = limit, ADR-035), 1Gi on a
   new deployment, at least 512Mi; a CR keeps what it carries until memory is
   named, and one without any reads as 512Mi / 1Gi. **Its replicas (1–3)**
   live on the annotation `veloxsearch.ai/dashboards-replicas` (absent = 1),
   because `spec.dashboards.replicas` is 0 while the first-boot or
   remediation hold (ADR-063) is on: the hold's release starts the desired
   count instead of 1 (and clearing a stale hold raises replicas below it,
   never lowers them), and a save writes it only when no hold is on and
   someone asked for a count — a CR nobody sized keeps the replicas it
   stores. The fit counts every Dashboards pod that runs, at its CPU and
   memory, on a create and whenever its CPU or memory changes (its
   Deployment surges: nothing given back); a replica change at the same size
   counts only the replicas it adds. The status carries `dashboards_memory`
   and `dashboards_replicas`.
6. **The wizard** adds two collapsed cards after the tier cards (machine
   learning, coordinating) and memory / replicas on the Dashboards line; the
   masters line, the fit, the field checks and the memory / disk bars include
   them (Dashboards counted as memory × replicas). The Capacity screen's
   "how many more fit" estimate counts a Dashboards pod (250m / 1Gi) per
   deployment beside its 3 nodes.
7. **The Config tab** edits them in place: an ML or coordinating row has
   nodes, memory, disk and CPU fields (the CPU follows a memory edit, as the
   hot one does) and a remove action; a pool the deployment lacks has an add
   action that opens its row with the defaults; the Dashboards row edits
   memory and replicas beside CPU. A dedicated disk below what the pool has is
   refused in the form, every field is checked as the server checks it, and
   the fit counts the pods the save starts (an added or resized pool's
   replicas, giving back a resized one's current pods; Dashboards' desired
   replicas when any of its fields changes). A save that takes the deployment
   above 5 OpenSearch nodes without dedicated masters shows that dedicated
   masters are recommended — and proceeds (decision 3). The body names only
   the pools and Dashboards fields that change.
8. **The Overview lists every pool.** Its node table names each OpenSearch
   node's pool (`NodeStat.pool`, from `topology::pool_of_pod`), and lists the
   Dashboards pods beside the nodes (`ClusterMetrics.dashboards`, found
   through the Dashboards Deployment's own selector, never a name prefix):
   ready or the phase, and CPU and memory in use over their limits from
   `metrics.k8s.io` (Dashboards has no JVM heap; unknown, not an error, when
   metrics are off). The console's ClusterRole may list `metrics.k8s.io`
   pods for it.
