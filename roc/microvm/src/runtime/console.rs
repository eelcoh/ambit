//! What the guest's serial console says, read as it streams: the exit report (punk ADR 0020,
//! amendment "guest exit status") and the "secrets loaded" line.

use crate::contract::SECRETS_LOADED;

/// Firecracker logs this when the guest shuts the VM down itself.
pub const SHUTDOWN_LOG: &str = "Unexpected exit reason on vcpu run: Shutdown";

#[derive(Default)]
pub struct Console {
    partial: Vec<u8>,
    reports: u32,
    last_report: Option<i64>,
    last_line_is_report: bool,
    /// The guest wrote at least one non-empty line.
    pub wrote: bool,
    /// The guest printed the "secrets loaded" line.
    pub secrets_loaded: bool,
}

/// Longest line kept whole; a longer one is cut (it can't be a report).
const MAX_LINE: usize = 4096;

impl Console {
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                let line = String::from_utf8_lossy(&self.partial)
                    .trim_end_matches('\r')
                    .to_owned();
                self.partial.clear();
                self.line(&line);
            } else if self.partial.len() < MAX_LINE {
                self.partial.push(b);
            }
        }
    }

    fn line(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        self.wrote = true;
        if line == SECRETS_LOADED {
            self.secrets_loaded = true;
        }
        let report = line
            .strip_prefix("exit status ")
            .filter(|n| {
                let digits = n.strip_prefix('-').unwrap_or(n);
                !digits.is_empty()
                    && digits.len() <= 10
                    && digits.bytes().all(|b| b.is_ascii_digit())
            })
            .and_then(|n| n.parse::<i64>().ok());
        self.last_line_is_report = report.is_some();
        if report.is_some() {
            self.reports += 1;
            self.last_report = report;
        }
    }

    /// Ends a last line without a newline.
    pub fn finish(&mut self) {
        if !self.partial.is_empty() {
            self.feed(b"\n");
        }
    }

    /// The guest's status when the report is valid: Firecracker saw the guest shut down, and
    /// the console holds exactly one report, as its last line. Otherwise none (fail closed).
    pub fn status(&self, firecracker_log: &str) -> Option<i64> {
        (firecracker_log.contains(SHUTDOWN_LOG) && self.reports == 1 && self.last_line_is_report)
            .then_some(self.last_report)
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn console(text: &str) -> Console {
        let mut c = Console::default();
        c.feed(text.as_bytes());
        c.finish();
        c
    }

    const FC: &str = "x [fc_vcpu 0] Unexpected exit reason on vcpu run: Shutdown\n";

    #[test]
    fn the_report_counts_only_when_valid() {
        assert_eq!(console("ready\r\nexit status 3\r\n").status(FC), Some(3));
        assert_eq!(console("exit status -1\n").status(FC), Some(-1));
        assert_eq!(console("exit status 0\n").status(""), None);
        assert_eq!(console("exit status 0\nexit status 1\n").status(FC), None);
        assert_eq!(console("exit status 0\nlate\n").status(FC), None);
        assert_eq!(console("INFO exit status 0\n").status(FC), None);
        assert_eq!(console("exit status 0").status(FC), Some(0));
        assert_eq!(console("exit status 99999999999\n").status(FC), None);
        assert!(!console("").wrote);
    }

    #[test]
    fn the_secrets_line_must_be_exact() {
        assert!(console("x\npunk-microvm: secrets loaded\r\n").secrets_loaded);
        assert!(!console("say punk-microvm: secrets loaded\n").secrets_loaded);
        // A line split over two reads still counts.
        let mut c = Console::default();
        c.feed(b"punk-microvm: sec");
        assert!(!c.secrets_loaded);
        c.feed(b"rets loaded\n");
        assert!(c.secrets_loaded);
    }

    #[test]
    fn an_overlong_line_is_cut_and_is_no_report() {
        let long = format!("exit status 0{}\n", "0".repeat(MAX_LINE * 2));
        assert_eq!(console(&long).status(FC), None);
    }
}
