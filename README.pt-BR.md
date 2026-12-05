<div align="center">

<img src=".github/assets/logo.svg" width="92" alt="Logo do VeloxSearch" />

# VeloxSearch

**Alternativa self-hosted ao Amazon OpenSearch Service e ao Elastic Cloud Enterprise — em qualquer cluster Kubernetes.**

Transforma um cluster Kubernetes cru em uma plataforma OpenSearch gerenciada: crie,
atualize, faça backup e colete logs pelo navegador.

[![CI](https://github.com/tornis-tecnologia/veloxsearch-oss/actions/workflows/ci.yml/badge.svg)](https://github.com/tornis-tecnologia/veloxsearch-oss/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/tornis-tecnologia/veloxsearch-oss?sort=semver)](https://github.com/tornis-tecnologia/veloxsearch-oss/releases/latest)
[![License: AGPL v3](https://img.shields.io/badge/License-AGPL_v3-blue.svg)](LICENSE)
[![Docker pulls](https://img.shields.io/docker/pulls/tornistecnologia/veloxsearch-oss?logo=docker&label=pulls)](https://hub.docker.com/r/tornistecnologia/veloxsearch-oss)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/tornis-tecnologia/veloxsearch-oss/badge)](https://scorecard.dev/viewer/?uri=github.com/tornis-tecnologia/veloxsearch-oss)

[Site](https://get.veloxsearch.ai/pt) · [Guia do usuário](https://get.veloxsearch.ai/docs/pt) · [Instalação](#instalação) · [Como se compara](#como-se-compara) · [Discussions](https://github.com/tornis-tecnologia/veloxsearch-oss/discussions) · [Roadmap](docs/ROADMAP.md)

*Read in English: [README.md](README.md) · Leer en español: [README.es.md](README.es.md)*

<img src=".github/assets/demo.gif" width="860" alt="Um tour pelo console: o assistente de criação (básico, tamanho, revisão), um deployment sendo criado nó a nó, o catálogo de Dados e integrações e a frota do Velox Mesh" />

</div>

O VeloxSearch é um control plane com interface web que roda dentro do seu próprio
cluster Kubernetes. Você aponta para o cluster e abre o navegador: ele confere se
o cluster dá conta, instala o que falta (cert-manager, o operator do OpenSearch,
Longhorn), cria deployments OpenSearch por um assistente de quatro passos, liga a
coleta de logs e depois cuida do trabalho do dia 2 — upgrades de versão,
snapshots, rotação de credenciais.

**Código aberto sob a [GNU AGPL-3.0-only](LICENSE).** Hospedar por conta própria
— para o seu time ou a sua empresa, inclusive com fins comerciais — é gratuito e
não depende de nada da nossa parte. A única obrigação: se você modificar o
VeloxSearch e deixar outras pessoas usarem a sua versão pela rede, precisa
oferecer a elas o código-fonte dessa versão. [Detalhes abaixo](#licença).

## Instalação

Dois caminhos — a escolha depende de você já ter Kubernetes ou não.

**Do zero** (servidores ou VMs Linux sem nada): um script monta o k3s (três
servidores em HA, ou um servidor com agentes opcionais), instala Longhorn e
VeloxSearch e no fim mostra a URL.

```bash
curl -fsSLO https://get.veloxsearch.ai/install.sh
sudo bash install.sh install --peers 10.0.0.12,10.0.0.13   # one server: install --expect-nodes 1
```

**Kubernetes existente**: aplique o manifesto da release.

```bash
kubectl apply -f https://get.veloxsearch.ai/install.yml
```

Depois abra `http://<ip-do-nó>:30080` (ou `kubectl -n veloxsearch-system
port-forward svc/veloxsearch 3000:80` e <http://localhost:3000>) e crie a conta
de admin — o app assume dali. Os dois caminhos em detalhe:
[`docs/INSTALL.pt-BR.md`](docs/INSTALL.pt-BR.md), ou o
[guia do usuário no site](https://get.veloxsearch.ai/docs/pt).

## Telas

<table>
  <tr>
    <td width="50%"><a href=".github/assets/screens/create-purpose.png"><img src=".github/assets/screens/create-purpose.png" alt="Novo deployment, passo 1: nome, versão do OpenSearch e propósito — Observabilidade, Segurança ou Busca — com o que cada um retém, coleta e configura, e um resumo do que sobra no cluster" /></a></td>
    <td width="50%"><a href=".github/assets/screens/create-review.png"><img src=".github/assets/screens/create-review.png" alt="Novo deployment, revisão: nome, propósito, retenção, versão, tamanho (pequeno, três nós, 2 GiB) e fontes de dados, com o botão Criar deployment" /></a></td>
  </tr>
  <tr>
    <td align="center"><sub>Criar, passo 1: o propósito define retenção e padrões</sub></td>
    <td align="center"><sub>Criar, passo 4: revisão antes de provisionar qualquer coisa</sub></td>
  </tr>
  <tr>
    <td width="50%"><a href=".github/assets/screens/data-integrations.png"><img src=".github/assets/screens/data-integrations.png" alt="Aba Dados e integrações de um deployment: a stack OpenTelemetry opcional e o catálogo do registry com integrações assinadas — sistema, Docker, logs customizados, collectd e outras" /></a></td>
    <td width="50%"><a href=".github/assets/screens/velox-mesh.png"><img src=".github/assets/screens/velox-mesh.png" alt="Aba Velox Mesh de um deployment: a frota de agentes em hosts fora do cluster, com status, policy, CPU, memória, último report e versão" /></a></td>
  </tr>
  <tr>
    <td align="center"><sub>Dados e integrações: pacotes assinados, OpenTelemetry opcional</sub></td>
    <td align="center"><sub>Velox Mesh: agentes em hosts fora do cluster, como uma frota</sub></td>
  </tr>
</table>

<sub>As capturas estão com a interface em inglês; ela também fala português e espanhol.</sub>

## Por que o VeloxSearch

- **Um assistente no lugar de uma pasta de YAML.** Propósito → tamanho →
  snapshot → revisão. Os presets de dimensionamento vêm do backend; o propósito
  escolhido já define retenção, detectores e padrões de índice para você.
- **Ele confere antes de mexer.** Oito requisitos numerados são testados logo de
  início. Um cluster fora do envelope recebe uma recusa clara, dizendo o que
  falhou — nunca uma instalação pela metade.
- **Instala os próprios pré-requisitos e depois devolve a chave.** cert-manager,
  o operator do OpenSearch e — quando o cluster não tem armazenamento próprio —
  o Longhorn chegam sozinhos, e o app **revoga o
  próprio binding de cluster-admin** quando termina.
- **Logs chegando sem escrever pipeline.** Integrações de um clique para nginx,
  postgres, redis, mysql, traefik, mongo, rabbitmq, kafka e Kubernetes entregam
  juntos o pipeline de ingestão, o index template, a política de retenção e o
  agente de coleta.
- **O dia 2 já vem pronto.** Upgrades de versão um nó por vez (esperando o verde
  entre eles e recusando downgrades que o operator não sabe desfazer),
  agendamentos de snapshot em S3, rotação da senha de admin e uma stack
  OpenTelemetry opcional.
- **Status que se explica.** Uma operação travada é explicada com fatos do
  cluster — qual shard, qual nó, há quanto tempo — em vez de um spinner.
- **Seu cluster, seus dados.** Nada roda fora da sua infraestrutura, e o estado
  dos deployments fica em objetos Kubernetes que você inspeciona com `kubectl`.

**Para onde está indo:** o [`docs/ROADMAP.md`](docs/ROADMAP.md) mostra o que está
em andamento, o que vem depois e o que deliberadamente não está nos planos.

**Quer ver funcionando no seu próprio cluster?** [Solicite uma demonstração](https://get.veloxsearch.ai/pt#demo).
Instalação, configuração e suporte pagos estão disponíveis com a VettorData, a mantenedora.

---

## Como se compara

O VeloxSearch roda o operator do OpenSearch por baixo — não o substitui. Ele
acrescenta o que você teria de construir em volta, numa infraestrutura que você
controla.

| | VeloxSearch | Amazon OpenSearch Service | Elastic Cloud Enterprise |
| --- | --- | --- | --- |
| Motor | OpenSearch | OpenSearch | Elasticsearch / Elastic Stack |
| Onde roda | No seu Kubernetes (k3s, k0s, kubeadm, minikube), em qualquer hardware ou nuvem | Só em regiões da AWS | Nos seus hosts ou VMs com Docker/Podman — não em Kubernetes |
| Licença e preço | AGPL-3.0, gratuito; suporte pago opcional | Por hora de instância, armazenamento e tráfego, em dólar | Assinatura Enterprise; preço não publicado |
| Menor instalação | 8 GiB de RAM livres num cluster, ou 3 servidores pelo `install.sh` | Gerenciado — nada para rodar | 3 hosts × 128 GB de RAM ("small") |
| Criar um cluster | Assistente de quatro passos por propósito (Observabilidade, Segurança, Busca) | Assistente de domínio ou API | Templates de deployment |
| Upgrades e restarts | Rolling, um nó por vez, a partir do verde, downgrades inseguros recusados | Blue/green; ações de restart | Upgrade em um clique; restart rolling |
| Backups | Snapshots agendados em qualquer armazenamento compatível com S3 | Automáticos a cada hora + manuais no S3 | A cada 30 min; restauração pela interface |
| Tiers de dados, autoscaling, zonas | Ainda não | UltraWarm/cold; Auto-Tune; Multi-AZ | Hot→frozen; autoscaling por armazenamento; 2–3 zonas |
| Coleta de logs | Integrações assinadas, agentes no cluster e em hosts (Velox Mesh), OpenTelemetry opcional | OpenSearch Ingestion, Kinesis, Firehose | Elastic Agent, Fleet, 300+ integrações |
| SSO no Dashboards/Kibana | LDAP/AD, OIDC, SAML, JWT por deployment | Cognito, SAML | SSO por deployment ou plataforma |
| Onde ficam os dados | Na sua infraestrutura, no seu país | Na região da AWS escolhida | Na sua infraestrutura |

Cada linha, com fontes e as lacunas que ainda temos (sem restauração pela
interface, sem tiers de dados, sem autoscaling, sem posicionamento por zona,
ainda sem SSO no console): **[docs/COMPARISON.pt-BR.md](docs/COMPARISON.pt-BR.md)**.

---

## É para você?

**Provavelmente serve se…**

- você quer OpenSearch no seu próprio Kubernetes, não um serviço de busca hospedado
- você roda k3s / k0s / kubeadm / minikube em hardware que você controla
- você prefere clicar num assistente a manter na mão CRs do operator, políticas
  ISM, index templates e configs de Fluent Bit

**Provavelmente não serve se…**

- você precisa de um serviço gerenciado em nuvem — isto instala no *seu* cluster
- seu cluster é **brownfield**: um operator de OpenSearch já existente, ou um
  cert-manager anterior ao 1.16, está fora do escopo da v1 e o instalador recusa
  em vez de brigar com ele
- você está em **arm64**, Kubernetes **< 1.30**, OpenShift ou nós Windows
- você precisa escolher a StorageClass de cada deployment — não há seletor:
  Longhorn quando presente, senão a StorageClass padrão do cluster
- você precisa de instalação air-gapped sem preparo nenhum — o bootstrap baixa
  imagens do docker.io, quay.io e cr.fluentbit.io, então um cluster offline
  precisa carregá-las antes ([INSTALL §2c](docs/INSTALL.md#2c-side-load-offline--air-gapped--no-registry-at-all))

**Requisitos, em uma frase:** Kubernetes **≥ 1.30**, **amd64**, **≥ 8 GiB** de
RAM alocável e **2 vCPU** livres (12 GiB / 4 vCPU / 60 GB recomendados para um nó
único confortável), saída para registries, cluster-admin **só na hora da
instalação**, e nenhum operator de OpenSearch já rodando. Os deployments usam o
Longhorn quando presente, senão a StorageClass padrão do cluster (um padrão
local ao nó funciona, com um aviso de durabilidade); sem padrão nenhum, o
VeloxSearch instala o Longhorn, e se faltar algum pacote dele em um nó, a
interface diz qual nó e qual comando rodar. O contrato completo — cada requisito,
sua verificação e sua mensagem de recusa — está no
[`docs/REQUIREMENTS.md`](docs/REQUIREMENTS.md).

---

## Como funciona

```
      navegador
         │
    ┌────▼─────────────────────────┐
    │  veloxsearch (binário único) │   Rust · Axum · kube-rs
    │  SPA React servida em /      │   um Deployment, um Service
    └────┬─────────────────────────┘
         │  API do Kubernetes (RBAC restrito, posse checada)
    ┌────▼──────────────┬──────────────────┬──────────────────┐
    │ operator do       │ cert-manager     │ Longhorn         │
    │ OpenSearch        │ (certs webhook)  │ (PVCs)           │
    └────┬──────────────┴──────────────────┴──────────────────┘
         │  CRs OpenSearchCluster
    ┌────▼───────────────────────────────────────────────────┐
    │ por deployment: nós OpenSearch + Dashboards            │
    │ + agentes de coleta no namespace do tenant             │
    └────────────────────────────────────────────────────────┘
```

O control plane é um binário único com a SPA embutida. Ele conversa com a API do
Kubernetes e com as APIs HTTP do OpenSearch e do Dashboards de cada deployment. O
estado do deployment vive no CR `OpenSearchCluster`, não num banco de dados, então
o cluster continua sendo a fonte da verdade. Os comportamentos autogerenciados e
as permissões de cada um estão no [`docs/PREMISES.md`](docs/PREMISES.md); os
detalhes internos, no [`docs/ARCHITECTURE.pt-BR.md`](docs/ARCHITECTURE.pt-BR.md).

---

## Documentação

| | |
|---|---|
| [`docs/INSTALL.pt-BR.md`](docs/INSTALL.pt-BR.md) | Do zero à interface no ar: instalação por plataforma, mirrors privados, side-load, primeiro acesso, domínio e TLS próprios |
| [`docs/REQUIREMENTS.md`](docs/REQUIREMENTS.md) | O contrato de plataforma: R1–R8, verificações, mensagens de recusa, plataformas testadas |
| [`docs/ARCHITECTURE.pt-BR.md`](docs/ARCHITECTURE.pt-BR.md) | Como o control plane é montado, e as duas convenções que sustentam tudo |
| [`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md) | O ciclo local, e como rodar os testes que precisam de Postgres ou de um checkout do registry |
| [`docs/DEPLOY.md`](docs/DEPLOY.md) | Construir e publicar um release; side-load air-gapped |
| [`docs/INSTALLER.md`](docs/INSTALLER.md) | A CLI `velox`, para instalações a partir de um mirror privado |
| [`docs/SECRETS.md`](docs/SECRETS.md) | Todo secret que o control plane lê ou cria, e como rotacionar |
| [`docs/PREMISES.md`](docs/PREMISES.md) | Os comportamentos autogerenciados e as permissões que cada um exige |
| [`docs/ROADMAP.md`](docs/ROADMAP.md) | O que está planejado, o que está em aberto, e o que deliberadamente não será feito |
| [`docs/COMPARISON.pt-BR.md`](docs/COMPARISON.pt-BR.md) | O VeloxSearch frente ao Amazon OpenSearch Service e ao Elastic Cloud Enterprise, recurso por recurso, com fontes |
| [`docs/adr/README.md`](docs/adr/README.md) | O que cada número de ADR citado no código decidiu |
| [`docs/integrations/`](docs/integrations/) | Formato dos pacotes de integração: schema do manifesto, interpolação, assinatura |
| [`CHANGELOG.md`](CHANGELOG.md) | O que mudou em cada release |

Estrutura: `src/` control plane e a CLI `velox` · `frontend/` SPA React ·
`deploy/` manifesto de instalação, Dockerfile, bundles de bootstrap, templates de
tenant · `migrations/` schema · `tests/*_check.py` verificações de aceitação
executáveis.

---

## Maturidade

Rodando em produção para o próprio autor, e deliberadamente estreito em vez de
amplamente compatível: o envelope de requisitos é mantido pequeno para que tudo
dentro dele funcione, em vez de degradar de formas interessantes fora dele.

Sai release com frequência: 21 releases da v0.8.0 (2026-08-24) à v0.16.1
(2026-12-01). Toda release traz um `install.yaml` fixado por digest, o
`SHA256SUMS` e uma imagem assinada com cosign, e o CI roda uma lane de upgrade
N-1 → N além da lane de smoke no minikube. O Velox Mesh — coleta de hosts fora
do cluster — chegou na 0.15 e é a parte mais nova e menos exercitada.

A última rodada registrada da frota de conformidade foi contra a v0.8.0, em
2026-08-25 (evidência linha a linha no [`docs/REQUIREMENTS.md`](docs/REQUIREMENTS.md)):
instalação → conformidade → recusa verificadas ao vivo em k3s, k0s e um cluster
real de 3 nós com Longhorn. As duas falhas que ela encontrou — deployments de nó
único travando na contagem de réplicas do Longhorn
([#26](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/26)) e o
rolling restart pós-verde preso na recuperação de shards
([#27](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/27)) — foram
corrigidas na 0.8.1. Uma lane de CI no trunk sobe a última imagem publicada no
minikube a cada push. O multi-tenancy está completo o bastante para rodar, mas
vem desligado por padrão, e a stack de observabilidade OpenTelemetry está
publicada mas teve pouco uso no mundo real.

---

## Comunidade e suporte

- **Dúvidas e ideias:** [GitHub Discussions](https://github.com/tornis-tecnologia/veloxsearch-oss/discussions) (pode escrever em português)
- **Bugs e relatos de instalação:** [abra uma issue](https://github.com/tornis-tecnologia/veloxsearch-oss/issues/new/choose)
- **Segurança:** advisory privado, nunca issue pública — [SECURITY.md](SECURITY.md)
- **Releases:** *Watch → Custom → Releases*, ou a categoria Announcements do Discussions
- **Instalação, configuração e suporte pagos:** [VettorData](https://get.veloxsearch.ai/pt#demo),
  a mantenedora. O software é o mesmo código AGPL de qualquer forma.

Prazos de resposta e como escrever um bom relato: [SUPPORT.md](SUPPORT.md). Quem
mantém: [MAINTAINERS.md](MAINTAINERS.md). Usa o VeloxSearch? Inclua sua
organização em [ADOPTERS.md](ADOPTERS.md).

## Como contribuir

Contribuições são bem-vindas. Comece pelo [`CONTRIBUTING.pt-BR.md`](CONTRIBUTING.pt-BR.md)
— ele cobre o setup local, o sign-off DCO que todo commit precisa, e as duas
convenções que este código segue e que não são óbvias de fora: posse é imposta
pelo sistema de tipos e não por verificações, e os módulos que decidem coisas
deliberadamente não fazem nenhuma chamada ao cluster.

Três pontos de partida que não exigem Rust:

- Issues com a etiqueta [`good first issue`](https://github.com/tornis-tecnologia/veloxsearch-oss/labels/good%20first%20issue)
- **Novas integrações de log** — uma integração é um pacote de *dados* assinado,
  não código. Elas vivem em
  [`veloxsearch-registry`](https://github.com/tornis-tecnologia/veloxsearch-registry)
- **Traduções** — toda string da interface está em `frontend/i18n.jsx`

Leia o [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md) antes de participar, e o
[`SECURITY.md`](SECURITY.md) antes de reportar qualquer coisa relacionada a
segurança — vulnerabilidades vão por advisory privado, nunca por issue pública.

---

## Licença

**GNU Affero General Public License v3.0 only** (`AGPL-3.0-only`). Texto completo
em [LICENSE](LICENSE); todo arquivo-fonte carrega o header SPDX, e o
`Cargo.toml` declara o mesmo.

O que isso significa na prática:

- **Rodar é livre** — internamente ou comercialmente, sem custo.
- **Modificar é permitido.**
- **A Seção 13 é a que importa ler.** Se você disponibilizar o VeloxSearch a
  outros usuários *pela rede* — inclusive uma versão modificada — você precisa
  oferecer a esses usuários o código-fonte completo correspondente da versão com
  a qual eles estão interagindo, sob esta mesma licença. Para uma ferramenta cujo
  propósito inteiro é ser uma interface web que outras pessoas usam, essa
  cláusula é o ponto, não uma nota de rodapé.

As dependências são compatíveis com a AGPL: MIT, Apache-2.0, BSD, ISC, Zlib,
Unicode-3.0 e CDLA-Permissive-2.0 do lado Rust; MIT, Apache-2.0, BSD-3-Clause,
0BSD, ISC e MPL-2.0 no frontend, com MPL apenas em ferramenta de build. Nenhum
código GPL-2.0-only, SSPL, BUSL ou não-comercial é linkado. Confira você mesmo:

```bash
cargo install cargo-deny && cargo deny check licenses
```

Contribuições recebidas entram sob a mesma licença, certificadas por um sign-off
[DCO](https://developercertificate.org/) em cada commit, em vez de um CLA. Veja o
[`CONTRIBUTING.pt-BR.md`](CONTRIBUTING.pt-BR.md).
