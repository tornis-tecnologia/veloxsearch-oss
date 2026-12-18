# Instalando o VeloxSearch — minikube · k0s · k3s · k8s puro

*[Read in English](INSTALL.md)*

Este é o **guia de instalação canônico.** Há dois caminhos, e a única pergunta
que decide entre eles é se você já tem Kubernetes:

| Você tem… | Caminho | O que você roda |
|---|---|---|
| **Servidores Linux ou VMs crus** (sem Kubernetes) | **A. Do zero**: [§0](#0-ainda-sem-um-cluster-kubernetes) | `curl -fsSLO https://get.veloxsearch.ai/install.sh`, depois `sudo bash install.sh install …`: ele monta o k3s, e então instala o Longhorn e o VeloxSearch |
| **Um cluster Kubernetes** (qualquer um da §1) | **B. Kubernetes existente**: abaixo | `kubectl apply -f https://get.veloxsearch.ai/install.yml`: um único apply do manifesto do release |

**B. Kubernetes existente.** A imagem é publicada num **registry público**, então
o cluster a baixa anonimamente e não há binário de cliente para instalar:

```bash
kubectl apply -f https://get.veloxsearch.ai/install.yml
# abra http://<node-ip>:30080 — a interface responde ali em QUALQUER cluster,
# com ou sem ingress; port-forward e Ingress continuam como alternativas
kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# abra http://localhost:3000 — primeira execução: crie a conta de admin
```

Ainda sem cluster? Esse é o caminho A: comece na [§0](#0-ainda-sem-um-cluster-kubernetes). Baixando de um
mirror privado em vez da imagem pública? Esse é o único caso em que a CLI `velox`
existe — veja a [§2b](#2b-mirror-privado-pull-autenticado--alternativa) e o
[`INSTALLER.md`](INSTALLER.md).

Este guia também cobre as quatro formas suportadas de um único cluster e, para
clusters que não alcançam a imagem pública, uma alternativa **side-load** offline.

O VeloxSearch é distribuído como **um manifesto** (`deploy/install.yaml`, ADR-027):
os namespaces `veloxsearch-system` e `velox-agents`, a service account + o RBAC
em duas fases, o Deployment do assistente e o seu Service (um NodePort na 30080 —
a interface responde em `http://<node-ip>:30080/` em qualquer cluster, #87), um
pequeno StatefulSet de Postgres embutido, e um Ingress catch-all sem host e sem
`ingressClassName`. Num cluster com uma IngressClass padrão (um k3s recém-criado,
digamos), esse Ingress responde em `http://<node-ip>/`; num cluster sem uma, ele
fica inerte e o NodePort é a porta de entrada. Na primeira execução o app confere
o seu cluster contra o
[`REQUIREMENTS.md`](REQUIREMENTS.md) (R1–R8) e instala sozinho o cert-manager + o
operator do OpenSearch. O Longhorn — o único armazenamento de deployment
suportado (R3, ADR-043) — é instalado quando você cria o seu primeiro deployment,
a menos que ele já esteja lá.

> **Leia primeiro:** o [`REQUIREMENTS.md`](REQUIREMENTS.md) é o contrato da
> plataforma. Tudo abaixo assume Kubernetes ≥ 1.30, nós amd64, ≥ 8 GiB de RAM
> alocável + 2 vCPU, e saída para registries. Se o seu cluster não cumpre um
> requisito, o app diz isso na tela de conformidade em vez de instalar pela
> metade.

---

## 0. Ainda sem um cluster Kubernetes?

Caminho A. O VeloxSearch se instala *dentro* de um cluster Kubernetes. Em
servidores crus, um script, o `install.sh`, monta esse cluster para você e então
faz o caminho B nele (ADR-075):

- **Três servidores Linux (produção, redundante):** um cluster k3s HA em etcd
  embutido, Longhorn e VeloxSearch. Veja a
  [§0a](#0a-três-servidores-o-instalador-completo).
- **Um servidor Linux ou VM**, opcionalmente com mais máquinas entrando como
  agents (workers) do k3s: o mesmo script com um único servidor. Veja a
  [§0b](#0b-um-servidor-e-agents). Perder esse servidor perde o control
  plane, então isso serve para avaliação e sites pequenos.
- **Um laptop** com Docker ou um hypervisor: minikube, dimensionado acima do
  piso da R4. A [§3a](#3a-minikube) tem a linha exata do `minikube start`; depois
  siga o caminho B.

### 0a. Três servidores: o instalador completo

O `install.sh` transforma três servidores Linux crus num VeloxSearch redundante.
Ele exige amd64, systemd, e Debian/Ubuntu, RHEL/Rocky/Alma, Amazon Linux ou SUSE.
Cada nó precisa de pelo menos 4 GiB de RAM (8 GiB ou mais é recomendado), 2 vCPU,
e 30 GiB de **espaço livre** em `/var/lib`, não de tamanho de disco: um disco de
30 GiB deixa cerca de 27 GiB livres e falha (100 GiB ou mais é recomendado). A
própria instalação ocupa 8–9 GiB, então uma nova execução num nó já preparado
apenas avisa abaixo de 30 GiB. Todo nó também precisa de um hostname único e de
acesso de saída para get.k3s.io, github.com e o Docker Hub.

O script faz o seguinte:

1. **Preflight** em cada nó antes de qualquer coisa mudar. A execução para se um
   nó não passar.
2. **Preparo do nó:** open-iscsi, cliente NFS e cryptsetup para o Longhorn; os
   módulos de kernel; `vm.max_map_count=262144` para o OpenSearch; swap
   desligado; multipathd mantido longe dos dispositivos do Longhorn; e as portas
   do k3s abertas no firewalld/ufw.
3. **k3s HA:** três servidores em etcd embutido. O cluster continua rodando se
   qualquer um dos nós falhar. O script também liga a criptografia de secrets e
   snapshots do etcd a cada 6 h, e desabilita o `local-path`, para que o
   armazenamento seja sempre replicado.
4. **Longhorn** a partir do bundle que o release vendoriza. Ele se torna a única
   StorageClass padrão, com 3 réplicas, então o Postgres do control plane também
   fica replicado.
5. **VeloxSearch:** o `install.yaml` do release, conferido contra o
   `SHA256SUMS`. Com o `cosign` instalado, a assinatura da imagem também é
   verificada. O script termina imprimindo a URL de cada nó.

**Do nó 1, alcançando os outros por SSH.** Isso exige SSH por chave e ou sudo sem
senha, ou root nos pares. Rode com `sudo` a partir do usuário que tem a chave
SSH: o ssh então roda como esse usuário, com as chaves e o agent dele.
`--ssh-user` é o login nos pares (padrão: esse mesmo usuário); `--ssh-key
FILE` usa essa chave em vez disso, e o ssh então roda como root.

```bash
curl -fsSLO https://get.veloxsearch.ai/install.sh
# opcional: confira contra os checksums do release
curl -fsSLO https://github.com/tornis-tecnologia/veloxsearch-oss/releases/latest/download/SHA256SUMS
sha256sum --ignore-missing -c SHA256SUMS
sudo bash install.sh install --peers 10.0.0.12,10.0.0.13      # acrescente --ssh-user ubuntu se o login dos pares for diferente
```

**Nó por nó, sem SSH entre eles:**

```bash
# nó 1
sudo bash install.sh init
sudo cat /var/lib/rancher/k3s/server/token > token     # um segredo: copie-o para os nós 2 e 3
# nós 2 e 3
sudo bash install.sh join --server https://10.0.0.11:6443 --token-file token
# nó 1, quando os três estiverem Ready
sudo bash install.sh platform
```

Depois abra `http://<any-node>/` (ou `http://velox.<node-ip>.sslip.io/`) e crie o
admin em `/setup`. O script nunca vê essa senha.

Outras opções úteis:

- `--tls-san <VIP or DNS>`: adiciona o nome que fica à frente dos nós ao
  certificado da API.
- `--version X.Y.Z`: fixa o release do VeloxSearch.
- `--k3s-version`: fixa a versão do k3s.
- `--skip-firewall`: deixa o firewall com você.

Dois outros comandos:

- `preflight` confere um nó sem mudar nada.
- `status` mostra nós, armazenamento e pods.

`uninstall` remove o k3s de um nó, servidor ou agent. Ele pede o hostname antes
(sem terminal, passe `--confirm <hostname>`), e `--purge-data` também apaga
`/var/lib/longhorn`. Rode `--help` para a lista completa.

### 0b. Um servidor, e agents

O mesmo script com um único servidor. Máquinas adicionadas depois entram como
**agents do k3s**: rodam workloads e réplicas do Longhorn, mas não guardam
membro do etcd nem API server. Agents também podem entrar num cluster de três
servidores da §0a.

```bash
# o servidor
sudo bash install.sh init
sudo cat /var/lib/rancher/k3s/server/token > token     # um segredo: copie-o para cada agent
# cada máquina adicional (opcional)
sudo bash install.sh join --agent --server https://10.0.0.11:6443 --token-stdin < token
# o servidor, quando toda máquina estiver Ready: N conta o servidor e os agents
sudo bash install.sh platform --expect-nodes N
```

O `join` se recusa a rodar sem o token (`--token-file`, `--token-stdin` ou
`VELOX_K3S_TOKEN`); o `--token-stdin` o mantém fora do `ps`. Sem agents,
`sudo bash install.sh install --expect-nodes 1` faz a coisa toda num passo só. O
VeloxSearch precisa de pelo menos 8 GiB de RAM alocável no cluster (R4), então um
servidor pequeno precisa de um agent antes de você criar um deployment. Com menos
de três nós, o volume do Postgres começa `degraded` (três réplicas desejadas, no
máximo uma por nó) mas anexa e serve; quando o app dimensiona a contagem de
réplicas do Longhorn pelos nós, os volumes ficam `healthy`.

---

## 1. Plataformas suportadas

| Plataforma | StorageClass padrão | Longhorn instalado? | Ingress de fábrica | Estado de conformidade |
|---|---|---|---|---|
| **minikube** | `standard` (`k8s.io/minikube-hostpath`) — local ao nó | **Sim**, na criação do primeiro deployment (R3) | Não (addon: `minikube addons enable ingress`) | Instalação e boot testados a cada push para `main` (lane de CI `Smoke (minikube)`); não é uma rodada completa de conformidade |
| **k0s** (cru, `--single`) | nenhuma | **Sim**, na criação do primeiro deployment (R3) | Não (só port-forward, R8) | Na frota de conformidade (`k0s-bare`) |
| **k3s** | `local-path` (`rancher.io/local-path`) — local ao nó | **Sim**, na criação do primeiro deployment (R3) | O Traefik é a IngressClass padrão, então o Ingress catch-all do manifesto responde em `http://<node-ip>/` | Na frota de conformidade (`k3s-greenfield`, um cluster Longhorn de 3 nós, e a fixture de recusa `k3s-undersized`) |
| **k8s puro** (kubeadm/EKS/GKE/AKS) | depende do cluster | **Sim**, na criação do primeiro deployment, a menos que já exista uma StorageClass `longhorn` (R3) | depende do cluster | Documentado, **esperado** (kubeadm/EKS/GKE/AKS não testados) |

O que cada linha da frota provou por último, e em qual versão, está registrado
linha a linha no
[`REQUIREMENTS.md`](REQUIREMENTS.md#tested-platforms-the-conformance-fleet-adr-026) — esta tabela não repete
as datas para não divergir delas.

**Como o armazenamento funciona (R3 / ADR-043, emendando a ADR-031).** O Longhorn
é o **único armazenamento de deployment suportado**: os PVCs do OpenSearch são
fixados na StorageClass `longhorn`, qualquer que seja a padrão do seu cluster.

- **Uma StorageClass `longhorn` já presente** → usada como está; nada é instalado.
- **Qualquer outra coisa** — uma padrão local ao nó (`rancher.io/local-path`,
  hostpath, minikube-hostpath), nenhuma padrão, **ou uma padrão de CSI de
  terceiros** (EBS, PD, Azure Disk, Ceph…) → o VeloxSearch instala o Longhorn
  quando você cria o seu primeiro deployment. Ele informa em vez de perguntar: o
  passo de revisão do assistente diz que a instalação vai acontecer, e mostra o
  progresso enquanto ela roda.

> **Pré-requisitos de nó do Longhorn:** todo nó precisa de `open-iscsi` (com o
> `iscsid` rodando), um cliente NFS e `dmsetup`. Um nó sem um deles é nomeado na
> interface com o comando de instalação da sua distribuição, e a criação de
> deployment é recusada até o Longhorn estar utilizável — PVCs nunca ficam
> `Pending`. No Debian/Ubuntu, para o `open-iscsi`:
> `sudo apt-get install -y open-iscsi && sudo systemctl enable --now iscsid`.

**Verificado vs. esperado.** **k3s** e **k0s** têm fixtures de conformidade ao
vivo que percorrem a jornada de ponta a ponta (instalar → primeira execução →
bootstrap → criar deployment). O **minikube** tem evidência contínua de
instalação e boot vinda do CI, mas nenhuma execução da jornada completa, e o
**k8s puro** está documentado a partir do mesmo contrato sem ter passado pela
frota — trate esses blocos de comando como esperado-correto, não como provados
por conformidade.

---

## 2. Levando a imagem para o cluster

### 2a. Pull público (o padrão) — nenhuma credencial

A imagem é publicada num **registry público**, então um cluster com saída para
registries a baixa anonimamente — nenhum namespace para pré-criar, nenhum pull
secret, nenhum binário de cliente. Aplique o manifesto do release; ele cria os
seus próprios namespaces, ServiceAccount e RBAC, e o kubelet baixa a imagem
pública:

```bash
kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=300s
```

Funciona de qualquer estação em que o `kubectl` rode — laptops macOS e arm64
incluídos; só os nós do cluster precisam ser amd64 (R5).

### 2b. Mirror privado (pull autenticado) — alternativa

Se você espelha a imagem num registry **privado** (por exemplo, o seu próprio
projeto `registry.example.com/...`), o cluster precisa de uma credencial para
baixá-la. A ServiceAccount do manifesto do release **não** carrega
`imagePullSecrets` (a imagem padrão é pública), então crie o Secret de pull,
anexe-o à ServiceAccount, e aponte o Deployment para o seu mirror:

```bash
kubectl create namespace veloxsearch-system    # o manifesto também o cria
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

O patch da ServiceAccount precisa vir antes do `set image`: um pod pega os pull
secrets da sua ServiceAccount quando é criado, e é o `set image` que cria o novo
pod. Crie o mesmo Secret `velox-pull` à mão (veja
[SECRETS.md](SECRETS.md#private-registry-pull-credentials); o caminho
`velox init --pull-token` está obsoleto e não tem efeito sobre o catálogo padrão)
antes de aplicar o manifesto com que ele foi construído; o patch da ServiceAccount
e a troca da imagem continuam sendo seus — veja o [`INSTALLER.md`](INSTALLER.md).

### 2c. Side-load (offline / air-gapped) — nenhum registry

Construa ou obtenha o tarball da imagem, e então importe-o no runtime de
contêineres de cada plataforma. A tag que você importa precisa ser **exatamente**
a referência `image:` do manifesto que você aplica — o kubelet procura a imagem
por esse nome. O `deploy/build-image.sh` marca
`docker.io/tornistecnologia/veloxsearch-oss:<version>` por padrão, sendo
`<version>` a que está no `Cargo.toml`:

```bash
deploy/build-image.sh                                              # veja o DEPLOY.md
docker save docker.io/tornistecnologia/veloxsearch-oss:0.10.2 -o veloxsearch.tar
grep -n 'image: docker.io/tornistecnologia' deploy/install.yaml     # precisa nomear a mesma tag
```

O manifesto do release fixa a imagem por **digest**, que uma imagem construída
localmente não carrega — para um side-load, aplique um manifesto cuja linha
`image:` nomeie a tag que você importou.

Importe por plataforma:

| Plataforma | Comando de side-load |
|---|---|
| **minikube** | `minikube image load veloxsearch.tar` |
| **k3s** | `sudo k3s ctr -n k8s.io images import veloxsearch.tar` |
| **k0s** | `sudo k0s ctr -n k8s.io images import veloxsearch.tar` |
| **k8s puro** | por nó: `sudo ctr -n k8s.io images import veloxsearch.tar` (ou `sudo nerdctl -n k8s.io load -i veloxsearch.tar`) — rode em **todo** nó escalonável, ou envie para um registry de onde o cluster possa baixar |

O Deployment usa `imagePullPolicy: IfNotPresent`, então, uma vez que essa tag
esteja presente no runtime, o pod escala contra a imagem local sem nenhum contato
com registry. O Postgres embutido (`docker.io/library/postgres:16-alpine`) é
baixado do mesmo jeito e também precisa de side-load.

---

## 3. Início rápido por plataforma

Toda plataforma segue a mesma forma: **aplique o manifesto → port-forward → abra
o assistente**. Com o pull da imagem pública (§2a) você vai direto para o
`kubectl apply`; os blocos por plataforma abaixo também mostram o comando de
importação por **side-load** para clusters air-gapped (§2c). As diferenças são a
StorageClass padrão e como você alcança o cluster.

### 3a. minikube

```bash
# Piso de recursos: a R4 exige >=8Gi de RAM alocável + 2 vCPU (3x2Gi OpenSearch +
# Dashboards + operator + cert-manager + agent). Recomendado 12Gi/4 vCPU/60GB.
# O minikube reserva overhead, então dimensione a VM acima do piso:
minikube start --memory=12288 --cpus=4 --disk-size=60g

# A SC padrão é `standard` (k8s.io/minikube-hostpath) = local ao nó ⇒ o assistente
# faz o bootstrap do Longhorn na criação do primeiro deployment. O Longhorn precisa
# de open-iscsi no nó:
minikube ssh -- 'sudo apt-get update && sudo apt-get install -y open-iscsi && sudo systemctl enable --now iscsid'

# Só air-gapped (§2c): faça o side-load da imagem PARA DENTRO do nó do minikube (o
# daemon docker do host NÃO é o runtime do cluster). Com saída para registries,
# pule isto — a imagem pública é baixada (§2a).
# minikube image load veloxsearch.tar

# O artefato do release (§5b), nunca o `deploy/install.yaml` de um checkout.
kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=120s

kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# abra http://localhost:3000  → primeira execução: /setup
```

Armadilhas do minikube:
- **Side-load (só air-gapped): o `minikube image load` é obrigatório** — uma
  imagem só no daemon docker do seu host é invisível para o cluster.
- Para **modo ingress** em vez de port-forward: `minikube addons enable ingress`,
  e então mantenha o `minikube tunnel` rodando para que a IngressClass `nginx`
  receba um endereço.

### 3b. k3s (verificado — `k3s-greenfield`)

```bash
# kubeconfig: o k3s escreve /etc/rancher/k3s/k3s.yaml
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml      # ou copie para ~/.kube/config

# A SC padrão é local-path (rancher.io/local-path) = local ao nó ⇒ bootstrap do
# Longhorn. Instale o pré-requisito em todo nó:
sudo apt-get install -y open-iscsi && sudo systemctl enable --now iscsid

# Só air-gapped (§2c) — com saída para registries a imagem pública é baixada (§2a):
# sudo k3s ctr -n k8s.io images import veloxsearch.tar

kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=120s

kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# abra http://localhost:3000  → primeira execução: /setup
```

A fixture `k3s-greenfield` (um nó) percorre este caminho: instalar → R1–R8 ✓ →
cert-manager + operator instalados automaticamente → Longhorn instalado na
primeira criação a partir da padrão local-path. Um cluster k3s de 3 nós que já
tenha uma StorageClass `longhorn` pula a instalação do Longhorn. Se o controller
de addons do k3s depois devolver o `local-path` a padrão, o operator o rebaixa de
novo em favor do `longhorn` (#134). O que cada execução provou por último está no
[`REQUIREMENTS.md`](REQUIREMENTS.md#tested-platforms-the-conformance-fleet-adr-026).

### 3c. k0s (verificado — `k0s-bare`)

```bash
# kubeconfig:
sudo k0s kubeconfig admin > ~/.kube/config
export KUBECONFIG=~/.kube/config

# Um `k0s --single` cru NÃO tem StorageClass padrão ⇒ bootstrap do Longhorn.
# Instale o pré-requisito em todo nó:
sudo apt-get install -y open-iscsi && sudo systemctl enable --now iscsid

# Só air-gapped (§2c) — com saída para registries a imagem pública é baixada (§2a):
# sudo k0s ctr -n k8s.io images import veloxsearch.tar

kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=120s

# O k0s cru não tem controller de ingress ⇒ port-forward é o único modo de acesso (R8):
kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# abra http://localhost:3000  → primeira execução: /setup
```

A fixture `k0s-bare` (um nó) percorre este caminho: instalação do Longhorn por
ausência de padrão + honestidade de port-forward-somente (sem IngressClass ⇒ a
interface só oferece port-forward, e o Ingress catch-all do manifesto fica
inerte). O que cada execução provou por último está no
[`REQUIREMENTS.md`](REQUIREMENTS.md#tested-platforms-the-conformance-fleet-adr-026).

### 3d. k8s puro (kubeadm / EKS / GKE / AKS — esperado, não testado)

```bash
# Use o seu kubeconfig existente (CLI da nuvem, admin.conf do kubeadm, etc.).

# Imagem: o padrão é o pull público (§2a) — `kubectl apply` e o kubelet a baixa.
# Só air-gapped? Faça o side-load em TODO nó escalonável antes (§2c):
#   sudo ctr -n k8s.io images import veloxsearch.tar
#   (ou: sudo nerdctl -n k8s.io load -i veloxsearch.tar)

# Armazenamento: o Longhorn é o único armazenamento de deployment suportado (R3,
# ADR-043) — uma padrão gerenciada da nuvem (gp2/gp3, pd-*, managed-csi) NÃO é
# usada; o Longhorn é instalado na primeira criação, a menos que já exista uma
# StorageClass `longhorn`. Instale open-iscsi, um cliente NFS e dmsetup em todo nó antes.

kubectl apply -f https://get.veloxsearch.ai/install.yml
kubectl -n veloxsearch-system rollout status deployment/veloxsearch --timeout=120s

kubectl -n veloxsearch-system port-forward svc/veloxsearch 3000:80
# abra http://localhost:3000  → primeira execução: /setup
```

Clusters gerenciados (EKS/GKE/AKS) normalmente também têm um LoadBalancer /
IngressClass de verdade, então o modo ingress fica disponível na aba Configurações
assim que você fornecer um domínio (R8). Esta forma é **esperado-correta mas não
testada por conformidade** — verifique contra o
[`REQUIREMENTS.md`](REQUIREMENTS.md) no primeiro uso.

---

## 4. Primeira execução

Uma gravação de 24 segundos de todo este fluxo — setup, conformidade, um
deployment verde, o assistente de criação — está em
[`.github/assets/demo.gif`](../.github/assets/demo.gif) (gravada contra uma API
falsa; nada é provisionado nela).

1. **Abra o assistente** em `http://localhost:3000` (ou no host do seu ingress).
2. **`/setup`** — crie a conta de admin no primeiro boot (ADR-023). A senha é
   gravada com hash bcrypt no Secret `veloxsearch-credentials`; não há
   credenciais em variáveis de ambiente embutidas no manifesto. As sessões
   sobrevivem a reinícios do pod.
3. **Sondagem de conformidade** — o app confere R1–R8 ([`REQUIREMENTS.md`](REQUIREMENTS.md))
   e renderiza cada uma como ✓ / ⚠ / ✗ com texto de remediação. Uma StorageClass
   `longhorn` ausente aparece como remediação (o VeloxSearch vai instalar o
   Longhorn), não como falha. Qualquer ✗ duro (por exemplo, Kubernetes < 1.30,
   < 8 GiB de RAM, arm64, um operator de terceiros) faz o instalador **recusar
   começar** em vez de instalar pela metade.
4. **Autobootstrap** — quando a sondagem passa, o app instala o cert-manager + o
   operator do OpenSearch a partir de bundles vendorizados (`deploy/bootstrap/`).
   O Longhorn, se necessário, é instalado depois, quando o primeiro deployment é
   criado (passo 5). Isso precisa do binding cluster-admin de uso único
   `veloxsearch-bootstrap`, que o app **revoga de si mesmo** quando o bootstrap e
   o armazenamento terminam (ADR-027). O bootstrap instala só o que está
   **ausente**: um componente instalado mas não Ready é aguardado, nunca
   reinstalado, e um operator diferente do que este release vendoriza é reportado
   como R9, nunca alterado (ADR-057). As atualizações aplicam o `upgrade.yaml` do
   release, que não carrega o binding de bootstrap — veja
   [DEPLOY.md, "Rolling out an upgrade"](DEPLOY.md#rolling-out-an-upgrade).
5. **Crie o seu primeiro deployment** — um assistente de quatro passos (ADR-053):
   - **Propósito** — o nome, a versão do OpenSearch, e para que serve o
     deployment: Observabilidade, Segurança ou Busca.
   - **Tamanho** — um preset (pequeno / médio / grande) ou um tamanho
     personalizado. Todo deployment tem 3 nós para quórum; os presets variam
     memória, heap e disco.
   - **Backup** — um repositório de snapshots no S3, opcional. Pular não custa
     nada; a aba Backup do deployment configura isso depois.
   - **Revisão** — para deployments de Observabilidade e Segurança, um botão
     **Logs do cluster Kubernetes (este cluster)** marcado por padrão. Deixe-o
     ligado para levar o coletor de logs do Kubernetes junto com o deployment;
     desmarque e o deployment é criado sem monitores — instale-os depois pela aba
     Dados e integrações dele, e a visão geral diz "nenhum monitor instalado" até
     você fazer isso (#52).

   A criação é condicionada a armazenamento pronto (é aqui que o Longhorn é
   instalado, se estiver faltando); o OpenSearch então sobe nó a nó e fica verde
   no final.

**Hosts que logam só no journald (Debian 13, Fedora, Arch, RHEL recentes).**
Esses hosts não têm `/var/log/syslog`, `/var/log/messages` nem
`/var/log/auth.log`, então os streams `syslog` e `auth` da integração System não
leem nada e o agente continua reportando saudável (#282). Ligue o stream
`journal` da integração System (data stream `logs-system.journal-default`; o
usuário do agente já está em `systemd-journal`), ou instale o rsyslog
(`apt install rsyslog` / `dnf install rsyslog`) para manter os streams de
arquivo; o parsing OCSF do stream `auth` precisa do arquivo. O
`veloxagent/deploy/install.sh` imprime isto como aviso ao detectar um host assim.

---

## 5. Use o seu próprio domínio + certificado TLS (issue #54)

O modo ingress é totalmente do cliente: **o seu domínio, o seu certificado,
qualquer emissor**. Nada aqui depende do cert-manager que o app faz bootstrap
sozinho (essa instância serve os certificados de webhook do operator do
OpenSearch) — mas ela também pode emitir o certificado do dashboards, se você
quiser.

**Domínio.** Em *Configurações → Acesso ao dashboard* escolha **Ingress**,
defina o seu **domínio base** e a IngressClass detectada no seu cluster. Cada
deployment é publicado em `https://<deployment>.<base-domain>`; aponte um
registro DNS wildcard (`*.<base-domain>`) para o seu controller de ingress /
load balancer.

**Certificado — três formas equivalentes de fornecer um** (todas terminam num
Secret `kubernetes.io/tls` no namespace do app que todo Ingress de dashboards
referencia via `spec.tls`):

```bash
# (a) Secret pré-criado — qualquer PKI, sem envolvimento do app.
#     Use um certificado wildcard (*.example.com): os deployments compartilham
#     o domínio base.
kubectl -n veloxsearch-system create secret tls veloxsearch-dashboards-tls \
  --cert=fullchain.pem --key=privkey.pem
# …depois coloque "veloxsearch-dashboards-tls" em Configurações → "Secret TLS".
```

- **(b) Cole o PEM em Configurações** — preencha os campos opcionais *Certificado
  TLS (PEM, opcional)* + *Chave privada TLS (PEM)*; o app cria/atualiza o Secret
  ele mesmo (nomeado pelo campo *Secret TLS*, padrão
  `veloxsearch-dashboards-tls`). Cole de novo para rotacionar um certificado
  renovado. O PEM é guardado só no Secret — ele nunca é devolvido pela API.
- **(c) Deixe um emissor manter o Secret** — por exemplo, um `Certificate` do
  cert-manager (com qualquer `ClusterIssuer`: Let's Encrypt, Vault, a sua CA)
  cujo `secretName` corresponde ao nome que você definiu em Configurações. A
  renovação passa a ser trabalho do emissor; o Ingress continua apontando para o
  mesmo Secret.

**Padrão inalterado:** deixe *Secret TLS* vazio e os Ingresses não carregam
`spec.tls` nenhum — exatamente o comportamento histórico, em que o TLS (se
houver) é terminado na borda (HAProxy, LB da nuvem) ou no certificado padrão do
controller.

Mudar a configuração reaplica o Ingress de todo deployment existente
imediatamente; sem necessidade de reinício.

---

## 5b. Qual URL de manifesto usar, e como verificar o que você baixou

Três lugares servem um manifesto de instalação. Eles não são equivalentes:

| Origem | O que é |
| --- | --- |
| `releases/latest/download/install.yaml` | **Use este.** Um artefato de release com a imagem fixada por **digest**. Imutável: a mesma URL aplicada duas vezes dá os mesmos bytes e a mesma imagem |
| `releases/download/v0.16.1/install.yaml` | O mesmo, fixado em uma versão em vez de seguir a mais nova |
| `deploy/install.yaml` no `main` | A fonte a partir da qual o release é construído. A imagem é uma **tag** de versão, não um digest, e o `main` se move. O CI mantém a tag igual à versão do `Cargo.toml`, então ela nunca nomeia um release mais antigo que a árvore (#54) — mas ainda assim é certo para desenvolvimento, errado para um cluster que você se importa |
| `https://get.veloxsearch.ai/install.yml` | A forma curta que este guia usa: um redirect para `releases/latest/download/install.yaml`, então os mesmos bytes fixados por digest. O workflow diário `Mirror watch` falha se ele deixar de redirecionar para lá ou se os seus bytes diferirem do artefato do release (#37) |

O instalador do zero tem o mesmo arranjo: `https://get.veloxsearch.ai/install.sh`
redireciona para `releases/latest/download/install.sh` (o script da
[§0](#0-ainda-sem-um-cluster-kubernetes), listado no `SHA256SUMS` daquele
release), e o mesmo `Mirror watch` confere esse redirect diariamente.

Cada release também entrega o `upgrade.yaml`: o mesmo manifesto sem o binding
cluster-admin de uso único `veloxsearch-bootstrap` e sem o ConfigMap
`veloxsearch-env`, para que uma atualização mantenha as suas configurações. Ele é
para atualizar uma instalação existente, nunca para uma primeira instalação (o
bootstrap precisa do binding, o pod precisa do ConfigMap) — veja
[DEPLOY.md, "Rolling out an upgrade"](DEPLOY.md#rolling-out-an-upgrade).

### Verificando a imagem

A imagem é assinada no momento do release com o [cosign](https://github.com/sigstore/cosign),
keyless: não há chave de assinatura para roubar, só um certificado de vida curta
ligado ao workflow que a construiu, registrado no log de transparência público do
Rekor. Verificar é conferir *qual workflow, em qual repositório* produziu a
imagem:

```bash
cosign verify docker.io/tornistecnologia/veloxsearch-oss:0.10.2 \
  --certificate-identity-regexp '^https://github\.com/tornis-tecnologia/veloxsearch-oss/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

Uma assinatura que verifica prova que a imagem saiu do workflow de release deste
repositório. Ela **não** prova que a imagem está livre de bugs — proveniência não
é qualidade.

Os pacotes de integração são assinados separadamente, com uma chave ed25519 cuja
metade pública é compilada no binário; essa verificação não é opcional nem sua
para rodar — o control plane recusa um pacote não assinado ou adulterado antes de
aplicá-lo. Veja [`integrations/signing.md`](integrations/signing.md).

---

## 6. Estado / nota de honestidade

- **Caminho padrão:** o manifesto referencia uma **imagem pública**, então
  `kubectl apply -f https://get.veloxsearch.ai/install.yml`
  a baixa com **zero credenciais** e sem binário de cliente, sem namespace nem
  pull secret para pré-criar (§2a).
- **Air-gapped:** o caminho **side-load + `kubectl apply`** (§2c, §3) ainda
  funciona para clusters sem saída para registries, e é o que a frota de
  conformidade roda.
- **Mirror privado:** se você espelha a imagem num registry privado, crie o
  Secret `velox-pull` à mão (veja
[SECRETS.md](SECRETS.md#private-registry-pull-credentials)), anexe-o
  à ServiceAccount `veloxsearch` — o manifesto a entrega sem
  `imagePullSecrets` — e aponte o Deployment para o seu mirror (§2b).

Veja o [`REQUIREMENTS.md`](REQUIREMENTS.md) para o contrato completo da
plataforma, o [`PREMISES.md`](PREMISES.md) para as três premissas operacionais
por trás do autobootstrap (Longhorn / instalação automática do operator +
namespace por deployment), o [`DEPLOY.md`](DEPLOY.md) para o runbook de build /
side-load / rollout de produção, e o [`adr/README.md`](adr/README.md) para as
ADRs referenciadas acima.
