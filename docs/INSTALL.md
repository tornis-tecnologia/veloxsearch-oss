# Installing VeloxSearch — minikube · k0s · k3s · vanilla k8s

*[Leia em português](INSTALL.pt-BR.md)*

This is the **canonical install guide.** There are two routes, and the only
question that picks one is whether you already have Kubernetes:

| You have… | Route | What you run |
|---|---|---|
| **Bare Linux servers or VMs** (no Kubernetes) | **A. From zero**: [§0](#0-no-kubernetes-cluster-yet) | `curl -fsSLO https://get.veloxsearch.ai/install.sh`, then `sudo bash install.sh install …`: it builds k3s, then installs Longhorn and VeloxSearch |
| **A Kubernetes cluster** (any of §1) | **B. Existing Kubernetes**: below | `kubectl apply -f https://get.veloxsearch.ai/install.yml`: one apply of the release manifest |

**B. Existing Kubernetes.** The image is published to a **public registry**, so
the cluster pulls it anonymously and there is no client binary to install:

```bash
kubectl apply -f https://get.veloxsearch.ai/install.yml
# open http://<node-ip>:30080 — the UI answers there on ANY cluster, ingress or
# not; port-forward and Ingress remain as alternatives
kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# open http://localhost:3000 — first run: create the admin account
```

No cluster yet? That is route A: start at [§0](#0-no-kubernetes-cluster-yet). Pulling from a
private mirror instead of the public image? That is the one case the `velox` CLI
exists for — see [§2b](#2b-private-mirror-authenticated-pull--alternative) and
[`INSTALLER.md`](INSTALLER.md).

This guide also covers the four supported single-cluster shapes and, for clusters
that can't reach the public image, an offline **side-load** alternative.

VeloxSearch ships as **one manifest** (`deploy/install.yaml`, ADR-027): the
`veloxsearch-system` and `velox-agents` namespaces, the service account +
two-phase RBAC, the wizard Deployment and its Service (a NodePort on 30080 —
the UI answers at `http://<node-ip>:30080/` on any cluster, #87), a small
bundled Postgres StatefulSet, and a catch-all Ingress with no host and no
`ingressClassName`. On a cluster with a default IngressClass (a fresh k3s, say)
that Ingress answers on `http://<node-ip>/`; on a cluster without one it stays
inert and the NodePort is the way in. On first run the app checks your cluster
against
[`REQUIREMENTS.md`](REQUIREMENTS.md) (R1–R8) and self-installs cert-manager + the
OpenSearch operator. Longhorn — the only supported deployment storage (R3,
ADR-043) — is installed when you create your first deployment, unless it is
already there.

> **Read first:** [`REQUIREMENTS.md`](REQUIREMENTS.md) is the platform contract.
> Everything below assumes Kubernetes ≥ 1.30, amd64 nodes, ≥ 8 GiB schedulable
> RAM + 2 vCPU, and outbound registry egress. If your cluster misses a
> requirement, the app says so at the conformity screen rather than half-installing.

---

## 0. No Kubernetes cluster yet?

Route A. VeloxSearch installs *into* a Kubernetes cluster. On bare servers,
one script, `install.sh`, builds that cluster for you and then
does route B on it (ADR-075):

- **Three Linux servers (production, redundant):** a k3s HA cluster on
  embedded etcd, Longhorn and VeloxSearch. See
  [§0a](#0a-three-servers-the-full-installer).
- **One Linux server or VM**, optionally with more machines joined as k3s
  agents (workers): the same script with a single server. See
  [§0b](#0b-one-server-and-agents). Losing that server loses the control
  plane, so this is for evaluation and small sites.
- **A laptop** with Docker or a hypervisor: minikube, sized above the R4 floor.
  [§3a](#3a-minikube) has the exact `minikube start` line; then follow route B.

### 0a. Three servers: the full installer

`install.sh` turns three bare Linux servers into a redundant
VeloxSearch. It needs amd64, systemd, and Debian/Ubuntu, RHEL/Rocky/Alma, Amazon
Linux or SUSE. Each node needs at least 4 GiB RAM (8 GiB or more recommended), 2 vCPU,
and 30 GiB of **free space** on `/var/lib`, not disk size: a 30 GiB disk leaves
about 27 GiB free and fails (100 GiB or more recommended). The install itself
takes 8–9 GiB, so a re-run on a node already set up only warns below 30 GiB. Every node also needs a
unique hostname and outbound access to get.k3s.io, github.com and Docker Hub.

The script does the following:

1. **Preflight** on every node before anything changes. The run stops if a
   node fails it.
2. **Node preparation:** open-iscsi, NFS client and cryptsetup for Longhorn;
   the kernel modules; `vm.max_map_count=262144` for OpenSearch; swap off;
   multipathd kept off Longhorn devices; and the k3s ports opened in
   firewalld/ufw.
3. **k3s HA:** three servers on embedded etcd. The cluster keeps running if
   any one node fails. The script also turns on secrets encryption and etcd
   snapshots every 6 h, and disables `local-path`, so storage is always
   replicated.
4. **Longhorn** from the bundle that release vendors. It becomes the only
   default StorageClass, with 3 replicas, so the control-plane Postgres is
   replicated too.
5. **VeloxSearch:** the release's `install.yaml`, checked against
   `SHA256SUMS`. With `cosign` installed, the image signature is checked too.
   The script ends by printing each node's URL.

**From node 1, reaching the others over SSH.** This needs key-based SSH and
either passwordless sudo or root on the peers. Run it with `sudo` from the user
who holds the SSH key: ssh then runs as that user, with its keys and agent.
`--ssh-user` is the login on the peers (default: that same user); `--ssh-key
FILE` uses that key instead, and ssh then runs as root.

```bash
curl -fsSLO https://get.veloxsearch.ai/install.sh
# optional: check it against the release's checksums
curl -fsSLO https://github.com/tornis-tecnologia/veloxsearch-oss/releases/latest/download/SHA256SUMS
sha256sum --ignore-missing -c SHA256SUMS
sudo bash install.sh install --peers 10.0.0.12,10.0.0.13      # add --ssh-user ubuntu if the peers' login differs
```

**Node by node, with no SSH between them:**

```bash
# node 1
sudo bash install.sh init
sudo cat /var/lib/rancher/k3s/server/token > token     # a secret: copy it to nodes 2 and 3
# nodes 2 and 3
sudo bash install.sh join --server https://10.0.0.11:6443 --token-file token
# node 1, once all three are Ready
sudo bash install.sh platform
```

Then open `http://<any-node>/` (or `http://velox.<node-ip>.sslip.io/`) and
create the admin at `/setup`. The script never sees that password.

Other useful options:

- `--tls-san <VIP or DNS>`: adds the name in front of the nodes to the API
  certificate.
- `--version X.Y.Z`: pins the VeloxSearch release.
- `--k3s-version`: pins the k3s version.
- `--skip-firewall`: leaves the firewall to you.

Two other commands:

- `preflight` checks a node without changing anything.
- `status` shows nodes, storage and pods.

`uninstall` removes k3s from one node, server or agent. It asks for the
hostname first (with no terminal, pass `--confirm <hostname>`), and
`--purge-data` also deletes `/var/lib/longhorn`. Run `--help` for the full
list.

### 0b. One server, and agents

The same script with a single server. Machines added later join as **k3s
agents**: they run workloads and Longhorn replicas but hold no etcd member and
no API server. Agents can also join a three-server cluster from §0a.

```bash
# the server
sudo bash install.sh init
sudo cat /var/lib/rancher/k3s/server/token > token     # a secret: copy it to each agent
# each further machine (optional)
sudo bash install.sh join --agent --server https://10.0.0.11:6443 --token-stdin < token
# the server, once every machine is Ready: N counts the server and the agents
sudo bash install.sh platform --expect-nodes N
```

`join` refuses to run without the token (`--token-file`, `--token-stdin` or
`VELOX_K3S_TOKEN`); `--token-stdin` keeps it out of `ps`. With no agents,
`sudo bash install.sh install --expect-nodes 1` does the whole
thing in one step. VeloxSearch needs at least 8 GiB schedulable RAM across
the cluster (R4), so a small server needs an agent before you create a
deployment. With fewer than three nodes, the Postgres volume starts
`degraded` (three replicas wanted, at most one per node) but attaches and
serves; once the app sizes Longhorn's replica count to the nodes, volumes are
`healthy`.

---

## 1. Supported platforms

| Platform | Default StorageClass | Longhorn installed? | Ingress out of the box | Conformance status |
|---|---|---|---|---|
| **minikube** | `standard` (`k8s.io/minikube-hostpath`) — node-local | **Yes**, at first deployment create (R3) | No (addon: `minikube addons enable ingress`) | Install-and-boot smoke-tested on every push to `main` (CI lane `Smoke (minikube)`); not a full conformance run |
| **k0s** (bare, `--single`) | none | **Yes**, at first deployment create (R3) | No (port-forward only, R8) | In the conformance fleet (`k0s-bare`) |
| **k3s** | `local-path` (`rancher.io/local-path`) — node-local | **Yes**, at first deployment create (R3) | Traefik is the default IngressClass, so the manifest's catch-all Ingress answers on `http://<node-ip>/` | In the conformance fleet (`k3s-greenfield`, a 3-node Longhorn cluster, and the `k3s-undersized` refusal fixture) |
| **vanilla k8s** (kubeadm/EKS/GKE/AKS) | depends on the cluster | **Yes**, at first deployment create, unless a `longhorn` StorageClass already exists (R3) | depends on the cluster | Documented, **expected** (kubeadm/EKS/GKE/AKS untested) |

What each fleet row last proved, and on which version, is recorded per row in
[`REQUIREMENTS.md`](REQUIREMENTS.md#tested-platforms-the-conformance-fleet-adr-026) — this table does not repeat
the dates so it cannot drift from them.

**How storage works (R3 / ADR-043, amending ADR-031).** Longhorn is the **only
supported deployment storage**: OpenSearch PVCs are pinned to the `longhorn`
StorageClass, whatever your cluster's default is.

- **A `longhorn` StorageClass already present** → used as-is; nothing is installed.
- **Anything else** — a node-local default (`rancher.io/local-path`, hostpath,
  minikube-hostpath), no default at all, **or a foreign CSI default** (EBS, PD,
  Azure Disk, Ceph…) → VeloxSearch installs Longhorn when you create your first
  deployment. It informs rather than asks: the wizard's review step says the
  install will happen, and shows its progress while it runs.

> **Longhorn node prerequisites:** every node needs `open-iscsi` (with `iscsid`
> running), an NFS client and `dmsetup`. A node missing one is named in the UI
> with the install command for its distro, and deployment creation is refused
> until Longhorn is usable — PVCs are never left `Pending`. On Debian/Ubuntu,
> for `open-iscsi`:
> `sudo apt-get install -y open-iscsi && sudo systemctl enable --now iscsid`.

**Verified vs expected.** **k3s** and **k0s** have live conformance fixtures
that drive the journey end-to-end (install → first-run → bootstrap → create
deployment). **minikube** has continuous install-and-boot evidence from CI but no
full-journey run, and **vanilla k8s** is documented from the same contract without
having been run through the fleet — treat those command blocks as
expected-correct, not conformance-proven.

---

## 2. Getting the image onto the cluster

### 2a. Public pull (the default) — zero credentials

The image is published to a **public registry**, so a cluster with outbound
registry egress pulls it anonymously — no namespace to pre-create, no pull secret,
no client binary. Apply the release manifest; it creates its own namespaces,
ServiceAccount and RBAC, and the kubelet pulls the public image:

```bash
kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=300s
```

Works from any workstation `kubectl` runs on — macOS and arm64 laptops included;
only the cluster's nodes need to be amd64 (R5).

### 2b. Private mirror (authenticated pull) — alternative

If you mirror the image into a **private** registry (e.g. your own
`registry.example.com/...` project), the cluster needs a credential to pull it.
The release manifest's ServiceAccount carries **no** `imagePullSecrets` (the
default image is public), so create the pull Secret, attach it to the
ServiceAccount, and point the Deployment at your mirror:

```bash
kubectl create namespace veloxsearch-system    # the manifest also creates it
kubectl -n veloxsearch-system create secret docker-registry velox-pull \
  --docker-server=registry.example.com \
  --docker-username=<deploy-token-username> \
  --docker-password=<deploy-token>
kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system patch serviceaccount veloxsearch \
  -p '{"imagePullSecrets":[{"name":"velox-pull"}]}'
kubectl -n veloxsearch-system set image deploy/veloxsearch \
  veloxsearch=registry.example.com/veloxsearch-oss:0.10.2
```

The ServiceAccount patch must come before `set image`: a pod picks up its
ServiceAccount's pull secrets when it is created, and `set image` is what creates
the new pod. create the same `velox-pull` Secret manually (see
[SECRETS.md](SECRETS.md#private-registry-pull-credentials); the
`velox init --pull-token` path is deprecated and has no effect on the
default catalog)
before applying the manifest it was built with; the ServiceAccount patch and the
image change are still yours to do — see [`INSTALLER.md`](INSTALLER.md).

### 2c. Side-load (offline / air-gapped) — no registry at all

Build or obtain the image tarball, then import it into each platform's container
runtime. The tag you import must be **exactly** the `image:` reference of the
manifest you apply — the kubelet looks the image up by that name.
`deploy/build-image.sh` tags `docker.io/tornistecnologia/veloxsearch-oss:<version>`
by default, `<version>` being the one in `Cargo.toml`:

```bash
deploy/build-image.sh                                              # see DEPLOY.md
docker save docker.io/tornistecnologia/veloxsearch-oss:0.10.2 -o veloxsearch.tar
grep -n 'image: docker.io/tornistecnologia' deploy/install.yaml     # must name the same tag
```

The release manifest pins the image by **digest**, which a locally built image
does not carry — for a side-load, apply a manifest whose `image:` line names the
tag you imported.

Import per platform:

| Platform | Side-load command |
|---|---|
| **minikube** | `minikube image load veloxsearch.tar` |
| **k3s** | `sudo k3s ctr -n k8s.io images import veloxsearch.tar` |
| **k0s** | `sudo k0s ctr -n k8s.io images import veloxsearch.tar` |
| **vanilla k8s** | per node: `sudo ctr -n k8s.io images import veloxsearch.tar` (or `sudo nerdctl -n k8s.io load -i veloxsearch.tar`) — run on **every** schedulable node, or push to a registry the cluster can pull |

The Deployment uses `imagePullPolicy: IfNotPresent`, so once that tag is present
in the runtime the pod schedules against the local image without any registry
contact. The bundled Postgres (`docker.io/library/postgres:16-alpine`) is pulled
the same way and needs side-loading too.

---

## 3. Per-platform quick start

Every platform follows the same shape: **apply the manifest → port-forward → open
the wizard**. With public-image pull (§2a) you skip straight to `kubectl apply`;
the per-platform blocks below also show the **side-load** import command for
air-gapped clusters (§2c). Differences are the default StorageClass and how you
reach the cluster.

### 3a. minikube

```bash
# Resource floor: R4 needs >=8Gi schedulable RAM + 2 vCPU (3x2Gi OpenSearch +
# Dashboards + operator + cert-manager + agent). Recommended 12Gi/4 vCPU/60GB.
# minikube reserves overhead, so size the VM above the floor:
minikube start --memory=12288 --cpus=4 --disk-size=60g

# Default SC is `standard` (k8s.io/minikube-hostpath) = node-local ⇒ the wizard
# bootstraps Longhorn at first deployment create. Longhorn needs open-iscsi on
# the node:
minikube ssh -- 'sudo apt-get update && sudo apt-get install -y open-iscsi && sudo systemctl enable --now iscsid'

# Air-gapped only (§2c): side-load the image INTO the minikube node (the host
# docker daemon is NOT the cluster runtime). With registry egress, skip this —
# the public image is pulled (§2a).
# minikube image load veloxsearch.tar

# The release artifact (§5b), never `deploy/install.yaml` from a checkout.
kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=120s

kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# open http://localhost:3000  → first run: /setup
```

minikube gotchas:
- **Side-loading (air-gapped only): `minikube image load` is mandatory** — an
  image only in your host docker daemon is invisible to the cluster.
- For **ingress mode** instead of port-forward: `minikube addons enable ingress`,
  then keep `minikube tunnel` running so the IngressClass `nginx` gets an address.

### 3b. k3s (verified — `k3s-greenfield`)

```bash
# kubeconfig: k3s writes /etc/rancher/k3s/k3s.yaml
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml      # or copy it to ~/.kube/config

# Default SC is local-path (rancher.io/local-path) = node-local ⇒ Longhorn
# bootstrap. Install the prereq on every node:
sudo apt-get install -y open-iscsi && sudo systemctl enable --now iscsid

# Air-gapped only (§2c) — with registry egress the public image is pulled (§2a):
# sudo k3s ctr -n k8s.io images import veloxsearch.tar

kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=120s

kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# open http://localhost:3000  → first run: /setup
```

The `k3s-greenfield` fixture (single node) runs this path: install → R1–R8 ✓ →
cert-manager + operator auto-installed → Longhorn installed at first create from
the local-path default. A 3-node k3s cluster that already has a `longhorn`
StorageClass skips the Longhorn install. If k3s's addon controller later flips
`local-path` back to default, the operator re-demotes it in favour of `longhorn`
(#134). What each run last proved is in
[`REQUIREMENTS.md`](REQUIREMENTS.md#tested-platforms-the-conformance-fleet-adr-026).

### 3c. k0s (verified — `k0s-bare`)

```bash
# kubeconfig:
sudo k0s kubeconfig admin > ~/.kube/config
export KUBECONFIG=~/.kube/config

# A bare `k0s --single` has NO default StorageClass ⇒ Longhorn bootstrap.
# Install the prereq on every node:
sudo apt-get install -y open-iscsi && sudo systemctl enable --now iscsid

# Air-gapped only (§2c) — with registry egress the public image is pulled (§2a):
# sudo k0s ctr -n k8s.io images import veloxsearch.tar

kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=120s

# Bare k0s has no ingress controller ⇒ port-forward is the only access mode (R8):
kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# open http://localhost:3000  → first run: /setup
```

The `k0s-bare` fixture (single node) runs this path: absent-default Longhorn
install + port-forward-only honesty (no IngressClass ⇒ the UI offers only
port-forward, and the manifest's catch-all Ingress stays inert). What each run
last proved is in
[`REQUIREMENTS.md`](REQUIREMENTS.md#tested-platforms-the-conformance-fleet-adr-026).

### 3d. vanilla k8s (kubeadm / EKS / GKE / AKS — expected, untested)

```bash
# Use your existing kubeconfig (cloud CLI, kubeadm admin.conf, etc.).

# Image: the default is the public pull (§2a) — `kubectl apply` and the kubelet
# fetches it. Air-gapped only? Side-load on EVERY schedulable node first (§2c):
#   sudo ctr -n k8s.io images import veloxsearch.tar
#   (or: sudo nerdctl -n k8s.io load -i veloxsearch.tar)

# Storage: Longhorn is the only supported deployment storage (R3, ADR-043) — a
# managed cloud default (gp2/gp3, pd-*, managed-csi) is NOT used; Longhorn is
# installed at first create unless a `longhorn` StorageClass already exists.
# Install open-iscsi, an NFS client and dmsetup on every node first.

kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=120s

kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# open http://localhost:3000  → first run: /setup
```

Managed clusters (EKS/GKE/AKS) typically also have a real LoadBalancer/IngressClass,
so ingress mode is available in the Settings tab once you supply a domain (R8).
This shape is **expected-correct but not conformance-tested** — verify against
[`REQUIREMENTS.md`](REQUIREMENTS.md) on first use.

---

## 4. First run

A 24-second recording of this whole flow — setup, conformity, a green deployment,
the create wizard — is at [`.github/assets/demo.gif`](../.github/assets/demo.gif)
(recorded against a mock API; nothing is provisioned in it).

1. **Open the wizard** at `http://localhost:3000` (or your ingress host).
2. **`/setup`** — create the admin account on first boot (ADR-023). The password
   is bcrypt-hashed into the `veloxsearch-credentials` Secret; there are no env
   credentials baked into the manifest. Sessions survive pod restarts.
3. **Conformity probe** — the app checks R1–R8 ([`REQUIREMENTS.md`](REQUIREMENTS.md))
   and renders each as ✓ / ⚠ / ✗ with remediation text. A missing `longhorn`
   StorageClass shows as a remediation (VeloxSearch will install Longhorn), not
   a failure. Any hard ✗ (e.g. Kubernetes < 1.30, < 8 GiB RAM, arm64, a foreign
   operator) makes the installer **refuse to start** rather than half-install.
4. **Self-bootstrap** — once the probe passes, the app installs cert-manager +
   the OpenSearch operator from vendored bundles (`deploy/bootstrap/`). Longhorn,
   if needed, is installed later, when the first deployment is created (step 5).
   This needs the one-time `veloxsearch-bootstrap` cluster-admin binding, which
   the app **revokes itself** once bootstrap and storage are complete (ADR-027).
   Bootstrap installs only what is **absent**: a component that is installed
   but not Ready is waited on, never re-installed, and an operator that differs
   from the one this release vendors is reported as R9, never changed
   (ADR-057). Upgrades apply the release's `upgrade.yaml`, which carries no
   bootstrap binding — see
   [DEPLOY.md, "Rolling out an upgrade"](DEPLOY.md#rolling-out-an-upgrade).
5. **Create your first deployment** — a four-step wizard (ADR-053):
   - **Purpose** — the name, the OpenSearch version, and what the deployment is
     for: Observability, Security or Search.
   - **Size** — a preset (small / medium / large) or a custom size. Every
     deployment is 3 nodes for quorum; presets vary memory, heap and disk.
   - **Snapshot** — an optional S3 snapshot repository. Skipping it costs
     nothing; the deployment's Backup tab configures it later.
   - **Review** — for Observability and Security deployments, a default-checked
     **K3S monitoring (this cluster)** toggle. Leave it on to ship the Kubernetes
     log collector with the deployment; uncheck it and the deployment is created
     with no monitors — install them later from its Integrations tab, and the
     overview says "no monitors installed" until you do (#52).

   Creation is gated on storage-ready (this is when Longhorn is installed, if it
   is missing); OpenSearch then comes up node by node and turns green at the end.

**Hosts that log only to journald (Debian 13, Fedora, Arch, recent RHEL-likes).**
These hosts have no `/var/log/syslog`, `/var/log/messages` or `/var/log/auth.log`,
so the System integration's `syslog` and `auth` streams read nothing while the
agent still reports healthy (#282). Turn on the System integration's `journal`
stream (data stream `logs-system.journal-default`; the agent user is already in
`systemd-journal`), or install rsyslog (`apt install rsyslog` / `dnf install
rsyslog`) to keep the file streams; the `auth` stream's OCSF parsing needs the
file. `veloxagent/deploy/install.sh` prints this as a warning when it detects such a host.

---

## 5. Bring your own domain + TLS certificate (issue #54)

Ingress mode is fully client-owned: **your domain, your certificate, any
issuer**. Nothing here depends on the cert-manager the app self-bootstraps
(that instance serves the OpenSearch operator's webhook certs) — but it can
issue the dashboards certificate too, if you want it to.

**Domain.** In *Settings → Dashboard access* pick **Ingress**, set your
**base domain** and the IngressClass detected on your cluster. Each deployment
is published at `https://<deployment>.<base-domain>`; point a wildcard DNS
record (`*.<base-domain>`) at your ingress controller / load balancer.

**Certificate — three equivalent ways to provide one** (all end in a
`kubernetes.io/tls` Secret in the app namespace that every dashboards Ingress
references via `spec.tls`):

```bash
# (a) Pre-created Secret — any PKI, no app involvement.
#     Use a wildcard cert (*.example.com): deployments share the base domain.
kubectl -n veloxsearch-system create secret tls veloxsearch-dashboards-tls \
  --cert=fullchain.pem --key=privkey.pem
# …then put "veloxsearch-dashboards-tls" in Settings → "TLS secret".
```

- **(b) Paste PEM in Settings** — fill the optional *TLS certificate* + *TLS
  private key* fields; the app creates/updates the Secret itself (named after
  the *TLS secret* field, default `veloxsearch-dashboards-tls`). Re-paste to
  rotate a renewed certificate. The PEM is stored only in the Secret — it is
  never echoed back by the API.
- **(c) Let an issuer maintain the Secret** — e.g. a cert-manager `Certificate`
  (with any `ClusterIssuer`: Let's Encrypt, Vault, your CA) whose
  `secretName` matches the name you set in Settings. Renewal is then the
  issuer's job; the Ingress keeps pointing at the same Secret.

**Default unchanged:** leave *TLS secret* empty and the Ingresses carry no
`spec.tls` at all — exactly the historical behavior, where TLS (if any) is
terminated by the edge (HAProxy, cloud LB) or the controller's default cert.

Changing the setting re-applies the Ingress of every existing deployment
immediately; no restart needed.

---

## 5b. Which manifest URL to use, and verifying what you pulled

Three places serve an install manifest. They are not equivalent:

| Source | What it is |
| --- | --- |
| `releases/latest/download/install.yaml` | **Use this.** A release artifact with the image pinned to a **digest**. Immutable: the same URL applied twice gives the same bytes and the same image |
| `releases/download/v0.16.1/install.yaml` | The same, pinned to one version instead of following the newest |
| `deploy/install.yaml` on `main` | The source the release is built from. The image is a version **tag**, not a digest, and `main` moves. CI keeps the tag equal to `Cargo.toml`'s version, so it never names an older release than the tree (#54) — but it is still right for development, wrong for a cluster you care about |
| `https://get.veloxsearch.ai/install.yml` | The short form this guide uses: a redirect to `releases/latest/download/install.yaml`, so the same digest-pinned bytes. The daily `Mirror watch` workflow fails if it stops redirecting there or its bytes differ from the release asset (#37) |

The from-zero installer has the same arrangement: `https://get.veloxsearch.ai/install.sh`
redirects to `releases/latest/download/install.sh` (the script in
[§0](#0-no-kubernetes-cluster-yet), listed in that release's `SHA256SUMS`), and
the same `Mirror watch` checks that redirect daily.

Each release also ships `upgrade.yaml`: the same manifest without the one-time
`veloxsearch-bootstrap` cluster-admin binding and without the `veloxsearch-env`
ConfigMap, so an upgrade keeps your settings. It is for upgrading an existing
install, never for a first install (bootstrap needs the binding, the Pod needs
the ConfigMap) — see
[DEPLOY.md, "Rolling out an upgrade"](DEPLOY.md#rolling-out-an-upgrade).

### Verifying the image

The image is signed at release time with [cosign](https://github.com/sigstore/cosign),
keyless: there is no signing key to steal, only a short-lived certificate bound
to the workflow that built it, recorded in the public Rekor transparency log.
Verifying is checking *which workflow, in which repository* produced the image:

```bash
cosign verify docker.io/tornistecnologia/veloxsearch-oss:0.10.2 \
  --certificate-identity-regexp '^https://github\.com/tornis-tecnologia/veloxsearch-oss/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

A signature that verifies proves the image came out of this repository's release
workflow. It does **not** prove the image is free of bugs — provenance is not
quality.

### Verifying the release assets

The image is not the only signed thing in a release. From the releases that
carry them (#232), every asset — `install.yaml`, `upgrade.yaml`,
`velox-linux-amd64`, `install.sh`, `longhorn.yaml` — ships with a
`<asset>.sigstore.json` bundle (keyless cosign, the same identity model as the
image above), and the release also carries `provenance.intoto.jsonl` (build
provenance for those assets and the image's SPDX SBOM, `velox-spdx.json`). The
exact commands and the full list live in
[SECURITY.md, "Verifying release assets"](../SECURITY.md#verifying-release-assets);
in short:

```bash
cosign verify-blob --bundle install.yaml.sigstore.json \
  --certificate-identity-regexp '^https://github\.com/tornis-tecnologia/veloxsearch-oss/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  install.yaml
gh attestation verify install.yaml --repo tornis-tecnologia/veloxsearch-oss
```

Integration packages are signed separately, with an ed25519 key whose public
half is compiled into the binary; that check is not optional and not yours to
run — the control plane refuses an unsigned or tampered package before applying
it. See [`integrations/signing.md`](integrations/signing.md).

---

## 6. Status / honesty note

- **Default path:** the manifest references a **public image**, so
  `kubectl apply -f https://get.veloxsearch.ai/install.yml`
  pulls it with **zero credentials** and no client binary, no namespace or pull
  secret to pre-create (§2a).
- **Air-gapped:** the **side-load + `kubectl apply`** path (§2c, §3) still works
  for clusters with no registry egress, and is what the conformance fleet runs.
- **Private mirror:** if you mirror the image into a private registry, create
  the `velox-pull` Secret by hand (see
[SECRETS.md](SECRETS.md#private-registry-pull-credentials)), attach it
  to the `veloxsearch` ServiceAccount — the manifest ships it without
  `imagePullSecrets` — and point the Deployment at your mirror (§2b).

See [`REQUIREMENTS.md`](REQUIREMENTS.md) for the full platform contract,
[`PREMISES.md`](PREMISES.md) for the three operational premises behind the
self-bootstrap (Longhorn / operator auto-install + per-deployment namespace),
[`DEPLOY.md`](DEPLOY.md) for the prod build/side-load/roll runbook, and
[`adr/README.md`](adr/README.md) for the ADRs referenced above.
