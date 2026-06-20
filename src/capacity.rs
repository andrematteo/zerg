//! Probes the local machine to estimate how much load a Drone can sustain.
//!
//! The open file-descriptor limit (`ulimit -n`) is the hard ceiling on
//! simultaneous connections, so it determines `max_concurrency`. CPU count and
//! memory are reported for telemetry and proportional load splitting only.

use crate::protocol::DroneCapacity;

/// Fraction of the socket limit advertised as usable concurrency. The rest is
/// headroom for the runtime's non-connection descriptors (listeners, files,
/// stdio).
const SOCKET_SAFETY_FACTOR: f64 = 0.8;

/// Probes the system and builds a [`DroneCapacity`].
///
/// `operator_max` caps the advertised concurrency (CLI `--max-concurrency`),
/// letting an operator keep a Drone gentle on a shared machine regardless of
/// its raw limits.
pub fn probe(operator_max: Option<usize>) -> DroneCapacity {
    let socket_limit = socket_limit();
    let from_sockets = ((socket_limit as f64) * SOCKET_SAFETY_FACTOR) as usize;

    let max_concurrency = match operator_max {
        Some(cap) => from_sockets.min(cap),
        None => from_sockets,
    }
    .max(1);

    DroneCapacity {
        cpus: num_cpus::get(),
        total_memory_bytes: total_memory_bytes(),
        socket_limit,
        max_concurrency,
    }
}

/// Reads the `RLIMIT_NOFILE` soft limit (max open descriptors for the process),
/// falling back to a conservative value if the syscall fails.
#[cfg(unix)]
fn socket_limit() -> u64 {
    use std::mem::MaybeUninit;
    unsafe {
        let mut rlim = MaybeUninit::<libc::rlimit>::uninit();
        if libc::getrlimit(libc::RLIMIT_NOFILE, rlim.as_mut_ptr()) == 0 {
            return rlim.assume_init().rlim_cur;
        }
    }
    1024
}

/// Windows has no `ulimit -n` equivalent; advertise a conservative default that
/// operators can override with `--max-concurrency`.
#[cfg(not(unix))]
fn socket_limit() -> u64 {
    8192
}

/// Total physical memory in bytes (`sysinfo` reports bytes since 0.30).
fn total_memory_bytes() -> u64 {
    use sysinfo::System;
    let mut sys = System::new();
    sys.refresh_memory();
    sys.total_memory()
}
