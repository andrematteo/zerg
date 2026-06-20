<p align="center">
  <img src="zerg-rush-banner.svg" alt="ZERG — distributed HTTP load tester" width="100%">
</p>

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-1.75%2B-ce4e2c?logo=rust&logoColor=white">
  <img alt="HTTP" src="https://img.shields.io/badge/HTTP-1.1%20%2F%202-7c3aed">
  <img alt="TLS" src="https://img.shields.io/badge/TLS-rustls-a855f7">
  <img alt="status" src="https://img.shields.io/badge/modo-local%20%2B%20distribu%C3%ADdo-ff6b35">
</p>

# zerg

Um testador de carga HTTP que ataca um alvo com um **enxame** de requisições concorrentes e reporta latência e erros. Roda sozinho em uma máquina ou **distribuído** sobre uma frota de workers — e segue, sem cerimônia, a metáfora Zerg: você gera uma colônia, ela ataca, e o coordenador consolida o estrago.

> Frota pequena demais para a carga pedida? A resposta é canônica: **`Spawn more Overlords.`**

- **`zerg`** — a biblioteca (a lógica do enxame).
- **`zerg_attack`** — o binário/CLI (os modos `local`, `hatchery`, `drone`, `start`, `overlord`).

## A metáfora

| Unidade Zerg | No `zerg` |
|---|---|
| **Swarm** (enxame) | o teste de carga em si — milhares de requisições concorrentes |
| **Drone** | um *worker*: executa a fatia de carga que recebeu e reporta resultados |
| **Hatchery** | o *coordenador*: valida o pedido, divide a carga e consolida os relatórios |
| **Overlord** | o *painel ao vivo* no terminal: totais, req/s instantâneo e erros da frota |
| **Overmind** | a ferramenta HTML de **comparação** de execuções (`overmind-compare.html`) https://github.com/andrematteo/zerg_attack |
| **Capacity probe** | cada Drone mede CPU, memória e o limite de sockets (`ulimit -n`) que sustenta |

## Arquitetura

Modelo **pull**: os Drones só *chamam* a Hatchery (registrar, pedir trabalho, reportar). Nada precisa alcançar o Drone — amigável a NAT/firewall.

```mermaid
flowchart LR
    OP([Operador]) -->|start| H
    subgraph Frota
      direction TB
      H[Hatchery<br/>coordenador]
      D1[Drone]
      D2[Drone]
      D3[Drone]
    end
    D1 -->|register · poll · report| H
    D2 --> H
    D3 --> H
    H -->|work order| D1
    H --> D2
    H --> D3
    O[Overlord<br/>telemetria ao vivo] -.->|GET /status| H
    H -->|runs/*.json| R[(relatórios)]
    R --> OV[Overmind<br/>comparação HTML]
```

## Instalação

```bash
git clone <repo> zerg && cd zerg
cargo build --release
# binário em target/release/zerg_attack
```

## Uso

### Modo local (uma máquina)

Ataca um alvo direto, sem frota:

```bash
zerg_attack local \
  --url https://example.com \
  --duration 30s \
  --concurrency 400 \
  --threads 4 \
  --timeout 15s
```

Para replicar tráfego real, alimente um **HAR** capturado e injete um token fresco:

```bash
zerg_attack local --url https://api.example.com \
  --har captura.har --token "$TOKEN" --json
```

Cada endpoint do HAR vira um enxame próprio, rodando em paralelo, com telemetria e relatório **por endpoint**.

### Modo distribuído (frota)

```bash
# 1) na máquina coordenadora — sobe a Hatchery
zerg_attack hatchery --bind 0.0.0.0:7700

# 2) em cada worker — registra um Drone na frota
zerg_attack drone -H http://COORD:7700 --name drone-01
zerg_attack drone -H http://COORD:7700 --name drone-02

# 3) de qualquer lugar — abre o painel ao vivo
zerg_attack overlord -H http://COORD:7700

# 4) dispara o ataque (a carga total é dividida pela frota)
zerg_attack start -H http://COORD:7700 \
  --url https://api.example.com \
  --concurrency 1200 --threads 8 --duration 60s \
  --har captura.har --token "$TOKEN"
```
> https://github.com/andrematteo/zerg_attack

A Hatchery valida a concorrência pedida contra a **capacidade somada** da frota (baseada no limite de sockets de cada Drone, com margem de segurança). Se não couber:

```
Rejected: Spawn more Overlords.
```

Ao terminar, o relatório consolidado é impresso no terminal da Hatchery e salvo em `runs/run-<timestamp>-<run_id>.json`, já com `run_params`, `timeline` da frota e `endpoint_timeline` por endpoint.

## Overmind — comparação de execuções

<p align="center">
  <img src="assets/overmind-preview.svg" alt="Overmind — painel de comparação" width="100%">
</p>

`overmind-compare.html` é um painel de página única (sem dependências externas) para comparar várias execuções. Abra o arquivo no navegador e arraste os `run-*.json`. Ele mostra:

- **Vitais** (KPIs): vazão, p99, taxa de erro.
- **Ranking** das cepas (vazão + p99 invertido + taxa de erro, normalizados).
- **Mutação por endpoint**: p99, requisições e erros vs. baseline, com **♛** marcando a cepa vencedora (menos erros, depois menor p99).
- **Carga vs. resposta**: dispersão de concorrência × latência.
- **Linha do tempo da frota** e **por endpoint** (quantidade ou tempo de resposta), com opção **"Todos os endpoints"** em grade de mini-gráficos.

## Higiene de HAR

Antes de replicar um HAR, limpe segredos com o utilitário `har_sanitize`:

```bash
# manter só endpoints de API, remover login/logout que rotacionam a sessão
har_sanitize captura.har --keep /api --redact -o limpa.har
```
>https://github.com/andrematteo/har_sanitizer

Suporta `--keep`/`--remove` (filtro por URL), `--redact` (mascara cookies, `Authorization`, `x-api-key`, tokens em query e chaves sensíveis no corpo JSON), `--strip-cookies` e `--strip-auth`. A própria biblioteca também descarta `cookie`/`authorization` capturados na hora de montar as requisições, para que apenas o token injetado em runtime valha.

## Como biblioteca

```rust
use std::time::Duration;

let result = zerg::swarm("https://example.com")
    .concurrency(200)
    .threads(4)
    .duration(Duration::from_secs(30))
    .zerg()?;

println!("{result}");
# Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
```

Customize a requisição e o critério de sucesso com `.request(..)` e `.expecting(..)`; monte corpos com `empty()`, `full(..)` ou a macro `json!`.

## Relatório (JSON)

Cada execução produz, por endpoint e no agregado `total`:

```jsonc
{
  "endpoints": {
    "GET /api/users": {
      "requests": { "success": 540, "total": 566, "errors": 26 },
      "reqs_per_second": 56.6,
      "latency_ms": { "avg": 120.3, "p50": 90.1, "p99": 842.0, "min": 12.0, "max": 1500.0 },
      "errors": { "http": { "500": 26 }, "tcp": {} }
    }
  },
  "total": { "...": "..." },
  "run_params": { "concurrency": 1200, "threads": 8, "duration_secs": 60.0, "drones": 3 },
  "timeline": [ { "t_secs": 1.0, "success": 40, "http_error": 0, "tcp_error": 0 } ],
  "endpoint_timeline": {
    "GET /api/users": [ { "t_secs": 1.0, "count": 40, "errors": 0, "avg_ms": 118.2 } ]
  }
}
```

Percentis usam *t-digest* (calculados sob demanda); contagens e erros são exatos.

## Testes

```bash
cargo test
```

Cobre a lógica pura (offline, sem alvo HTTP): agregação de `BenchmarkResult`, contadores e percentis, os contadores ao vivo do `Progress`/`ProgressMap`, parsing/retarget de HAR e headers proibidos, classificação de erros, validação do `swarm` e o `with_path` de URI.

## Estrutura

| Arquivo | Papel |
|---|---|
| `lib.rs` | o enxame: `Swarm`/`SwarmBuilder`, o laço quente, TLS/HTTP2 |
| `runner.rs` | transforma um cenário (HAR ou `GET /`) em resultados por endpoint |
| `har.rs` | carrega/retargeta um HAR, descarta headers perigosos |
| `result.rs` | `BenchmarkResult` — métricas, merge, percentis |
| `progress.rs` | contadores atômicos ao vivo (`Progress`, `ProgressMap`) |
| `capacity.rs` | mede a capacidade do host (sockets, CPU, memória) |
| `protocol.rs` | tipos REST/JSON entre Hatchery e Drones |
| `hatchery.rs` | coordenador: registro, split, consolidação, timelines |
| `drone.rs` | worker: registra, executa, transmite telemetria, reporta |
| `overlord.rs` | painel de telemetria ao vivo no terminal |
| `table.rs` | renderização em tabela e em JSON dos relatórios |
| `main.rs` | CLI (`local`/`hatchery`/`drone`/`start`/`overlord`) |
| `overmind-compare.html` | painel HTML de comparação de execuções |

---
