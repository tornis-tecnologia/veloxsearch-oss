# Changelog

All notable changes to this project are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
This project is pre-1.0: minor versions may carry breaking changes, and those
are called out explicitly.

## [Unreleased]

### Added
- **Dedicated machine-learning and coordinating pools, and Dashboards sizing**
  (ADR-077 amendment 4). The wizard adds an ML pool and a coordinating pool
  (coordinating-only nodes), each with its own node count, memory, CPU and
  disk, and sizes Dashboards' memory (one number, 1Gi by default) and
  replicas (1–3). `POST /api/create_cluster` and `/api/save_cluster` take
  `dedicated` (`ml` / `coord`: an object adds or resizes, `null` removes on a
  save) and `dashboards` (`memory`, `replicas`); `GET /api/tier_defaults`
  gains `dedicated` and Dashboards' `memory`, `min_memory`, `max_replicas`;
  the deployment list carries `dashboards_memory` and `dashboards_replicas`.
  New deployments' Dashboards reserve 1Gi (was 512Mi, with the same 1Gi
  limit); existing ones keep theirs until edited. The wizard's memory and
  disk bars count the dedicated pools, the masters they bring in and
  Dashboards' memory × replicas; the Capacity screen's "how many more fit"
  estimate counts a Dashboards pod per deployment.
  On a live deployment the Config tab adds, resizes and removes the ML and
  coordinating pools and sizes Dashboards (the save's confirm names a pool
  it removes); a save that takes the deployment
  above 5 nodes without dedicated masters says they are recommended (adding
  them to a running deployment comes with #294).
  The Overview's node table names each node's pool and lists the Dashboards
  pods beside the nodes (CPU and memory in use over their limits, ready);
  `node_stats` gains `pool` per node and `dashboards`, and the install
  manifest's ClusterRole may list `metrics.k8s.io` pods.

- **CPU per pool on a live deployment** (ADR-077 amendment 3). The Config tab
  lists every pool and Dashboards with its nodes, memory, disk and CPU; the
  CPU is editable (limit twice it), and a save changes, and restarts, only the
  pools whose CPU changed. The deployment list carries `pools`,
  `dashboards_cpu` and `dashboards_cpu_limit`. The tab shows what the servers
  have free and blocks a save whose rolled pods would not fit it (the fit
  below); the API refuses it with a 400, before any pod restarts.

- **CPU per pool at create** (ADR-077 amendment 3). Every pool the wizard
  creates — hot (preset or custom, tiered or not), warm, cold, the dedicated
  masters and Dashboards — has a CPU field that is always open: blank takes
  the suggestion shown (a preset's own CPU, else 1 vCPU per 4 / 8 / 16 GB of
  memory; Dashboards 250m), and what is typed is the request, with the limit
  twice it. At least 500m (100m for Dashboards). `POST /api/create_cluster`
  and `/api/save_cluster` take a `cpu` map; `GET /api/tier_defaults` gains
  `dashboards`. Existing deployments keep their Dashboards CPU.
- **A create or save must fit what the servers have free** (ADR-077
  amendment 3). For the console admin, every pod a create starts (and, on a
  save, every pod of a pool whose CPU, memory or node count changes) must fit
  a server's free room — allocatable less what its pods already request, less
  10% kept for the system (at least 500m of CPU and 2 GiB of memory) — CPU and
  memory together. The wizard shows the free room and marks the pool that
  does not fit before Next; the API refuses it with a 400 naming the pool.
  `GET /api/cluster_capacity` gains `rooms`.
- **Availability zones at create** (ADR-077 amendment 2). On a cluster with 2
  or more servers, the console admin picks in the wizard how many servers a
  deployment spreads over (1 to 3; 3 by default from 3 servers). Node counts
  become per zone and every pool — data tiers and dedicated masters — spreads
  over that many servers, with each OpenSearch node told its server and shard
  allocation awareness on, so a replica never shares a server with its
  primary. Exactly 2 servers warns about the master quorum. A single-server
  cluster sees no choice and creates exactly what it did before; tenants get
  one zone. `GET /api/cluster_capacity` gains `servers`.
- **Hot/warm/cold data tiers at create** (ADR-077 amendment 1, #291). The
  wizard's size step is one card per tier: hot is always there (a preset or a
  custom size, and its node count); for an observability or security
  deployment, warm and cold can each be added — hot + warm, hot + cold or all
  three — with their own nodes (at least 3 / 2 / 2), size (a memory ladder
  whose disk follows the tier's ratio, or custom up to 1:32 / 1:256 / 1:1500
  RAM:disk) and CPU (derived from memory unless set), and days (3 / 7 / 14 by
  default). Indices move through the tiers present — read-only, merged and
  backed up on entering the first one after hot — and are deleted at the end
  of the last; the total is the deployment's retention. New indices start on
  the hot tier. Above 5 OpenSearch nodes a deployment gets 3 dedicated
  masters, hot-only creates included. Hot alone, the default, creates exactly
  what it did before. `GET /api/tier_defaults` serves the rules.
- **Event normalization for Velox Mesh packages (OpenTelemetry + OCSF).** A
  Spec 2.0 stream may declare `schema: {family: otel|ocsf, ocsf_classes}`
  (registry spec §16). A normalized stream writes to
  `logs-<package>.<stream>-default` (OTel log model, semconv 1.45.0, the shape
  of Data Prepper's `logs-otel-v1`) or `ocsf-<package>.<stream>-default`
  (OCSF 1.10.0), through a per-version pipeline (`logs-nginx.access-1.0.0`)
  named in the agent's output. Index templates compose a shared base
  (`velox-otel-logs@base`, one `velox-ocsf-<class>@base` per class) and run a
  family final pipeline (`index.final_pipeline`); OCSF templates carry the
  cross-family correlation aliases (`host.name`, `user.name`,
  `client.address`, `process.pid`). The base and the OCSF vocabulary are
  vendored into the binary (`.github/scripts/vendor-normalization.sh`), like
  the plugin catalogue: the registry does not sign them. The agent exports
  `VELOX_HOST_NAME` and `VELOX_OS_TYPE`, which the compiler stamps on every
  normalized record, and the collector account gains one static regex grant
  for the normalized data streams — Data Prepper's `logs-otel-v1-*` and the
  OpenSearch OCSF integration's `ocsf-1.1.0-*` stay out of reach. Streams
  without `schema:` keep the `veloxagent-` names.
- **OpenSSF Scorecard.** A weekly `Scorecard` workflow publishes the
  supply-chain checks (signed releases, token permissions, branch protection,
  pinned dependencies) to the public API, with a badge in the README and the
  SARIF in code scanning.
- **`docs/COMPARISON.md` (and `.pt-BR`): VeloxSearch against Amazon OpenSearch
  Service and Elastic Cloud Enterprise**, feature by feature — install,
  creation, day-2, backup, security, collection, automation — from each
  vendor's public documentation as of 2026-12-02, with sources and the gaps
  VeloxSearch still has. The READMEs carry a one-table summary.
- **`SUPPORT.md`, `MAINTAINERS.md` and `ADOPTERS.md`.** Where to ask what, the
  response-time goal (first answer within three business days), who maintains
  the project, and a table adopters can add themselves to.

### Changed
- A save no longer rewrites a pool's CPU it was not given (ADR-077
  amendment 3): before, saving an untiered deployment reset its hot CPU to the
  size preset's, and a tiered one re-derived it from a changed memory. The
  Config form now proposes that CPU in the field and sends it, so the change
  is visible before it happens.
- **The READMEs (en, pt-BR, es) lead with what VeloxSearch replaces.** A
  one-line position ("self-hosted alternative to Amazon OpenSearch Service and
  Elastic Cloud Enterprise, on any Kubernetes cluster"), a link bar, a demo
  GIF of the current console (445 KB, was 4.2 MB of the pre-0.14 UI), current
  screenshots, a "How it compares" summary table, a "Community & support"
  section with paid support by VettorData, and a
  Maturity section that covers 0.16. The air-gapped line no longer
  contradicts INSTALL §2c, and the storage lines follow ADR-061 (Longhorn when
  present, otherwise the cluster's default StorageClass) instead of the
  superseded "Longhorn only".
- **ROADMAP** lists what shipped since 0.8, records stopping a deployment
  (hibernation) as an open question, and no longer says the SPA has no router.

## [0.16.1] - 2026-12-01

### Changed
- **`install.sh` is now the full installer.** `install-veloxsearch-full.sh` is
  renamed `install.sh` (ADR-075 amendment 1) and replaces the `velox` CLI
  installer that had that name, so the two install routes are two short URLs:
  `curl -fsSLO https://get.veloxsearch.ai/install.sh` for bare servers and
  `kubectl apply -f https://get.veloxsearch.ai/install.yml` for an existing
  cluster. The release no longer ships `install-veloxsearch-full.sh`; the
  `velox` CLI is downloaded directly (`velox-linux-amd64` + `SHA256SUMS`,
  INSTALLER.md).

### Fixed
- **A deployment can be restarted from the console.** There was no way to
  restart the nodes or Dashboards without changing configuration. *Restart
  deployment* is in the deployment menu and in a new *Operations* section of
  the Config tab, and `POST /api/restart_cluster` does the same.
  - The restart stamps `veloxsearch.ai/restarted-at` on the node pool and on
    Dashboards. The operator then rolls the pods one at a time, keeps the
    cluster-manager quorum, and waits for each pod to be ready, the same path
    as a configuration change.
  - The Activity tab shows the progress as *restarting*.
  - It is refused while the deployment is creating, upgrading or already
    restarting, and for two minutes after the last restart was requested,
    so a double click does not start a second wave.
  - A later save carries the stamp, so it does not restart the deployment
    again.
  - Stopping and starting a deployment is not part of this change: operator
    3.0 has no pause, so it needs its own design.

## [0.16.0] - 2026-12-01

### Added
- **`install.sh` is a release asset.** The velox CLI installer now ships with
  every release, listed in `SHA256SUMS`, so `get.veloxsearch.ai/install.sh`
  redirects to the release it installs instead of a separately deployed file.

### Fixed
- **Integration dashboards fail with "Could not locate that
  index-pattern-field".** The integration installers (1.x and Spec 2.0
  backends) wrote index patterns with only `title` and `timeFieldName`;
  OpenSearch Dashboards 3.x never fetches fields for a saved pattern, so every
  field-based panel failed even with data flowing. The field list is now read
  from `_fields_for_wildcard` and written with the pattern, as the OTel stack
  already did. Best-effort: with no index behind the pattern yet, it is written
  as before.

## [0.15.1] - 2026-11-30

### Added
- **A full installer for three bare servers (ADR-075).** The script is
  `install-veloxsearch-full.sh`, a release asset covered by `SHA256SUMS`.
  - Preflight runs on every node, then node preparation: open-iscsi, NFS,
    cryptsetup, the kernel modules, `vm.max_map_count`, swap off, the
    multipathd blacklist and the firewall.
  - It then builds a k3s HA cluster on embedded etcd, with `local-path`
    disabled, secrets encryption and etcd snapshots.
  - Longhorn is installed from the release's vendored bundle as the only
    default StorageClass, then the checksummed `install.yaml`.
  - It runs from node 1 over SSH (`install --peers`) or node by node
    (`init`/`join`/`platform`).
  - The release now also publishes `longhorn.yaml`.
  - One server works too, and `join --agent` adds machines as k3s agents
    (workers, no etcd), with the token on stdin; it is the single from-zero
    route in INSTALL.md and the READMEs. k3s is pinned at v1.36.6+k3s1.

## [0.15.0] - 2026-11-26

### Added
- **Velox Mesh and Velox Agent: collection from hosts outside the cluster
  (ADR-068 to ADR-074).** A fleet controller (`velox-mesh`) and a host agent
  (`velox-agent`) in their own workspace, `veloxagent/`, speaking OpAMP. The
  agent supervises the Fluent Bit the operator installed (ADR-069); policies
  are compiled by the core and rolled out with a revision, a dry-run and a
  rollback on the host.
- **The Mesh is a deployment's (ADR-072).** A *Velox Mesh* tab per deployment:
  the fleet (status, host, policy and revision, CPU, memory, last report,
  versions) with a status filter and per-agent remove; policies as a table
  bound to named OpenSearch and Mesh endpoints; an *Add agent* page with the
  enrol command completed for each distribution.
- **Installed from the console (ADR-072 amendment 5).** *Settings → Velox Mesh
  → Install in this cluster* applies `deploy/mesh/mesh.yaml` into its own
  `velox-mesh` namespace (Pod Security `restricted`), creates its database on
  the installation's Postgres, and is found by the core with no wiring;
  *Uninstall* removes it, optionally with its data. `VELOX_MESH_IMAGE`
  replaces the pinned image; `VELOX_MESH_URL` still points at a Mesh
  elsewhere.
- **Public URLs for agents (ADR-072 amendment 4).** In ingress mode every
  deployment gets `https://<name>-mesh.<domain>` (`/v1` and `/healthz` only)
  and both its routes are offered as endpoints. On an `sslip.io` domain
  without a TLS Secret they are marked insecure: `tls.verify Off` on the
  output and `velox-agent enroll --insecure`.
- **Registry Spec 2.0 packages (ADR-074).** The Data tab's catalogue is the
  registry's `packages/index.json`: per stream the operator picks paths,
  parser, processors and options in a generated form; the core verifies the
  signed manifest and its file inventory, compiles Fluent Bit YAML equal to
  the registry's reference compiler, and installs the backend (templates,
  pipelines, ISM, data stream, index pattern) before the revision that writes
  to it. Secrets travel to agents only, as environment variables. The plugin
  allowlist is vendored into the binary.
- **Collectors write with their own account (ADR-070).** `veloxagent-user`,
  limited to `veloxagent-*`, replaces the admin credentials on every
  collector, in-cluster and on hosts.
- Standing alerts are popups in a top-right tray, each one mutable.
- **Velox Agent 0.2.0: a host installer, one install root and a container
  image (ADR-069 amendment 1).**
  - `veloxagent/deploy/install.sh` detects the distribution and installs
    Fluent Bit from the upstream repository. It then downloads the agent from
    its own `velox-agent-v*` GitHub release, checked against SHA256SUMS and,
    with cosign, the signature.
  - The agent runs as a `velox-agent` user holding `CAP_DAC_READ_SEARCH`, so
    it reads logs the way Filebeat does and writes only its state.
    `--run-as-root` keeps Filebeat's model.
  - Everything lives in `/opt/velox-agent`.
  - `docker.io/tornistecnologia/velox-agent` is upstream's Fluent Bit image
    with the agent added, plus a `docker-compose.yml`.
  - *Add agent* offers three methods: script (default), Docker, and manual
    per distribution.

### Changed
- **The cluster's 1.x catalogue is no longer offered.** What it installed
  stays listed on the Data tab, to configure or remove; new integrations come
  from the registry's Spec 2.0 catalogue.
- Packages under Spec 2.0 require this release (`min_mesh_version 0.15.0`).
- **The agent's state is `/opt/velox-agent/state` by default**, no longer
  `~/.local/state/velox-agent`. `sudo velox-agent enroll` therefore lands
  where the service reads, and root hands the identity to the state
  directory's owner. Set `VELOX_AGENT_STATE` to keep an old location.
  `install.sh` moves an existing identity; `velox-agent doctor` names one it
  finds stranded.

### Fixed
- **Single-node Longhorn sizing is applied (#133, #185).** The bootstrap
  patches the Longhorn `Setting` value at the top level, where Longhorn reads
  it, instead of under `spec`.
- **One default StorageClass on k3s (#134, #186).** k3s re-marks `local-path`
  as default on restart; the bootstrap re-asserts a single default on an
  interval, and only demotes `local-path` while Longhorn is the default.
- Supply-chain gate: cargo-deny advisories cleared (#187); the `veloxagent/`
  workspace's deny pass allows path dependencies and takes `url` 2.5.9
  (RUSTSEC-2026-0592) (#190).

## [0.14.0] - 2026-11-08

### Changed
- **The console is a product shell: every screen has a URL (#182, ADR-067).**
  `/deployments`, `/deployments/new`, `/deployments/:id/:tab`, `/capacity` and
  `/settings`. F5 and Back keep their meaning, and an alert or a ticket can
  link to a screen. The old tab names (`edit`, `integrations`, `snapshot`,
  `security`, `auth`) still resolve, so existing bookmarks land.
  - Navigation is a sidebar of places with a breadcrumb top bar, an account
    menu (theme, language, sign-out) and a drawer on mobile.
  - A deployment's tabs are grouped by task: Overview, Data & integrations,
    Backup, Access, Configuration, Activity. Delete lives only in
    Configuration and the header ⋯ menu, still type-to-confirm.
  - The deployment list is a table with a fleet summary that filters, and the
    create wizard says how many deployments of the chosen size fit.
  - Errors stay on screen until dismissed and never show a check mark.
- **An unauthenticated page request redirects to `/login?next=<path>`**, and
  the console returns there after login. Only a plain in-app path is accepted
  as `next`; anything else, scheme-relative `//host` included, goes to the
  default screen.

### Fixed
- **The Overview no longer contradicts itself on a node-local volume.** The
  node rows, the storage tile and the trend read the capacity the same way: a
  node-local volume shows its data size and no percentage (it used to show
  2930% disk next to a 2.0 GB tile).

## [0.13.1] - 2026-10-27

### Added
- **Upgrade the OpenSearch operator from Settings, with an impact report first
  (#176, ADR-066).** When this release ships a newer operator than the one
  running, Settings → OpenSearch operator shows what the upgrade would do:
  - CRD fields and versions removed. A removed field that a deployment sets
    blocks the upgrade.
  - Each deployment's node pools. Each pool may restart once, and a pool of one
    is down while it does.
  - Deployments without a scheduled snapshot.
  - What blocks the upgrade: a deployment that is not green, a version upgrade
    in flight, an operator that is not Ready.

  The app keeps no standing cluster-admin. A cluster admin arms the button with
  a one-time `veloxsearch-operator-upgrade` binding. The app deletes it after
  the upgrade, success or failure, or after 30 minutes unused.

## [0.13.0] - 2026-10-27

### Changed
- **Integration packages are signed with a new key, `velox-registry-2026-10`
  (breaking for older cores).** The private half of `velox-registry-2026` was
  lost, so no package could be signed. The redis, rabbitmq and traefik fixes
  below could not reach the registry. The old key is removed from the
  compiled-in keyring rather than kept for an overlap: it can sign nothing new,
  and trusting a lost secret is a risk with no benefit. Every registry package
  is re-signed with the new key. Cores up to 0.12.x reject the re-signed
  packages as `UNKNOWN KEY`. Integrations they already installed keep running,
  but installing or updating one needs 0.13.0. See `keys/README.md`.

### Security
- Dependency updates for advisories published after 0.12.2: `rustls-webpki`
  0.103.16 (RUSTSEC-2026-0382, distrusted emSign intermediates),
  `webpki-roots` 1.0.11 (distrusted emSign roots), `ctutils` 0.4.6
  (RUSTSEC-2026-0385, non-constant-time masks) and `tokio` 1.54.1
  (RUSTSEC-2026-0386, `AsyncFd` I/O safety).

### Fixed
- **A new deployment no longer rolls all its nodes a second time (#160).** The
  vendored OpenSearch operator `3.0.0-alpha` changed each node StatefulSet's pod
  template seconds after creating it (it leaked its `opensearch.org/last-applied`
  annotation into the template), then restarted every node onto the "new"
  revision. Mid-restart its parallel-recovery mode recreated the StatefulSet
  with a different `podManagementPolicy` and rolled them all again. A create
  took 10–25 minutes and day-2 operations sometimes did not settle within
  15 minutes. Fresh installs now get operator `3.0.0` (chart 3.0.14), which
  fixes the leak (upstream #1523) and creates StatefulSets `Parallel` from the
  start, without recovery mode (upstream #1329). The CRDs only gain fields.
  Operator 3.0.0 also keeps a `Securityconfig: Ready` entry in the cluster's
  `componentsStatus` for good. VeloxSearch now reads `Ready` as done.
  Otherwise a new deployment would never count as settled and would hold back
  Dashboards until the 20-minute ceiling.
- **Dashboards no longer stays at zero replicas forever after an early boot
  (#160).** When the operator started Dashboards during the first-boot hold
  and it went Ready, VeloxSearch dropped the hold but left the cluster asking
  for 0 replicas. The operator then removed the serving Dashboards, and the
  deployment stayed "stuck at dashboards". The hold is now released at 1.
  Existing installs keep their running operator (ADR-057) and show the R9
  drift notice. Upgrading the operator by hand restarts each node pool's pods
  once, because the StatefulSet is recreated for the new `podManagementPolicy`.
- **Scaling a deployment down no longer deletes a node that still holds
  shards.** The CR never turned on the operator's smart scaler
  (`spec.confMgmt.smartScaler`), so a scale-down deleted the highest-ordinal
  node at once. If that node held the only copy of a shard, the index went
  red. The operator now excludes the node, waits until it holds no shard, and
  only then removes it. An existing deployment picks this up on the save that
  scales it (#161).
- **Redis 7 logs parse.** The pipeline's stock `REDISTIMESTAMP` has no year and
  Redis 7 writes one, so no line parsed. The timestamp now takes an optional
  year (registry package `redis` 1.0.1).
- **RabbitMQ warnings and errors parse.** RabbitMQ colours every line above
  `info` with ANSI codes, which failed the grok (~half of real logs, and exactly
  the interesting half). The codes are stripped first (registry package
  `rabbitmq` 1.0.1).
- **Traefik's own log lines parse.** Traefik's application log (startup,
  provider and error lines) shares the stream with the access log, is
  ANSI-coloured, and matched no pattern (~7% of a real traefik index). The codes
  are stripped first and the lines parse into `level` and `traefik_message`,
  their time into `@timestamp` (registry package `traefik` 1.0.1).
- **A dead collector no longer reads as "receiving".** `monitoring_status`
  derived `receiving` from the index's lifetime document count, so in the
  0.12.1 password-reset outage every collector got 401s while the UI stayed
  green. `receiving` now means a document with `@timestamp` in the last
  5 minutes (60 of the agents' 5 s flushes), and the response adds
  `last_doc_at` and a `state` code (`waiting`, `receiving`, `stale`,
  `untimed`); `doc_count` is unchanged. The Integrations tab shows "no recent
  data" with the time of the last document.
- **The OTel stack's stuck-ReplicaSet recovery runs on a real install.** It
  lists and deletes ReplicaSets in `velox-agents`, but the runtime Role there
  granted no access to them, so every attempt was logged as `forbidden` and the
  stack stayed stuck on the missing ServiceAccount (#125). The Role now grants
  `list` and `delete` on `replicasets`. Applies with the next `upgrade.yaml`.

## [0.12.2] - 2026-10-15

### Fixed
- **The postgres integration no longer indexes the platform's own database
  logs.** Its `*postgres*` glob also matched `veloxsearch-postgres-0` in the
  platform namespace, mixing platform internals into the customer's
  `postgres-logs`. Every service-scoped tailer now excludes the platform
  namespace (the catch-all `kubernetes` tailer is unchanged). Applies on the
  next install of the integration.
- **An admin-password reset no longer silently stops every collector.** Fluent
  Bit agents and the observability stack's Data Prepper and exporter kept the
  password they were installed with, so after a reset every `_bulk` was a 401
  and ingestion dropped to zero while the integration still reported data
  arriving. The sampler now carries a reset over to every collector of the
  deployment once OpenSearch accepts the new password, and restarts their pods.
  A reset the backstop rolls back (ADR-064) never reaches them.
- **Parallel integration installs and uninstalls no longer lose each other's
  state.** The `monitors` and `integration-versions` annotations were updated by
  read-modify-write with no concurrency check, so of several concurrent catalog
  calls the last writer won: an installed integration could run without being
  listed, and an uninstalled one stay listed as installed, with every call
  answering 200. Updates are now pinned to the `resourceVersion` they read and
  retried on conflict.
- **A pod that started before its credentials Secret existed no longer stays in
  first-run mode for good.** The auth state was probed once and cached for the
  life of the process, so such a pod served `/setup` and refused every login
  until restarted, logging nothing. A first-run verdict is now re-checked after
  2 s, and known credentials every 30 s (so a password changed through another
  replica reaches this one too); a failed probe keeps the state already known.
- **Enabling scheduled snapshots no longer stalls the first scheduled
  snapshot.** Saving a snapshot configuration rolls every node, and the policy
  was created at once, so its first run fired into a rolling cluster and
  OpenSearch's snapshot management held it in `CREATION_START` for about 35
  minutes. When a save restarts the nodes, the policy now waits on the
  deployment (`veloxsearch.ai/snapshot-policy-pending`, no credentials) and is
  applied once the roll has settled. The snapshot tab shows it as `PENDING`
  meanwhile.

### Security
- **The deployment's admin password is no longer stored in agent ConfigMaps.**
  Collector configs say `HTTP_Passwd ${VELOX_OS_PASSWORD}`; the value comes from
  the Secret `velox-agents/velox-agent-<deployment>-creds`. Collectors installed
  by an earlier release are rewritten in place on upgrade.
- rustls 0.23.45 -> 0.23.46 (RUSTSEC-2026-0346, -0347, -0348, -0349).
- `cargo deny` ignores RUSTSEC-2024-0449 (unsafe-libyaml unmaintained): it is
  pulled in by kube-client's serde_yaml and has no safe upgrade.

## [0.12.1] - 2026-10-01

### Added
- OpenLDAP and MinIO test satellites under `tests/satellites/` for local auth-provider
  and snapshot verification.
- ADR-065: proposal for Longhorn by default with an opt-out.

### Fixed
- **Client conditions no longer answer 500 (#140).**
  `POST /api/otel_stack_credentials` and `POST /api/reset_otel_credentials`
  on a deployment without the observability stack now answer **404** ("the
  observability stack is not installed on …"). `POST /api/reset_retention` on
  a deployment that has not settled (ADR-050) is refused at once with **409**
  ("the deployment is still changing"), as the admin-password reset is
  (ADR-064); it used to wait about a minute and forward OpenSearch's ISM
  refusal as a 500. `POST /api/apply_default_retention` reports such a
  deployment as a skipped `unsettled` row instead of an `error`. An unknown
  recipe on `POST /api/apply_recipe` and a malformed integration id on
  `POST /api/catalog_install` / `catalog_uninstall` are now **400**.
- **Copy buttons claimed success they could not know (#141):** the clipboard
  write was neither awaited nor caught, so a denied clipboard became an
  uncaught page error, and on a plain-HTTP origin (no Clipboard API) nothing
  was copied while the UI said "copied". Every copy button now goes through
  one helper that awaits the write, falls back to the legacy copy path, and
  reports what really happened. On failure the field shows the full text,
  selected, with "press Ctrl+C", and the toast is marked as a failure. The
  once-shown generated admin password's dialog no longer closes on a copy
  that failed.
- **One render error blanked the whole app (#141):** an auth-provider test
  answer without `checks` was enough. The answer is now guarded, and the app
  shell and each view sit behind an error boundary. A crash replaces only
  that view with a translated message and a reload button; the header and
  navigation keep working, and navigating away recovers.
- The theme toggle, language button, copy buttons and secret show/hide
  buttons had English-only tooltips or labels; they are translated in
  pt/en/es (#141). `tests/frontend_robustness_check.py` covers all three
  fixes against a stubbed API, with no cluster needed.
- **A create that failed on its route left the deployment running (#139):**
  with ingress mode saved for a class the cluster did not have (no Traefik,
  no `ingressroutes.traefik.io` CRD), every create answered 500 `applying
  opensearch route: ... 404` after its `OpenSearchCluster` was already
  applied, so the "failed" deployment bootstrapped anyway and held the
  cluster's capacity, and each retry added another. A create is now whole or
  gone: when any step after the first write fails, what it wrote (CR, routes,
  Secrets, data volumes) is removed before the error is answered, and the
  message says so. Before anything is written, create and save refuse with a
  409 naming the problem when the stored access settings ask for a route the
  cluster cannot take. Settings → Access refuses (400) to save ingress mode
  with a class the cluster does not list, or `traefik` without its
  IngressRoute CRD, and the screen says why and disables Save instead of
  offering made-up classes. Deleting a deployment now reports a failed CR
  delete instead of answering 200.

## [0.12.0] - 2026-09-29

### Upgrade notes
- **GitOps with pruning (Argo CD, Flux): own `veloxsearch-env` BEFORE you
  bump to this release, or the sync DELETES it.** `upgrade.yaml` no longer
  carries the `veloxsearch-env` ConfigMap (#128). A tool that renders
  `upgrade.yaml` and prunes will remove the ConfigMap; the next Pod then
  cannot start and your settings are gone. Add the ConfigMap, with the values
  you run today, to your own overlay (or annotate it
  `argocd.argoproj.io/sync-options: Prune=false`) first. See DEPLOY.md,
  "GitOps installs". `kubectl apply -f upgrade.yaml` users need do nothing.

### Added
- Release notes now open with an **Upgrade:** line that says whether
  `kubectl set image` is enough or `upgrade.yaml` has to be applied, with the
  RBAC, config and other manifest changes listed. `deploy/manifest-changes.sh`
  compares the previous release's `install.yaml` with the new one, ignoring
  the image reference, and CI writes the same verdict for every PR to its job
  summary. See "When is an image-only upgrade enough?" in `docs/DEPLOY.md`.
- `GET /api/cluster_profile[?names=true]`: a read-only cluster profile
  (ADR-060, #59). It is one bounded JSON document covering size, shape, load
  and health: host nodes and storage for the admin, per-deployment indices,
  shards, disk-watermark headroom and restarts, live rates, and p50/p95 over
  the sampler's retained window. Tenants get their own deployments plus
  their quota. Node, deployment and tenant identities are keyed pseudonyms,
  and real names are added only on opt-in. The fields come from a single
  allowlist (`profile::FIELDS`) that tests enforce in both directions, and a
  canary test asserts that no credential, host, address, URL, document body
  or free text can appear. The profile is only ever sent as that response;
  nothing is pushed. Schema: `docs/cluster-profile.md`.
- Capacity view: **Download cluster profile**. It previews the exact JSON,
  offers a names on/off toggle that refetches, and saves the previewed bytes
  from the browser with no second request. Strings are translated into
  pt/en/es, and `tests/profile_dialog_check.py` covers the dialog.
- The metrics sampler also records `query_total`, `gc_old_millis` and
  `gc_young_millis`. These fields are additive, and older samples simply
  lack them.

### Changed
- **The OTel observability stack's retention follows the deployment's
  (ADR-062 §6):** its three ISM policies used a hardcoded 30/90 days and
  ignored the retention default. They now take the deployment's value (the
  CR annotation, else the installation default, else the built-in), use the
  same apply-once rule as `velox-retention` (a policy edited inside
  OpenSearch is left alone), and are covered by "apply default to existing
  deployments" and "restore default". The deployment's retention panel and
  the apply report show one row per stack policy. An upgrade does not rewrite
  existing stack policies. They change only on a stack install or through
  those two actions.

### Fixed
- **One wedged recovery could arm several remediations at once (#135):**
  the #27, #96 and #46 remediations read their cooldown log, released the
  lock, decided, and only then wrote their placeholder. The sampler and each
  API reader run these diagnoses concurrently, so every pass in that window
  armed its own bounce (four within 90 ms on a live cluster). The decision
  and the claim now happen under one lock guard; a test races eight passes
  and requires exactly one to arm.
- The Kubernetes Events integration indexes events again (#104). Every event
  was rejected with `mapper_parsing_exception` ("field name cannot contain
  only the character [.]"): raw Event objects carry `metadata.managedFields`
  and other empty maps that flatten to dot-only field names, so the
  `k8s-events` index stayed empty and its dashboard could not resolve its
  fields. The core now ships a static Lua filter that drops `managedFields`
  and prunes empty maps, adds the `[FILTER]` stanza that calls it to every
  k8s-events collector config it deploys (built-in recipe or registry
  package alike), and mounts the script next to the config. The package
  template is unchanged, so no registry update is needed. Collectors created
  before this fix are repaired on the next start of the app; collectors the
  app does not manage are left alone.
- **Self-serve signup never provisioned tenant isolation (#122):** the
  runtime ClusterRole in `deploy/install.yaml` had no grant for
  `resourcequotas`, `limitranges` or `networkpolicies`, so the server-side
  apply of every tenant's ResourceQuota, LimitRange and default-deny
  NetworkPolicy set was forbidden. Tenants got a namespace and no walls, and
  signup still reported success. The ClusterRole now grants `get`, `create`
  and `patch` on those three resources (no `update`, no `delete`), and
  `upgrade.yaml` carries it. A test fails the build if a tenant template kind
  is not appliable by the shipped ClusterRole.
- **A failed tenant provisioning was only a log line (#122):** tenants whose
  latest provisioning outcome is not a success are now listed to the admin
  as a notice (`bootstrap_status.unisolated_tenants`) and re-provisioned at
  startup, then after 5 min, 15 min, 1 h and every 6 h. Existing tenants
  created before this fix are provisioned on the first start of the new
  release. Signup itself is unchanged.
- The metrics sampler no longer averages OpenSearch's `-1` ("unavailable",
  e.g. cgroup-confined CPU) into CPU and heap. It averages the nodes that
  answered, and records nothing when none did.
- Installing the OTel observability stack on a platform where no log recipe
  was ever enabled left all five components at 0 ready: their pods run as
  `velox-agents/velox-agent`, which only the log-agent path created (#125).
  The stack install now ensures that ServiceAccount and its RBAC through the
  same `agents::ensure_rbac`. A stack already stuck on it recovers on the
  next status read or re-install, which recreate only this stack's
  ReplicaSets whose pod creation failed on that missing account.
- Uninstalling the OTel stack returned HTTP 500 (#126). Reverting its
  OpenSearch Dashboards keys was a server-side apply of an empty map. When
  those were the last keys, that left `additionalConfig: null`, which the
  CRD rejects (422). The revert is now a merge patch that deletes exactly the
  keys the stack set, so an emptied map stays `{}`. Turning the
  next-generation UI off reverts its own keys the same way.
- After "restore default", an OTel stack index could stay on the old
  version of its ISM policy (seen on the service map) while the policy
  itself moved on (ADR-062 §6). The re-attach was a single `change_policy`
  on the index pattern whose response was never read, so a per-index refusal
  was lost. It now asks `explain` which indices each policy governs, under
  its pattern and, for the service map, its physical index name too, and
  moves the ones on an older version by name. It reads the response and
  retries refused indices a bounded number of times. It also runs when the
  policy was already current, so a later pass catches up an index an earlier
  one missed. Whatever is still refused shows in that policy's row of the
  apply report.
- **Upgrading reset the operator's settings (#128):** applying a release's
  `upgrade.yaml` re-applied the `veloxsearch-env` ConfigMap with the shipped
  defaults, so values the operator had set there (`VELOX_PG_ENABLED`,
  `VELOX_MULTITENANT_AUTH`, SMTP, …) reverted on every upgrade; turning
  multitenancy off broke tenant sign-in. `upgrade.yaml` now leaves the
  ConfigMap out: `install.yaml` creates it once and it is the operator's from
  then on. Every key has a default in the binary equal to the shipped value,
  so a release that adds a key needs no ConfigMap change; a test fails the
  build if a shipped key lacks one or if an env var would need a ConfigMap key
  to exist. The N-1 → N upgrade lane sets a non-default value before the
  upgrade and asserts it reaches the new Pod unchanged (ADR-057).

## [0.11.0] - 2026-09-27

### Fixed
- **The stuck-recovery remediation could still bounce a node that only
  receives (#27/#96):** when its per-index lookup of the recovery source
  failed or found no stalled row, it fell back to the node holding the
  INITIALIZING replica, which is the receiver. Seen on OpenSearch 3.7.0: it
  bounced `nodes-0` while every stalled recovery came from `nodes-1`, and the
  stall stayed. The remediation now reads active recoveries cluster-wide,
  bounces the node that is the source of the most recoveries stuck in `init`
  at 0 bytes, checks that this node name is one of the deployment's node
  pods, and logs the per-source counts it used. If there is no such source,
  the top count is a tie, or the name matches no pod, it bounces nothing and
  logs why.
- **The stuck-recovery remediation bounces the recovery source, not the
  target (#27/#96, #109).**
- **The restart-wave watch could read a moving recovery as stuck (#96):**
  without `bytes=b`, OpenSearch reports the recovered bytes as `208b`, which
  was read as 0, the stuck signature. The watch now asks for raw bytes and
  reads both forms. A byte count it cannot read no longer counts as zero.
- **A recovery-throttle raise had no upper bound (#27/#96):** the raised
  `node_concurrent_recoveries` was handed back only once every recovery had
  settled. It is now also handed back when the remediation's 30-minute
  episode ends. If the recoveries are still stuck by then, the next pass
  starts a new episode.
- **The Dashboards hold's 20-minute ceiling could release in the middle of a
  rolling restart (#46, ADR-063):** a post-bootstrap roll that ran past 20
  minutes had its hold released 19s after a node pod was re-created, and
  Dashboards migrated on a red cluster. The ceiling now fires only once
  every node is ready on the current revision and no node pod has been
  created for two minutes. A cluster that stays yellow for good (for
  example on single-copy storage) still gets its Dashboards at 20 minutes.
- **The admin-reset backstop stopped watching after its restore (#115,
  ADR-064):** it dropped the pending marker and the kept previous password
  as soon as it restored, before the restore's own securityconfig Job had
  run, so a failure of that Job went unseen. The backstop now watches the
  restore until its Job succeeds and retries once (deleting the failed Job
  so the operator runs it again, which needs a new namespaced `delete` on
  `batch/jobs`). After that it marks the reset stalled on the CR, and a
  new reset is refused with a 409 whose message says so (the SPA still
  shows its generic "busy" text for every 409). The kept password is
  dropped only on a confirmed success or an hour after the latest nudge.
- **An admin-password reset during a rolling restart could take a deployment
  down for good (#115, ADR-064):** the operator's one-shot securityconfig Job
  failed against a cluster that was still rolling. The node probes had already
  switched to the new password, so every node went unready, and the operator
  never retries that Job. A reset is now refused with 409 unless the deployment
  has settled (ADR-050) and no earlier reset is pending. If the operator cannot
  be nudged, the Secret is rolled back and the error says the password was not
  changed; before, the API returned 500 with the password already changed. If
  the securityconfig Job fails anyway, the previous password (kept in the
  credentials Secret for the reset window) is restored and the nodes recover.
  `tests/day2_check.py` now waits for `settled`, not just `green`, before the
  password step, and asserts the 409 during a roll.
- **The Dashboards first-boot fix now sticks (#46):** the 0.10.5 run showed
  the operator reverts the `Recreate` strategy and startup budget on its
  Deployment within a second, and it reverted the remediation's 0/1 scale the
  same way. The operator's CR has no probe or strategy field, so the fix now
  goes through `spec.dashboards.replicas`.
  - **First boot:** a new deployment's Dashboards is held at zero replicas.
    The hold is released once velox's own verdict says everything but
    Dashboards has settled and the node pool has been still for two
    minutes, or once the cluster is 20 minutes old and initialized with its
    nodes no longer rolling. It no longer uses the operator's lagging
    `health`. The first migration
    therefore runs on a settled cluster.
  - **Enforcement:** the operator's first update of a new CR drops a zero
    `replicas` (`omitempty` plus the CRD default of 1), so a post-create
    watch and the metrics sampler write it again. A Dashboards that is
    already serving is never scaled down, and a save never changes
    Dashboards replicas.
  - **Remediation:** the `.kibana_1` remediation holds and releases through
    the CR, and it now actually arms. A deadlocked Dashboards is killed by
    its startup probe, exits 0 and restarts at once, so it never showed the
    `CrashLoopBackOff` the trigger required. On an otherwise settled
    cluster, the stall that arms it was also never measured. The trigger is
    now three restarts with the last one within 15 minutes.
  - **Removed:** the Deployment patch, and the runtime `patch` grant on
    Deployments (ADR-063).
- **Upgrading could re-install the OpenSearch operator, grant cluster-admin
  back, or downgrade (#54, ADR-057):** bootstrap applied its vendored operator
  bundle (CRDs included, force-applied) whenever the operator was not Ready at
  the moment it probed — which an operator restarting during a rollout is.
  Bootstrap now installs only what is **absent**; an installed component that
  is not Ready is waited on and reported, never re-applied. Upgrades no longer
  grant cluster-admin: DEPLOY.md's upgrade applies the release's new
  `upgrade.yaml` (below), and a `veloxsearch-bootstrap` binding re-created by
  re-applying `install.yaml` is revoked again by the running app once bootstrap
  is complete. `deploy/install.yaml` once pinned 0.8.1 while the crate was
  0.9.0 (so did the 0.9.0 `velox` CLI, which embeds it); CI now fails when its
  tag is not `Cargo.toml`'s version, and the release gate refuses a version
  lower than the previous release.

### Added
- **Default retention per purpose (ADR-062):** Settings has an admin-only
  "Default retention" block (observability and security days; out-of-box 30
  and 90, the previous fixed values). The create wizard shows the effective
  default for the chosen purpose and accepts a per-deployment override, stamped
  on the CR together with whether it inherits the default or was chosen for
  that deployment. An admin action applies the default to the existing
  deployments that inherit it (never to one given its own value) and reports
  per deployment what happened. Each deployment's Edit tab shows its
  retention, whether the policy was customized, and a "restore default" button.
- **`upgrade.yaml` release asset (ADR-057):** the release's `install.yaml`
  without the one-time `veloxsearch-bootstrap` cluster-admin binding, derived
  by `deploy/upgrade-manifest.sh`. Use it to upgrade; `install.yaml` stays the
  first-install manifest.
- **Operator drift is reported (R9, ADR-057):** the conformity report and a
  notice above the main navigation show when the running operator's image
  differs from the one this release vendors. Warn-only; nothing is changed.
- **N-1 → N upgrade lane** (`.github/workflows/upgrade.yml`): installs the
  previous release on minikube, brings a deployment to green, rolls the
  candidate out with `upgrade.yaml`, and asserts the operator, CRDs and
  `OpenSearchCluster` specs are unchanged and no cluster-admin was granted —
  plus a variant that scales the operator to 0 and re-applies the full
  `install.yaml`.
### Changed
- velox no longer overwrites a `velox-retention` ISM policy that the user
  edited inside OpenSearch. Saves, retries and upgrades leave a customized
  policy alone (ADR-062). Only "restore default" replaces it.

## [0.10.5] - 2026-09-24

### Changed
- `velox init --pull-token` is deprecated and now prints a deprecation
  warning (the pull Secret it creates has no effect on the default catalog);
  every doc that taught the flag now leads with the manual `velox-pull`
  Secret procedure, canonical in SECRETS.md (#74).

### Fixed
- A rolling restart wedged on a recovery stuck in `init` now actually gets
  remediated on fresh installs. The #27/#96 remediation armed, but its pod
  bounce was forbidden: the runtime RBAC had no pod `delete`, and only
  installs still holding the bootstrap cluster-admin binding could bounce.
  The grant is namespaced to `veloxsearch-system`, never cluster-wide.
- The Dashboards survivability patch (#46) lands again. Setting `Recreate`
  by server-side apply collided with the API server's defaulted
  `rollingUpdate`, and the whole patch was rejected, including the
  30-minute startup-probe budget. The strategy now goes through a merge
  patch that removes `rollingUpdate`.
- `tests/journey_check.py` addresses detail tabs inside the deployment's own
  `nav.tabs`, and `tests/day2_check.py` expects the #80 anti-enumeration
  refusal (`deployment not found`).

## [0.10.4] - 2026-09-21

### Added
- Stalled deployments now show the real blocker on the stalled view: a
  probe-kill loop (the kubelet restarting the container on failed startup
  probes) surfaces as a first-class fact with per-pod restart counts, the
  last terminated reason and exit code — read from the pod object the app
  already lists, no new RBAC and no logs (#97).

### Fixed
- Rolling restarts no longer wedge on security-index peer recovery stuck in
  `init` — the #27 remediation now covers restart waves (#96). While the
  operator's `RollingRestart` is in progress, a recovery sitting in `init` at
  0 bytes past 10 minutes arms the same proven remediation (transient
  `node_concurrent_recoveries` raise + bounce of the one node holding the
  wedged shard), and the raised setting is handed back once the recoveries
  drain. The stalled banner already names the recovery and the bounced pod.
- Storage usage on the deployment Overview shows the actual OpenSearch data
  size and marks capacity as not enforced under node-local provisioners
  (local-path), instead of summing each node's whole root disk against the
  PVC requests and printing figures like 164% (#95).

## [0.10.3] - 2026-09-20

### Changed
- **Deployment storage is now flexible: Longhorn when present, otherwise the
  cluster's default StorageClass** — node-local defaults create with a
  durability warning instead of refusing; only a fully StorageClass-less
  cluster triggers the Longhorn bootstrap (ADR-043 amended, #88).
- install.yaml ships `service/veloxsearch` as NodePort 30080 — the UI answers
  at `http://<node-ip>:30080` on any cluster, with or without an Ingress
  controller (#87).

### Fixed
- Bundled postgres PVC uses the cluster default StorageClass instead of
  pinning `longhorn` — postgres-0 no longer sits Pending on fresh clusters
  before bootstrap (#86).

## [0.10.2] - 2026-09-16

### Fixed
- **Deployment routes follow the stored access config on startup:** existing
  deployments only got their Ingresses when Settings → Access was saved, so a
  `veloxsearch-config` ConfigMap restored after a cluster rebuild, applied by
  GitOps or edited with kubectl left every deployment on port-forward until
  someone pressed Save on an unchanged form. The app now runs the same
  backfill once at startup (best-effort, never blocks serving), and the
  Settings save path shares that code.

## [0.10.1] - 2026-09-16

### Fixed
- **Cluster-health series keep the newest samples (#65):** the raw-sample
  query sorted ascending under a 10,000-hit cap, so a window holding more
  samples than that returned the oldest page and dropped the newest — a full
  7-day window at the default 60s cadence lost its last ~80 minutes. The query
  now pages newest-first; the charted series is unchanged below the cap.
- **Release tags are created on the released commit:** the release job did
  not name a target commit, so GitHub created the tag on the default branch
  (`develop` since #72) and `v0.10.0` points at `541844f` instead of the
  `main` commit `c7495d0` it was built from. The two trees are identical, so
  the released content is unaffected; the tag cannot be moved because release
  tags are protected. The job now tags `github.sha`.

## [0.10.0] - 2026-09-15

### Added
- **Which build is serving, in the app (#55):** a new admin-only
  `GET /api/build_info` returns the version and git commit compiled into the
  binary. No env var on the Deployment can change them, and a local build
  without a commit reports "commit unknown". It also returns the image digest
  the kubelet reports for the app's own Pod, the operator image, and the
  integration catalog source. Settings has an "About this installation"
  block, with a short digest and a copy button, and the top bar shows a
  `v<version> · <commit>` chip. Release images get the commit through
  `VELOX_BUILD_COMMIT`. `install.yaml` now passes `POD_NAME` through the
  downward API, used only to locate the Pod. `min_core_version` refusals
  quote the same version string, and the smoke lane asserts that
  `build_info.version` matches the release it installed (#76).
- **An install report form and an external validation brief (#60):** a new
  "Install report" issue form captures distribution, Kubernetes version,
  resources, the commands run, time to a first green deployment and every
  point of friction. `docs/EXTERNAL-VALIDATION.md` (and `.pt-BR.md`) is the
  brief for first-time installers working from the README alone, with a
  separate section for security review of the published surfaces.
- **Three proposed ADRs, documentation only (#57, #58, #59):** ADR-058
  (multiple integration catalog sources with per-source pinned keys), ADR-059
  (collector configuration for sources outside the cluster) and ADR-060
  (a bounded, pseudonymised cluster profile export). Nothing in this release
  implements them.

### Changed
- **K3S monitoring is a choice, not a baseline (#52):** every non-search
  deployment used to ship the `kubernetes` monitor unconditionally — the
  wizard's data-sources step was gone, `sources` was hardcoded on, and the
  create path re-seeded it on any empty selection. The Review step now shows
  a default-checked toggle ("K3S monitoring (this cluster)"), and an empty
  monitor selection — unchecking it, or an API create with no monitors — is
  respected verbatim: the deployment comes up with no collector, the
  Integrations tab remains the enable path, and the overview says
  "no monitors installed" honestly (#47).
- **The READMEs lead with the install command (#61):** what VeloxSearch is,
  the AGPL in plain words, the single `kubectl apply`, a "starting from zero"
  path (new `docs/INSTALL.md` §0), four static screenshots in place of the
  demo GIF (now referenced from INSTALL.md), benefits, the roadmap and the
  demo-request link — in all three languages.
- **`develop` is the integration branch (#72):** feature PRs now target
  `develop`, and every push there runs the full CI set including the Smoke
  (minikube) job; `main` is release-only and a promotion that changes
  `version` in `Cargo.toml` publishes. Contributor-facing only — see
  `CONTRIBUTING.md`.

### Fixed
- **A double-clicked "Create cluster" could create two deployments (#56):**
  the wizard only disabled its submit button when the create was going to
  install Longhorn, so on the common path the button stayed live while the
  request was out. Every create generates a fresh `<name>-<suffix>`, so a
  second click was not a re-apply — it was a second deployment with its own
  deferred provisioning. The button now disables from the first click and
  shows "Submitting…" with a spinner, re-arming if the create fails, and the
  backend refuses a create of the same name in the same namespace with 409
  while an earlier one is still being handled. `tests/create_submit_check.py`
  proves the button half without a cluster; `tests/journey_check.py` now
  submits with a double click and asserts one deployment.
- **Install docs described pre-0.9.0 behaviour (#61):** `docs/INSTALL.md`
  still said a foreign CSI default StorageClass is used as-is (ADR-043 made
  Longhorn the only deployment storage), that the manifest creates no
  Ingress, and that its ServiceAccount carries `imagePullSecrets` — it does
  not, so the documented private-mirror steps never used the pull Secret;
  they now patch the ServiceAccount. The side-load tag matches the manifest's
  image reference, the create wizard is described as its four steps with the
  optional K3S monitoring toggle, and `docs/INSTALLER.md` covers the released
  `velox-linux-amd64` binary and what `--dry-run` really prints.
- **`deploy/install.yaml` in the source tree still pinned 0.8.1:** the
  published release asset was always digest-pinned to the right image, but
  applying the manifest from a checkout installed 0.8.1. The tag now matches
  the crate version (part of #54).

### Security
- **rustls 0.23.45 for RUSTSEC-2026-0285 (#71):** rustls before 0.23.45
  accepted TLS 1.3 handshake messages across encryption-level boundaries.
  Lock-only bump (with `rustls-webpki` 0.103.15); no code change.
- **Registry credentials no longer follow cross-origin redirects (#75):** the
  catalog client sends the registry token in a custom `PRIVATE-TOKEN` header,
  which reqwest does not strip when a redirect changes host. Credential-bearing
  catalog fetches now follow redirects only within the same origin (host and
  effective port, no scheme downgrade) and refuse anything else with an
  explicit error. The default public registry does not redirect, so nothing
  changes there.

## [0.9.0] - 2026-09-10

### Fixed
- **A Dashboards crash-loop could hold a create hostage forever (#46):** the
  operator's hardcoded ~210s startup probe killed the first saved-objects
  migration mid-flight while the cluster was still settling, and the
  half-migrated `.kibana_1` deadlocked every restart (observed live: 235
  restarts over 17 hours). Creates now patch the Dashboards Deployment for
  survivability — a 30-minute startup budget and a `Recreate` strategy so a
  stuck rollout can never race two pods against the same migration — and a
  stall on the dashboards rung self-heals once, cooldown-guarded, by scaling
  to zero, deleting the dead `.kibana_1`, and scaling back (ADR-055; safe by
  construction: a Deployment that never served cannot have user objects).
  The stall panel now also states the Dashboards restart count and waiting
  reason while the rung is held.
- **`dashboards_ready` looked in the app's own namespace (#46):** a
  per-tenant deployment's Dashboards Deployment was never found, so the rung
  could silently never hold. It now reads the CR's namespace.

### Fixed (provisioning)
- **An exhausted provisioning schedule never retried itself when the
  dependency healed (#47):** deferred provisioning that exhausted its five
  attempts while Dashboards was unreachable stayed dead after Dashboards
  recovered — the deployment reported nothing wrong, the monitors were simply
  never installed (observed live: a full demo day). The metrics sampler now
  re-arms exactly one fresh wave when an exhausted record still owes work and
  the dependency is healthy again, bounded by the same CR counter as a human
  retry (ADR-056). A spent schedule is also now a visible banner on the
  deployment page — with the last error verbatim and a "re-apply now" button
  riding the SSE frames — instead of one ERROR log line.
- **The overview's "receiving" claimed self-telemetry as ingestion (#47):**
  the tile derived it from the `velox-metrics` indexing rate, which flows on
  a cluster with zero monitor data. It now derives from a bulk doc count over
  the deployment's monitor indices (carried on `metrics_series` at its
  existing 10s poll — the SSE stream gains no per-frame REST calls), and a
  deployment with no monitors says "no monitors installed" instead of
  claiming anything.

## [0.8.1] - 2026-08-27

### Fixed
- **Single-node and small clusters could never go green (#26):** the vendored
  Longhorn bundle pins three replicas per volume, unschedulable on a cluster
  with fewer nodes — every volume sat `faulted`, every deployment stalled. The
  storage reconcile now sizes replicas to the schedulable-node count through
  the `longhorn-storageclass` ConfigMap (the driver-deployer rebuilds the
  StorageClass from it — patching the object is immutable-refused, replacing
  it is undone), merge-patches the `default-replica-count` and
  `replica-soft-anti-affinity` settings, and heals volumes already stuck above
  the schedulable count: the in-place upgrade path for clusters that faulted
  on 0.8.0. Runtime RBAC gains what the reconcile touches. Clusters that fit
  the default (≥3 nodes) are untouched. Live-validated on the conformance
  fixture that found it: create gate hard-failure → 5 seconds.
- **A wedged rolling restart no longer hangs for days (#27):** the operator's
  node restart leaves dead peer-recovery sessions that squat OpenSearch's
  default two recovery slots forever, freezing the green gate with every edit
  locked. The stall diagnosis ADR-050 already runs now arms the
  fleet-proven remediation after a 10-minute budget (cooldown-guarded):
  transient recovery-throttle raise + bounce of the node holding the wedged
  recovery, surfaced on the activity panel in pt/en/es — stated only after it
  happened.
- `chacha20` yanked upstream redden the supply-chain gate; the lock moves to
  the replacement release.

### Added
- **UI honesty warnings (#26 follow-up, #32):** the wizard's review step and
  the deployment overview say when a sub-3-node cluster means a single
  Longhorn copy per volume (snapshots advised), and the wizard warns at
  version selection when a host node reports Debian kernel `6.1.0-52` —
  OpenSearch 3.8.x nodes crash at boot there (known incompatibility, see
  REQUIREMENTS). A warn, deliberately not a refusal: the affected matrix is
  one observed combination, and the fix is the user's. `kernel_version` now
  rides the capacity payload (absent on older servers → the warning stays
  silent rather than guessing).

### Changed
- `journey_check.py` modernized against the current wizard and deployment
  surface (it was last verified pre-SPA-rewrite): no default size in the
  4-step wizard, global nav that stays visible inside a deployment, the
  ADR-035 heap form, the generated-password security tab, and the settle
  wait on the tab that renders its sentinel.
- `docs/REQUIREMENTS.md`: every conformance row re-dated 2026-08-25 with live
  v0.8.0 evidence, the refusal fixture's first-ever run recorded, minikube
  moved to continuous smoke evidence, and the kernel known-incompatibility
  paragraph added.

## [0.8.0] - 2026-08-24

### Added
- `README.es.md` — a Spanish README, at full parity with the English one (same
  sections, tables and examples). The three READMEs cross-link. Note that the
  UI itself is still pt + en: the Spanish README says so rather than implying
  otherwise, and points at `frontend/i18n.jsx` as the self-contained way in.
- `velox sign` and `velox verify`, plus `catalog::sign_package`. Signing a
  package had no supported procedure at all: the packages in the registry were
  signed by a throwaway test that no longer exists. `sign` verifies before it
  writes, so a package that would not check out never reaches the disk, and
  `--key -` reads the key from stdin so it need not touch it either.
- `release.yml` — merging a version bump on `main` now publishes: re-verify at
  the release commit, build and push the image, sign it with cosign **keyless**
  (no key to leak or rotate), then tag and publish a release with a
  digest-pinned `install.yaml` attached. Nothing in the pipeline writes to
  `main`.
- `registry-sync.yml` — a recipe change on `main` regenerates the registry's
  package assets and opens a pull request there, unsigned. Drift between the
  core's recipes and the registry was previously only ever *detected*.
- Open-source project structure: `LICENSE` (AGPL-3.0-only), `NOTICE`,
  `CONTRIBUTING`, `CODE_OF_CONDUCT`, `SECURITY`, `GOVERNANCE`, this changelog,
  and bilingual (en / pt-BR) README and contributing guides.
- GitHub Actions CI: formatting, clippy, tests against a live Postgres, MSRV
  check, frontend build, container-image build, `cargo deny` supply-chain gate,
  and a mechanical SPDX-header check.
- Issue and pull-request templates, `CODEOWNERS`, and Dependabot for cargo, npm,
  GitHub Actions and Docker.
- `keys/velox-registry-2026.pub` and `keys/README.md` — the public half of the
  integration-package signing key, with its custody and rotation policy. The
  crate previously failed to build without this file.
- `deploy/build-image.sh` — the canonical image build, with an optional
  `--push`. `deploy/build-image-local.sh` now delegates to it.
- `docs/ARCHITECTURE.md`, `docs/DEVELOPMENT.md`, `docs/DEPLOY.md`,
  `docs/SECRETS.md`, `docs/INSTALLER.md`, `docs/ROADMAP.md`, `docs/adr/` and
  `tests/README.md` — documents the code already referenced but that were never
  exported.
- A demo GIF in all three READMEs — the whole product story (first-run setup,
  conformity, a green deployment, integrations, capacity, the create wizard
  held at review) in 24 seconds, recorded against a mock API so nothing was
  provisioned. The READMEs now open with the logo, the tagline and a full badge
  row (CI, licence, Docker pulls, MSRV, Kubernetes floor, DCO).

### Changed
- **Breaking (operators):** the install manifest to apply is now the release
  artifact, `releases/latest/download/install.yaml`, with the image pinned to a
  **digest**. `deploy/install.yaml` on `main` keeps a version tag and is the
  source the release is built from — applying it gives you whatever is on HEAD.
  `https://get.veloxsearch.ai/install.yml` is maintained by hand outside this
  repository and can lag behind the current release.
- **Breaking (operators):** the default image moved from
  `docker.io/ricardodacosta/veloxsearch:latest` to
  `docker.io/tornistecnologia/veloxsearch-oss:<version>`, and
  `imagePullPolicy` is now `IfNotPresent` against a pinned version tag instead
  of `Always` against `:latest`. Existing installs keep running; re-apply
  `deploy/install.yaml` to move.
- **Breaking (operators):** the default integration registry moved from a
  private GitLab repository to the public
  [`tornis-tecnologia/veloxsearch-registry`](https://github.com/tornis-tecnologia/veloxsearch-registry).
  `VELOX_REGISTRY_TOKEN` is no longer needed for the default catalog.
- The integration-package signing key was rotated to a key generated for the
  open-source release. Packages signed with the previous key no longer verify;
  the public registry ships re-signed packages.
- `velox init --registry` now defaults to `docker.io` instead of
  `registry.gitlab.com`.
- Development moved to GitHub. This repository is the source of truth; it is no
  longer a one-way export and `main` is no longer force-pushed.
- Dependency wave (the first Dependabot round, all nine PRs): `kube` 0.99 →
  **2.0.1** paired with `k8s-openapi` 0.24 → 0.26 (unpaired, two k8s-openapi
  copies compile and the unfeatured one fails its build script — the pairing is
  now part of the upgrade checklist), React and ReactDOM 18 → **19** (a
  peer-locked pair that cannot land as separate PRs), `bcrypt` 0.19, `base64`
  0.23, `tower-http` 0.7, plus the cargo/npm/actions minor groups. No API
  changes were needed for any of them.
- ADR-054: registry and signing live on GitHub and Docker Hub — the public
  `veloxsearch-registry` repo, a cosign-keyless image, and the signing key's
  private half held in a secret store rather than on a maintainer machine.
  Supersedes the pre-OSS internal-registry buffer plan and ADR-039's open
  hosting/custody provisions.

### Removed
- `docs/DECISIONS.md` — the full ADR log was exported by mistake; `docs/INSTALL.md`
  in the same snapshot said it was withheld "pending a redaction pass because it
  carries live client infrastructure detail", and it does. `docs/adr/README.md`
  carries what each ADR decided, with none of that detail.
- `style/main.scss` — dead since the Leptos-to-React migration, referenced by
  nothing.
- Internal operational content that was never meant to be published: a
  production-cluster Longhorn runbook (replaced by a generic operator example),
  a self-hosted CI-runner secret layout, and internal conformance-fleet
  hostnames.

### Fixed
- `ring` was being linked as a second rustls crypto provider beside `aws-lc-rs`,
  contradicting what `Cargo.toml` claimed in three places: `reqwest`'s
  `rustls-tls` feature resolves to `__rustls-ring`. Switched to
  `rustls-tls-webpki-roots-no-provider`, which keeps the same root store and
  defers to the provider `main.rs` and `velox` install explicitly. Drops `ring`,
  `quinn`, `quinn-proto`, `quinn-udp` and four more crates from the image.
- `rustls-pemfile` is unmaintained and archived (RUSTSEC-2025-0134). The CA
  parsing in the LDAP probe now uses `rustls-pki-types`' `PemObject` — the
  maintained home of the same parser, and already in the tree.
- `anyhow` bumped to 1.0.104 for RUSTSEC-2026-0190 (unsoundness in
  `Error::downcast_mut`, which this codebase never calls).
- The declared MSRV was wrong: the dependency tree requires 1.88, not 1.85.
  Clippy's MSRV lint only checks this crate's own API use, so only the `msrv`
  CI job catches it.
- Documentation links that pointed at files absent from the export
  (`DEPLOY.md`, `deploy/build-image.sh`, `docs/SECRETS.md`,
  `docs/INSTALLER.md`, `spec/signing.md`).
- SPDX license headers were missing from nine source files; the `headers` CI job
  now prevents recurrence.
- The Vite dev proxy's `/api` prefix swallowed the SPA's own `api.jsx` module,
  so `npm run dev` against a live backend was a white page with a MIME error.
  The proxy key is now the regex `^/api/` (production builds were never
  affected).

## [0.7.0] - 2026-08-20

First public snapshot. The control plane provisions and operates OpenSearch
deployments on k3s, k0s, minikube and kubeadm: first-run conformity gate and
self-bootstrap, capacity-aware sizing, day-2 operations (snapshots, upgrades,
LDAP/OIDC providers), signed integration packages, and an OpenTelemetry
collection stack.

[Unreleased]: https://github.com/tornis-tecnologia/veloxsearch-oss/compare/v0.7.0...HEAD
[0.7.0]: https://github.com/tornis-tecnologia/veloxsearch-oss/releases/tag/v0.7.0
