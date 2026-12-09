//! Resident memory of a process: `/proc/<pid>/status` on Linux (current and peak), `ps` on
//! macOS (current only).

use serde::Serialize;

/// Resident memory, KiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Rss {
    pub rss_kib: u64,
    /// The process's peak so far (Linux `VmHWM`); `None` where the OS does not say.
    pub peak_kib: Option<u64>,
}

/// How [`rss`] reads memory on this OS, as recorded in results.
#[must_use]
pub fn method() -> &'static str {
    if cfg!(target_os = "linux") {
        "/proc/<pid>/status VmRSS, VmHWM"
    } else {
        "ps -o rss= -p <pid>"
    }
}

pub fn rss(pid: u32) -> anyhow::Result<Rss> {
    if cfg!(target_os = "linux") {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        parse_status(&status).ok_or_else(|| anyhow::anyhow!("no VmRSS for {pid}"))
    } else {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()?;
        let kib = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>()?;
        Ok(Rss {
            rss_kib: kib,
            peak_kib: None,
        })
    }
}

fn field(status: &str, name: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(name))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

fn parse_status(status: &str) -> Option<Rss> {
    Some(Rss {
        rss_kib: field(status, "VmRSS:")?,
        peak_kib: field(status, "VmHWM:"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_status() {
        let s = "Name:\tsandcrab-agent\nVmHWM:\t   12345 kB\nVmRSS:\t    9876 kB\n";
        assert_eq!(
            parse_status(s),
            Some(Rss {
                rss_kib: 9876,
                peak_kib: Some(12345)
            })
        );
        assert_eq!(parse_status("Name: x\n"), None);
    }

    #[test]
    fn reads_this_process() {
        let r = rss(std::process::id()).unwrap();
        assert!(r.rss_kib > 0);
    }
}
