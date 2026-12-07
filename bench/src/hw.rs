//! Best-effort description of the machine a benchmark ran on, recorded with every result.
//!
//! Numbers without this are not comparable: hyperthreads do not scale like cores, laptops
//! throttle, and a compact GraphBLAS build is not a full one.

use std::process::Command;

pub(crate) struct Hardware {
    pub os: String,
    pub cpu_model: String,
    pub logical_cpus: String,
    pub physical_cores: String,
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

pub(crate) fn detect() -> Hardware {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get().to_string())
        .unwrap_or_else(|_| "unknown".into());
    let (cpu_model, physical) = match std::env::consts::OS {
        "macos" => (
            run("sysctl", &["-n", "machdep.cpu.brand_string"]),
            run("sysctl", &["-n", "hw.physicalcpu"]),
        ),
        "linux" => {
            let model = std::fs::read_to_string("/proc/cpuinfo").ok().and_then(|t| {
                t.lines()
                    .find(|l| l.starts_with("model name"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_string())
            });
            let physical = run("lscpu", &["-p=CORE,SOCKET"]).map(|t| {
                let cores: std::collections::BTreeSet<&str> =
                    t.lines().filter(|l| !l.starts_with('#')).collect();
                cores.len().to_string()
            });
            (model, physical)
        }
        _ => (None, None),
    };
    Hardware {
        os: std::env::consts::OS.to_string(),
        cpu_model: cpu_model.unwrap_or_else(|| "unknown".into()),
        logical_cpus: logical,
        physical_cores: physical.unwrap_or_else(|| "unknown".into()),
    }
}
