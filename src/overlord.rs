//! The Overlord: a live telemetry dashboard. It polls the Hatchery's `/status`
//! once per interval and renders fleet + per-drone progress in the terminal —
//! totals, instantaneous req/s, and error counts. Percentiles are deliberately
//! omitted live (they are exact only in the final consolidated report).
//!
//! Pure reader: it issues only `GET /status`, so it can run from anywhere that
//! can reach the Hatchery, including a separate ops machine.

use std::collections::HashMap;
use std::time::Duration;

use crate::protocol::{HatcheryStatus, ProgressReport, RunPhase};

/// ANSI escape: clear screen and move the cursor home.
const CLEAR: &str = "\x1b[2J\x1b[H";

/// Polls the Hatchery and redraws the dashboard every `interval`, forever.
/// Transient errors (Hatchery not up yet, bad payload) are shown and retried.
pub fn run(
    hatchery_url: &str,
    interval: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;

    // drone_id -> (elapsed_secs, total) of the previous tick, for req/s deltas.
    let mut last: HashMap<String, (f64, u64)> = HashMap::new();

    loop {
        match client.get(format!("{hatchery_url}/status")).send() {
            Ok(resp) => match resp.json::<HatcheryStatus>() {
                Ok(status) => render(&status, &mut last),
                Err(e) => eprintln!("overlord: bad status payload: {e}"),
            },
            Err(e) => {
                print!("{CLEAR}");
                println!("Overlord: waiting for Hatchery at {hatchery_url} ... ({e})");
            }
        }
        std::thread::sleep(interval);
    }
}

/// Renders one frame: a per-drone table plus a fleet summary row.
fn render(status: &HatcheryStatus, last: &mut HashMap<String, (f64, u64)>) {
    print!("{CLEAR}");

    let phase = match &status.phase {
        RunPhase::Assembling => "ASSEMBLING (waiting for drones / start)".to_string(),
        RunPhase::Running { run_id } => format!("RUNNING  {run_id}"),
        RunPhase::Complete { run_id } => format!("COMPLETE {run_id}"),
    };

    println!("ZERG OVERLORD — fleet telemetry");
    println!("Phase: {phase}");
    println!(
        "Drones: {}   Fleet capacity: {}",
        status.drones.len(),
        status.fleet_capacity
    );
    println!();
    println!(
        "{:<14} {:<11} {:>10} {:>10} {:>9} {:>9} {:>9}",
        "DRONE", "STATE", "REQS", "REQ/S", "OK", "HTTP-ERR", "CONN-ERR"
    );
    println!("{}", "-".repeat(80));

    let mut fleet_total: u64 = 0;
    let mut fleet_ok: u64 = 0;
    let mut fleet_http: u64 = 0;
    let mut fleet_tcp: u64 = 0;
    let mut fleet_rps: f64 = 0.0;

    for drone in &status.drones {
        let state = match drone.state {
            crate::protocol::DroneState::Registered => "registered",
            crate::protocol::DroneState::Running => "running",
            crate::protocol::DroneState::Reported => "reported",
        };

        let (reqs, ok, http_err, tcp_err, rps) = match &drone.progress {
            Some(p) => {
                let rps = instantaneous_rps(last, &drone.drone_id, p);
                (p.total(), p.success, p.http_error, p.tcp_error, rps)
            }
            None => (0, 0, 0, 0, 0.0),
        };

        fleet_total += reqs;
        fleet_ok += ok;
        fleet_http += http_err;
        fleet_tcp += tcp_err;
        fleet_rps += rps;

        println!(
            "{:<14} {:<11} {:>10} {:>10.0} {:>9} {:>9} {:>9}",
            drone.drone_id, state, reqs, rps, ok, http_err, tcp_err
        );
    }

    println!("{}", "-".repeat(80));
    println!(
        "{:<14} {:<11} {:>10} {:>10.0} {:>9} {:>9} {:>9}",
        "FLEET", "", fleet_total, fleet_rps, fleet_ok, fleet_http, fleet_tcp
    );

    let errors = fleet_http + fleet_tcp;
    let error_rate = if fleet_total + fleet_tcp > 0 {
        (errors as f64 / (fleet_total + fleet_tcp) as f64) * 100.0
    } else {
        0.0
    };
    println!();
    println!("Total errors: {errors}  ({error_rate:.1}%)");

    if let RunPhase::Complete { .. } = status.phase {
        println!();
        println!(
            "Run complete. See the Hatchery terminal for the consolidated report (with percentiles)."
        );
    }
}

/// Instantaneous req/s for a drone from the delta since its last snapshot,
/// falling back to the running average (total / elapsed) when no prior tick is
/// known. Updates `last` with the current sample.
fn instantaneous_rps(
    last: &mut HashMap<String, (f64, u64)>,
    drone_id: &str,
    p: &ProgressReport,
) -> f64 {
    let now_elapsed = p.elapsed_secs;
    let now_total = p.total();

    let rps = match last.get(drone_id) {
        Some(&(prev_elapsed, prev_total)) => {
            let dt = now_elapsed - prev_elapsed;
            if dt > 0.0 {
                now_total.saturating_sub(prev_total) as f64 / dt
            } else {
                avg_rps(now_total, now_elapsed)
            }
        }
        None => avg_rps(now_total, now_elapsed),
    };

    last.insert(drone_id.to_string(), (now_elapsed, now_total));
    rps
}

/// Running-average req/s, guarding against division by zero.
fn avg_rps(total: u64, elapsed: f64) -> f64 {
    if elapsed > 0.0 {
        total as f64 / elapsed
    } else {
        0.0
    }
}
