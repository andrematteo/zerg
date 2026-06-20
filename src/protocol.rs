//! Wire protocol shared between the Hatchery (coordinator) and the Drones
//! (workers). All messages are JSON over HTTP. The Drone is a pure client: it
//! only ever *calls* the Hatchery (register, poll for work, submit result), so
//! nothing needs to reach the Drone — keeping it firewall/NAT friendly.
//!
//! REST endpoints exposed by the Hatchery:
//!   POST /register            body: DroneRegistration   -> RegisterResponse
//!   GET  /work/:drone_id                                 -> WorkResponse
//!   POST /progress/:drone_id  body: ProgressReport       -> 200 OK
//!   POST /result/:drone_id    body: DroneResult          -> 200 OK
//!   POST /start               body: StartRequest         -> StartResponse
//!   GET  /status                                         -> HatcheryStatus

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::BenchmarkResult;

/// Message shown when the registered fleet can't satisfy a start request.
pub const INSUFFICIENT_CAPACITY: &str = "Spawn more Overlords.";

/// Hardware/OS capacity a Drone reports when it registers. Used by the Hatchery
/// to validate a run and to split load proportionally.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DroneCapacity {
    /// Logical CPUs available to the Drone.
    pub cpus: usize,
    /// Total system memory in bytes (informational / telemetry).
    pub total_memory_bytes: u64,
    /// Open file-descriptor limit (`ulimit -n`). The hard ceiling on
    /// simultaneous connections, so it's the basis for the capacity check.
    pub socket_limit: u64,
    /// Usable concurrency this Drone advertises: derived from `socket_limit`
    /// minus a safety margin, optionally capped by an operator-set maximum.
    pub max_concurrency: usize,
}

/// Sent by a Drone to the Hatchery to join the fleet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DroneRegistration {
    /// Human-friendly name the Drone proposes (e.g. "drone-01"). The Hatchery
    /// keeps it if free, otherwise assigns a canonical `drone-NN`.
    pub name: Option<String>,
    pub capacity: DroneCapacity,
}

/// Hatchery's reply to a registration: the canonical id the Drone must use in
/// all subsequent calls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterResponse {
    pub drone_id: String,
}

/// One point of a per-endpoint timeline: cumulative count/errors plus the
/// *interval* average latency (ms) of the responses that completed in that
/// tick. Persisted in the archived report under `endpoint_timeline`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointTimelineSample {
    pub t_secs: f64,
    pub count: u64,
    pub errors: u64,
    pub avg_ms: f64,
}

/// One point of the fleet timeline: cumulative request counts at ~1s ticks,
/// summed across all drones. Persisted in the archived report as `timeline`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineSample {
    pub t_secs: f64,
    pub success: u64,
    pub http_error: u64,
    pub tcp_error: u64,
}

/// Parameters of a run, persisted alongside the metrics so a report is
/// self-describing — you can later see what load produced the numbers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunParams {
    pub url: String,
    pub concurrency: usize,
    pub threads: usize,
    pub duration_secs: f64,
    pub timeout_secs: f64,
    /// Number of drones that participated in the run.
    pub drones: usize,
}

/// The test definition the operator submits to the Hatchery via `/start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartRequest {
    pub url: String,
    pub duration: Duration,
    /// Total concurrency requested across the whole fleet (will be split).
    pub concurrency: usize,
    /// Total OS threads requested across the whole fleet (will be split).
    pub threads: usize,
    pub timeout: Duration,
    /// Optional bearer token injected as `Authorization` on every request.
    pub token: Option<String>,
    /// Raw HAR content, shipped inside the work order so Drones need no local
    /// file access. `None` runs the default `GET /` scenario.
    pub har_content: Option<String>,
}

/// Hatchery's reply to `/start`: either accepted (with how the load was split)
/// or rejected because the fleet is too small.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StartResponse {
    Accepted { assignments: Vec<Assignment> },
    Rejected { message: String },
}

/// The slice of the total load assigned to one Drone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assignment {
    pub drone_id: String,
    pub concurrency: usize,
    pub threads: usize,
}

/// A work order handed to a Drone when it polls `/work/{id}`: the test
/// definition plus this Drone's specific slice of the load.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkOrder {
    pub run_id: String,
    pub url: String,
    pub duration: Duration,
    pub timeout: Duration,
    pub token: Option<String>,
    pub har_content: Option<String>,
    /// This Drone's assigned concurrency/threads (already divided).
    pub concurrency: usize,
    pub threads: usize,
}

/// Response to a Drone polling for work.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WorkResponse {
    /// No work yet; keep polling after `retry_after`.
    Idle { retry_after: Duration },
    /// Run this work order now. Boxed because it is much larger than the other
    /// variants (it embeds the HAR content).
    Run(Box<WorkOrder>),
    /// The fleet is done / shutting down; the Drone may exit.
    Shutdown,
}

/// Result a Drone submits after finishing its work order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DroneResult {
    pub run_id: String,
    pub drone_id: String,
    /// Per-endpoint results (label -> result), mirroring the local report shape.
    pub per_endpoint: Vec<(String, BenchmarkResult)>,
}

/// Per-endpoint slice of a Drone's live progress, sampled each tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointProgress {
    pub label: String,
    pub success: u64,
    pub http_error: u64,
    pub tcp_error: u64,
    /// Cumulative response latency in microseconds (success + http_error).
    pub latency_sum_micros: u64,
    /// Cumulative count of latency-bearing responses.
    pub response_count: u64,
}

/// Live progress a Drone reports to the Hatchery during a run (~1 Hz). Carries
/// fleet totals (for the dashboard) plus a per-endpoint breakdown (for the
/// per-endpoint timeline). Percentiles are computed at the end, not here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressReport {
    pub run_id: String,
    pub drone_id: String,
    pub success: u64,
    pub http_error: u64,
    pub tcp_error: u64,
    /// Seconds elapsed on the Drone since its run started.
    pub elapsed_secs: f64,
    /// Per-endpoint cumulative counters at this tick. Defaulted for
    /// backward-compatible deserialization of reports without the breakdown.
    #[serde(default)]
    pub endpoints: Vec<EndpointProgress>,
}

impl ProgressReport {
    /// Responses received (success + HTTP error); excludes connection errors.
    pub fn total(&self) -> u64 {
        self.success + self.http_error
    }

    /// All failures (HTTP errors + connection errors/timeouts).
    pub fn errors(&self) -> u64 {
        self.http_error + self.tcp_error
    }
}

/// Snapshot of the Hatchery returned by `/status`, consumed by the Overlord.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HatcheryStatus {
    pub drones: Vec<DroneInfo>,
    /// Total advertised concurrency across the registered fleet.
    pub fleet_capacity: usize,
    pub phase: RunPhase,
}

/// Per-drone view within a [`HatcheryStatus`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DroneInfo {
    pub drone_id: String,
    pub capacity: DroneCapacity,
    pub state: DroneState,
    /// Most recent live progress reported during the current run (if any).
    pub progress: Option<ProgressReport>,
}

/// Lifecycle of a Drone within a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DroneState {
    /// Registered with the fleet, no work assigned yet.
    Registered,
    /// Currently executing a work order.
    Running,
    /// Finished and submitted its result.
    Reported,
}

/// Lifecycle of the Hatchery / current run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RunPhase {
    /// Waiting for drones and for the start command.
    Assembling,
    /// A run is in progress.
    Running { run_id: String },
    /// All drones reported; the consolidated result is available.
    Complete { run_id: String },
}

/// Consolidated, fleet-wide results (summed across all drones), keyed by
/// endpoint label.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsolidatedReport {
    pub run_id: String,
    pub per_endpoint: BTreeMap<String, BenchmarkResult>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_report_totals() {
        let r = ProgressReport {
            run_id: "run-1".to_string(),
            drone_id: "drone-01".to_string(),
            success: 5,
            http_error: 2,
            tcp_error: 1,
            elapsed_secs: 1.0,
            endpoints: vec![],
        };
        assert_eq!(r.total(), 7); // success + http_error
        assert_eq!(r.errors(), 3); // http_error + tcp_error
    }

    #[test]
    fn progress_report_endpoints_default_when_absent() {
        // Older reports without the per-endpoint breakdown still deserialize.
        let json = r#"{
            "run_id": "r", "drone_id": "d",
            "success": 1, "http_error": 0, "tcp_error": 0, "elapsed_secs": 2.0
        }"#;
        let r: ProgressReport = serde_json::from_str(json).unwrap();
        assert!(r.endpoints.is_empty());
        assert_eq!(r.total(), 1);
    }
}
