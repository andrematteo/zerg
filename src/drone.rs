//! The Drone: a worker that registers with the Hatchery, polls for work, runs
//! its assigned slice of load, and submits per-endpoint results back.
//!
//! It is a pure client — every interaction is an outbound call to the Hatchery,
//! so a Drone works behind NAT/firewalls with no inbound ports.

use std::time::Duration;

use crate::capacity;
use crate::protocol::*;

/// Runs the Drone agent loop: probe capacity, register, then poll for and
/// execute work orders until the Hatchery signals shutdown. With `once`, the
/// Drone exits after completing a single order.
///
/// `name` is an optional preferred id (the Hatchery assigns `drone-NN` if
/// omitted); `max_concurrency` caps the advertised capacity.
pub fn run(
    hatchery_url: &str,
    name: Option<String>,
    max_concurrency: Option<usize>,
    once: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let capacity = capacity::probe(max_concurrency);
    eprintln!(
        "Drone: probed capacity — cpus={}, mem={} MB, sockets={}, max_concurrency={}",
        capacity.cpus,
        capacity.total_memory_bytes / (1024 * 1024),
        capacity.socket_limit,
        capacity.max_concurrency,
    );

    let reg: RegisterResponse = client
        .post(format!("{hatchery_url}/register"))
        .json(&DroneRegistration { name, capacity })
        .send()?
        .json()?;
    let drone_id = reg.drone_id;
    eprintln!("Drone: registered as {drone_id}");

    loop {
        let resp: WorkResponse = client
            .get(format!("{hatchery_url}/work/{drone_id}"))
            .send()?
            .json()?;

        match resp {
            WorkResponse::Idle { retry_after } => std::thread::sleep(retry_after),
            WorkResponse::Shutdown => {
                eprintln!("Drone {drone_id}: shutdown signal, exiting");
                return Ok(());
            }
            WorkResponse::Run(order) => {
                run_order(&client, hatchery_url, &drone_id, *order)?;
                if once {
                    return Ok(());
                }
            }
        }
    }
}

/// Executes one work order: runs the load on a worker thread while sampling
/// per-endpoint progress once a second and streaming it to the Hatchery, then
/// joins and submits the final per-endpoint results.
fn run_order(
    client: &reqwest::blocking::Client,
    hatchery_url: &str,
    drone_id: &str,
    order: WorkOrder,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    eprintln!(
        "Drone {drone_id}: running {} (concurrency={}, threads={})",
        order.run_id, order.concurrency, order.threads
    );

    let progress = crate::progress::ProgressMap::new();
    let run_id = order.run_id.clone();
    let started = std::time::Instant::now();

    let worker_progress = progress.clone();
    let worker = std::thread::spawn(move || {
        crate::runner::run_scenario_with_progress(
            &order.url,
            order.har_content.as_deref(),
            order.token.as_deref(),
            order.concurrency,
            order.threads,
            order.duration,
            order.timeout,
            worker_progress,
        )
    });

    // Stream telemetry until the load finishes. Posts are best-effort: a
    // dropped progress update must never abort the run.
    while !worker.is_finished() {
        std::thread::sleep(Duration::from_secs(1));
        let report = build_report(
            &progress,
            &run_id,
            drone_id,
            started.elapsed().as_secs_f64(),
        );
        let _ = client
            .post(format!("{hatchery_url}/progress/{drone_id}"))
            .json(&report)
            .send();
    }

    let per_endpoint = worker.join().map_err(|_| "load worker thread panicked")??;

    client
        .post(format!("{hatchery_url}/result/{drone_id}"))
        .json(&DroneResult {
            run_id: run_id.clone(),
            drone_id: drone_id.to_string(),
            per_endpoint,
        })
        .send()?;

    eprintln!("Drone {drone_id}: submitted result for {run_id}");
    Ok(())
}

/// Snapshots the fleet totals and per-endpoint counters into a [`ProgressReport`].
fn build_report(
    progress: &crate::progress::ProgressMap,
    run_id: &str,
    drone_id: &str,
    elapsed_secs: f64,
) -> ProgressReport {
    let snap = progress.fleet();
    let endpoints = progress
        .snapshot_all()
        .into_iter()
        .map(|(label, s)| EndpointProgress {
            label,
            success: s.success,
            http_error: s.http_error,
            tcp_error: s.tcp_error,
            latency_sum_micros: s.latency_sum_micros,
            response_count: s.response_count,
        })
        .collect();

    ProgressReport {
        run_id: run_id.to_string(),
        drone_id: drone_id.to_string(),
        success: snap.success,
        http_error: snap.http_error,
        tcp_error: snap.tcp_error,
        elapsed_secs,
        endpoints,
    }
}
