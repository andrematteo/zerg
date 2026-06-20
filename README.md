<p align="center">
  <img src="zerg-rush-banner.svg" alt="ZERG — distributed HTTP load tester" width="100%">
</p>

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-1.75%2B-ce4e2c?logo=rust&logoColor=white">
  <img alt="HTTP" src="https://img.shields.io/badge/HTTP-1.1%20%2F%202-7c3aed">
  <img alt="TLS" src="https://img.shields.io/badge/TLS-rustls-a855f7">
  <img alt="status" src="https://img.shields.io/badge/mode-local%20%2B%20distributed-ff6b35">
</p>

# zerg

An HTTP load tester that attacks a target with a **swarm** of concurrent requests and reports latency and errors. It runs standalone on one machine or **distributed** across a fleet of workers — and leans, unapologetically, on the Zerg metaphor: you spawn a colony, it attacks, and the coordinator consolidates the damage.

> Fleet too small for the requested load? The answer is canonical: **`Spawn more Overlords.`**

- **`zerg`** — the library (the swarm logic).
- **`zerg_attack`** — the binary/CLI (the `local`, `hatchery`, `drone`, `start`, `overlord` modes).

## The metaphor

| Zerg unit | In `zerg` |
|---|---|
| **Swarm** | the load test itself — thousands of concurrent requests |
| **Drone** | a *worker*: runs the slice of load it was given and reports results |
| **Hatchery** | the *coordinator*: validates the request, splits the load, consolidates reports |
| **Overlord** | the *live dashboard* in the terminal: totals, instantaneous req/s, fleet errors |
| **Overmind** | the HTML tool for **comparing** runs (`overmind-compare.html`) (https://github.com/andrematteo/zerg_attack) |
| **Capacity probe** | each Drone measures CPU, memory, and the socket limit (`ulimit -n`) it can sustain |

## Architecture

**Pull** model: Drones only ever *call* the Hatchery (register, ask for work, report). Nothing needs to reach the Drone — NAT/firewall friendly.

```mermaid
flowchart LR
    OP([Operator]) -->|start| H
    subgraph Fleet
      direction TB
      H[Hatchery<br/>coordinator]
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
    O[Overlord<br/>live telemetry] -.->|GET /status| H
    H -->|runs/*.json| R[(reports)]
    R --> OV[Overmind<br/>HTML comparison]
```

## Installation

```bash
git clone <repo> zerg && cd zerg
cargo build --release
# binary at target/release/zerg_attack
```

## Usage

### Local mode (single machine)

Attack a target directly, no fleet:

```bash
zerg_attack local \
  --url https://example.com \
  --duration 30s \
  --concurrency 400 \
  --threads 4 \
  --timeout 15s
```

To replay real traffic, feed it a captured **HAR** and inject a fresh token:

```bash
zerg_attack local --url https://api.example.com \
  --har capture.har --token "$TOKEN" --json
```

Each HAR endpoint becomes its own swarm, running in parallel, with **per-endpoint** telemetry and reporting.

### Distributed mode (fleet)

```bash
# 1) on the coordinator machine — bring up the Hatchery
zerg_attack hatchery --bind 0.0.0.0:7700

# 2) on each worker — register a Drone with the fleet
zerg_attack drone -H http://COORD:7700 --name drone-01
zerg_attack drone -H http://COORD:7700 --name drone-02

# 3) from anywhere — open the live dashboard
zerg_attack overlord -H http://COORD:7700

# 4) launch the attack (the total load is split across the fleet)
zerg_attack start -H http://COORD:7700 \
  --url https://api.example.com \
  --concurrency 1200 --threads 8 --duration 60s \
  --har capture.har --token "$TOKEN"
```
> https://github.com/andrematteo/zerg_attack

The Hatchery validates the requested concurrency against the fleet's **combined capacity** (based on each Drone's socket limit, with a safety margin). If it doesn't fit:

```
Rejected: Spawn more Overlords.
```

When it finishes, the consolidated report is printed in the Hatchery's terminal and saved to `runs/run-<timestamp>-<run_id>.json`, already including `run_params`, the fleet `timeline`, and the per-endpoint `endpoint_timeline`.

## Overmind — run comparison

<p align="center">
  <img src="assets/overmind-preview.svg" alt="Overmind — comparison dashboard" width="100%">
</p>

`overmind-compare.html` is a single-page dashboard (no external dependencies) for comparing several runs. Open the file in a browser and drag in the `run-*.json` files. It shows:

- **Vitals** (KPIs): throughput, p99, error rate.
- **Ranking** of the strains (throughput + inverted p99 + error rate, normalized).
- **Mutation per endpoint**: p99, requests, and errors vs. baseline, with **♛** marking the winning strain (fewest errors, then lowest p99).
- **Load vs. response**: scatter of concurrency × latency.
- **Fleet timeline** and **per-endpoint timeline** (count or response time), with an **"All endpoints"** option as a grid of small multiples.

## HAR hygiene

Before replaying a HAR, scrub secrets with the `har_sanitize` utility:

```bash
# keep only API endpoints, drop login/logout that rotate the session
har-sanitize capture.har --keep /api --redact -o clean.har
```
>https://github.com/andrematteo/har_sanitizer


It supports `--keep`/`--remove` (filter by URL), `--redact` (masks cookies, `Authorization`, `x-api-key`, query tokens, and sensitive keys in the JSON body), `--strip-cookies`, and `--strip-auth`. The library itself also drops captured `cookie`/`authorization` headers when building requests, so only the token injected at runtime applies.

## As a library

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

Customize the request and the success criterion with `.request(..)` and `.expecting(..)`; build bodies with `empty()`, `full(..)`, or the `json!` macro.

## Report (JSON)

Each run produces, per endpoint and in the aggregated `total`:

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

Percentiles use a *t-digest* (computed on demand); counts and errors are exact.

## Tests

```bash
cargo test
```

Covers the pure logic (offline, no HTTP target): `BenchmarkResult` aggregation, counts and percentiles, the live `Progress`/`ProgressMap` counters, HAR parsing/retargeting and forbidden headers, error classification, `swarm` validation, and URI `with_path`.

## Layout

| File | Role |
|---|---|
| `lib.rs` | the swarm: `Swarm`/`SwarmBuilder`, the hot loop, TLS/HTTP2 |
| `runner.rs` | turns a scenario (HAR or `GET /`) into per-endpoint results |
| `har.rs` | loads/retargets a HAR, drops dangerous headers |
| `result.rs` | `BenchmarkResult` — metrics, merge, percentiles |
| `progress.rs` | live atomic counters (`Progress`, `ProgressMap`) |
| `capacity.rs` | probes host capacity (sockets, CPU, memory) |
| `protocol.rs` | REST/JSON types between Hatchery and Drones |
| `hatchery.rs` | coordinator: registration, split, consolidation, timelines |
| `drone.rs` | worker: registers, runs, streams telemetry, reports |
| `overlord.rs` | live telemetry dashboard in the terminal |
| `table.rs` | table and JSON rendering of the reports |
| `main.rs` | CLI (`local`/`hatchery`/`drone`/`start`/`overlord`) |
| `overmind-compare.html` | HTML run-comparison dashboard |

---
