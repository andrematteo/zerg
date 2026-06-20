//! The Hatchery: the coordinator. It tracks the Drone fleet, validates a start
//! request against the fleet's advertised capacity (rejecting with
//! "Spawn more Overlords." when too small), splits the load proportionally,
//! hands work orders to Drones as they poll, and consolidates their results.
//!
//! Pull model: Drones only ever call the Hatchery, never the reverse.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path, State},
    routing::{get, post},
    Json, Router,
};
use tokio::sync::Mutex;

use crate::protocol::*;
use crate::BenchmarkResult;

#[derive(Clone)]
struct Drone {
    info: DroneInfo,
    /// Work order staged on start, handed out on the drone's next poll.
    pending: Option<WorkOrder>,
    result: Option<DroneResult>,
    /// Per-second progress snapshots for the current run, used to build the
    /// timelines at consolidation.
    progress_history: Vec<ProgressReport>,
}

struct Inner {
    drones: BTreeMap<String, Drone>,
    next_seq: usize,
    phase: RunPhase,
    current_params: Option<RunParams>,
    consolidated: Option<ConsolidatedReport>,
}

#[derive(Clone)]
pub struct Hatchery {
    inner: Arc<Mutex<Inner>>,
}

impl Hatchery {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                drones: BTreeMap::new(),
                next_seq: 1,
                phase: RunPhase::Assembling,
                current_params: None,
                consolidated: None,
            })),
        }
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/register", post(register))
            .route("/work/:drone_id", get(work))
            .route("/progress/:drone_id", post(submit_progress))
            .route("/result/:drone_id", post(submit_result))
            .route("/start", post(start))
            .route("/status", get(status))
            .with_state(self)
    }

    /// The consolidated report, available once a run has completed.
    pub async fn consolidated(&self) -> Option<ConsolidatedReport> {
        self.inner.lock().await.consolidated.clone()
    }
}

impl Default for Hatchery {
    fn default() -> Self {
        Self::new()
    }
}

async fn register(
    State(h): State<Hatchery>,
    Json(reg): Json<DroneRegistration>,
) -> Json<RegisterResponse> {
    let mut inner = h.inner.lock().await;
    let seq = inner.next_seq;
    inner.next_seq += 1;

    let drone_id = reg
        .name
        .clone()
        .unwrap_or_else(|| format!("drone-{seq:02}"));

    inner.drones.insert(
        drone_id.clone(),
        Drone {
            info: DroneInfo {
                drone_id: drone_id.clone(),
                capacity: reg.capacity,
                state: DroneState::Registered,
                progress: None,
            },
            pending: None,
            result: None,
            progress_history: Vec::new(),
        },
    );

    eprintln!(
        "Hatchery: {drone_id} registered (fleet capacity now {})",
        fleet_capacity(&inner)
    );
    Json(RegisterResponse { drone_id })
}

async fn work(State(h): State<Hatchery>, Path(drone_id): Path<String>) -> Json<WorkResponse> {
    let mut inner = h.inner.lock().await;

    if let Some(drone) = inner.drones.get_mut(&drone_id) {
        if let Some(order) = drone.pending.take() {
            drone.info.state = DroneState::Running;
            return Json(WorkResponse::Run(Box::new(order)));
        }
    }

    Json(WorkResponse::Idle {
        retry_after: Duration::from_millis(500),
    })
}

async fn submit_progress(
    State(h): State<Hatchery>,
    Path(drone_id): Path<String>,
    Json(report): Json<ProgressReport>,
) -> Json<()> {
    let mut inner = h.inner.lock().await;
    if let Some(drone) = inner.drones.get_mut(&drone_id) {
        drone.info.progress = Some(report.clone());
        drone.progress_history.push(report);
    }
    Json(())
}

async fn submit_result(
    State(h): State<Hatchery>,
    Path(drone_id): Path<String>,
    Json(result): Json<DroneResult>,
) -> Json<()> {
    let mut inner = h.inner.lock().await;

    if let Some(drone) = inner.drones.get_mut(&drone_id) {
        drone.info.state = DroneState::Reported;
        drone.result = Some(result);
        eprintln!("Hatchery: {drone_id} reported");
    }

    maybe_consolidate(&mut inner);
    Json(())
}

async fn start(State(h): State<Hatchery>, Json(req): Json<StartRequest>) -> Json<StartResponse> {
    let mut inner = h.inner.lock().await;

    if inner.drones.is_empty() {
        return Json(StartResponse::Rejected {
            message: INSUFFICIENT_CAPACITY.to_string(),
        });
    }

    // The requested concurrency must fit within the fleet's socket-based ceiling.
    let capacity = fleet_capacity(&inner);
    if req.concurrency > capacity {
        eprintln!(
            "Hatchery: start rejected — requested {} > fleet capacity {}",
            req.concurrency, capacity
        );
        return Json(StartResponse::Rejected {
            message: INSUFFICIENT_CAPACITY.to_string(),
        });
    }

    let assignments = split_load(&inner, &req);
    let run_id = format!("run-{}", inner.next_seq);
    inner.next_seq += 1;

    for assignment in &assignments {
        if let Some(drone) = inner.drones.get_mut(&assignment.drone_id) {
            drone.result = None;
            drone.info.progress = None;
            drone.progress_history.clear();
            drone.pending = Some(WorkOrder {
                run_id: run_id.clone(),
                url: req.url.clone(),
                duration: req.duration,
                timeout: req.timeout,
                token: req.token.clone(),
                har_content: req.har_content.clone(),
                concurrency: assignment.concurrency,
                threads: assignment.threads,
            });
        }
    }

    inner.phase = RunPhase::Running {
        run_id: run_id.clone(),
    };
    inner.current_params = Some(RunParams {
        url: req.url.clone(),
        concurrency: req.concurrency,
        threads: req.threads,
        duration_secs: req.duration.as_secs_f64(),
        timeout_secs: req.timeout.as_secs_f64(),
        drones: assignments.len(),
    });
    inner.consolidated = None;

    eprintln!(
        "Hatchery: {run_id} started across {} drone(s)",
        assignments.len()
    );
    Json(StartResponse::Accepted { assignments })
}

async fn status(State(h): State<Hatchery>) -> Json<HatcheryStatus> {
    let inner = h.inner.lock().await;
    Json(HatcheryStatus {
        drones: inner.drones.values().map(|d| d.info.clone()).collect(),
        fleet_capacity: fleet_capacity(&inner),
        phase: inner.phase.clone(),
    })
}

fn fleet_capacity(inner: &Inner) -> usize {
    inner
        .drones
        .values()
        .map(|d| d.info.capacity.max_concurrency)
        .sum()
}

/// Splits the requested concurrency/threads across drones in proportion to each
/// drone's advertised `max_concurrency`. Any rounding remainder goes to the
/// highest-capacity drones so the slices sum exactly to the request, and every
/// participating drone gets at least one connection.
fn split_load(inner: &Inner, req: &StartRequest) -> Vec<Assignment> {
    let drones: Vec<&Drone> = inner.drones.values().collect();
    let total_cap = drones
        .iter()
        .map(|d| d.info.capacity.max_concurrency)
        .sum::<usize>()
        .max(1);

    let mut assignments: Vec<Assignment> = drones
        .iter()
        .map(|d| {
            let weight = d.info.capacity.max_concurrency as f64 / total_cap as f64;
            Assignment {
                drone_id: d.info.drone_id.clone(),
                concurrency: (req.concurrency as f64 * weight).floor() as usize,
                threads: ((req.threads as f64 * weight).floor() as usize).max(1),
            }
        })
        .collect();

    let assigned: usize = assignments.iter().map(|a| a.concurrency).sum();
    let mut remainder = req.concurrency.saturating_sub(assigned);
    if remainder > 0 {
        let mut order: Vec<usize> = (0..assignments.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(assignments[i].concurrency));
        let mut idx = 0;
        while remainder > 0 && !order.is_empty() {
            assignments[order[idx % order.len()]].concurrency += 1;
            remainder -= 1;
            idx += 1;
        }
    }

    for a in &mut assignments {
        a.concurrency = a.concurrency.max(1);
    }

    assignments
}

/// Once every drone that received work has reported, sums the per-endpoint
/// results, builds the timelines, archives the run to `runs/`, and flips the
/// phase to `Complete`. A no-op until then.
fn maybe_consolidate(inner: &mut Inner) {
    let run_id = match &inner.phase {
        RunPhase::Running { run_id } => run_id.clone(),
        _ => return,
    };

    let participating: Vec<&Drone> = inner
        .drones
        .values()
        .filter(|d| d.result.is_some())
        .collect();

    let expected = inner
        .drones
        .values()
        .filter(|d| matches!(d.info.state, DroneState::Running | DroneState::Reported))
        .count();

    if participating.is_empty() || participating.len() < expected {
        return;
    }

    let mut per_endpoint: BTreeMap<String, BenchmarkResult> = BTreeMap::new();
    for drone in &participating {
        if let Some(result) = &drone.result {
            for (label, partial) in &result.per_endpoint {
                *per_endpoint.entry(label.clone()).or_default() += partial.clone();
            }
        }
    }

    eprintln!(
        "Hatchery: {run_id} complete — consolidated {} endpoint(s)",
        per_endpoint.len()
    );

    let timeline = build_fleet_timeline(&participating);
    let endpoint_timeline = build_endpoint_timeline(&participating);

    let results: Vec<(String, BenchmarkResult)> = per_endpoint
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    match crate::table::archive_report(
        "runs",
        &run_id,
        &results,
        inner.current_params.as_ref(),
        &timeline,
        &endpoint_timeline,
    ) {
        Ok(path) => eprintln!("Hatchery: archived metrics to {}", path.display()),
        Err(e) => eprintln!("Hatchery: failed to archive metrics: {e}"),
    }

    inner.consolidated = Some(ConsolidatedReport {
        run_id: run_id.clone(),
        per_endpoint,
    });
    inner.phase = RunPhase::Complete { run_id };
}

/// The integer-second ticks present across all drones' progress histories.
fn timeline_ticks(drones: &[&Drone]) -> BTreeSet<u64> {
    let mut ticks = BTreeSet::new();
    for d in drones {
        for rep in &d.progress_history {
            ticks.insert(rep.elapsed_secs.round().max(0.0) as u64);
        }
    }
    ticks
}

/// The drone's latest progress report at or before tick `t` (seconds). Used for
/// carry-forward: a drone that didn't report exactly on a tick keeps its last
/// known cumulative values.
fn report_at(drone: &Drone, t: f64) -> Option<&ProgressReport> {
    drone
        .progress_history
        .iter()
        .filter(|r| r.elapsed_secs <= t + 0.5)
        .max_by(|a, b| a.elapsed_secs.partial_cmp(&b.elapsed_secs).unwrap())
}

/// Fleet-wide timeline: at each tick, the carry-forward sum of every drone's
/// cumulative success/http_error/tcp_error. Monotonic.
fn build_fleet_timeline(drones: &[&Drone]) -> Vec<TimelineSample> {
    timeline_ticks(drones)
        .into_iter()
        .map(|t| {
            let tf = t as f64;
            let (mut success, mut http_error, mut tcp_error) = (0u64, 0u64, 0u64);
            for d in drones {
                if let Some(r) = report_at(d, tf) {
                    success += r.success;
                    http_error += r.http_error;
                    tcp_error += r.tcp_error;
                }
            }
            TimelineSample {
                t_secs: tf,
                success,
                http_error,
                tcp_error,
            }
        })
        .collect()
}

/// Per-endpoint timelines: for each endpoint and tick, the carry-forward sum
/// across drones. `count`/`errors` are cumulative; `avg_ms` is the *interval*
/// average latency (Δlatency_sum / Δresponse_count) so it reflects the response
/// time during that second rather than the whole run.
fn build_endpoint_timeline(drones: &[&Drone]) -> BTreeMap<String, Vec<EndpointTimelineSample>> {
    let ticks = timeline_ticks(drones);

    let mut labels: BTreeSet<String> = BTreeSet::new();
    for d in drones {
        for rep in &d.progress_history {
            for ep in &rep.endpoints {
                labels.insert(ep.label.clone());
            }
        }
    }

    let mut out: BTreeMap<String, Vec<EndpointTimelineSample>> = BTreeMap::new();
    for label in &labels {
        let mut samples = Vec::with_capacity(ticks.len());
        let (mut prev_sum, mut prev_cnt) = (0u64, 0u64);

        for &t in &ticks {
            let tf = t as f64;
            let (mut success, mut http_error, mut tcp_error) = (0u64, 0u64, 0u64);
            let (mut lat_sum, mut resp_cnt) = (0u64, 0u64);
            for d in drones {
                if let Some(ep) =
                    report_at(d, tf).and_then(|r| r.endpoints.iter().find(|e| &e.label == label))
                {
                    success += ep.success;
                    http_error += ep.http_error;
                    tcp_error += ep.tcp_error;
                    lat_sum += ep.latency_sum_micros;
                    resp_cnt += ep.response_count;
                }
            }

            let d_sum = lat_sum.saturating_sub(prev_sum);
            let d_cnt = resp_cnt.saturating_sub(prev_cnt);
            let avg_ms = if d_cnt > 0 {
                (d_sum as f64 / d_cnt as f64) / 1000.0
            } else if resp_cnt > 0 {
                (lat_sum as f64 / resp_cnt as f64) / 1000.0
            } else {
                0.0
            };
            prev_sum = lat_sum;
            prev_cnt = resp_cnt;

            samples.push(EndpointTimelineSample {
                t_secs: tf,
                count: success + http_error + tcp_error,
                errors: http_error + tcp_error,
                avg_ms,
            });
        }
        out.insert(label.clone(), samples);
    }
    out
}
