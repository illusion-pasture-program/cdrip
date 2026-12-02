//! Disc-health monitor: notices when a rip is going badly *while it happens*, and either
//! stops with an explanation (so the caller — a person or an agent — gets control back),
//! changes strategy and says so, or carries on, per `--on-trouble`.
//!
//! Signals come from the sequential passes only (pass 1 / pass 2), over a rolling window of
//! the most recent sectors. Targeted re-reads of known-bad sectors are excluded: a high error
//! rate there is expected and is handled by the retry loop's own no-progress cut-off.

use serde::Serialize;
use std::collections::VecDeque;

/// Sectors in the rolling window (600 ≈ 8 s of audio).
pub const WINDOW: usize = 600;
/// Minimum sectors observed before any judgement (≈ 4 s of audio).
pub const MIN_SAMPLE: usize = 300;
/// C2-flagged fraction above which C2 is no longer a useful per-sector signal.
pub const C2_FLOOD: f64 = 0.25;
/// Unreadable fraction that means the drive is failing on this disc region.
pub const READ_ERRORS: f64 = 0.02;
/// Read speed (multiples of 1x = 75 sectors/s) below which the drive is struggling.
pub const SLOW_X: f64 = 1.0;
/// Fraction of a track's sectors that disagree between passes / carry errors.
pub const MASS_SUSPECTS: f64 = 0.05;
/// Retry rounds in a row with no newly settled sector before giving up on retries.
pub const NO_PROGRESS_ROUNDS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    /// Stop and report (exit code 3); finished tracks are kept.
    Stop,
    /// Change strategy (C2 off / slower reads), announce it, keep going; stop if it recurs.
    Adapt,
    /// Announce and keep going with the current strategy.
    Continue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    C2Flood,
    ReadErrors,
    Slow,
    MassSuspects,
    /// Re-read rounds stopped settling sectors.
    RetriesStalled,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::C2Flood => "c2_flood",
            Kind::ReadErrors => "read_errors",
            Kind::Slow => "slow_reads",
            Kind::MassSuspects => "mass_suspects",
            Kind::RetriesStalled => "retries_stalled",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Alert {
    pub track: u8,
    pub kind: Kind,
    pub message: String,
    /// What cdrip did about it: "stopped", "disabled C2 and restarted track", ...
    pub action: String,
}

/// A trip: the condition, plus the evidence that triggered it.
#[derive(Debug, Clone, Serialize)]
pub struct Trip {
    pub kind: Kind,
    pub sectors_observed: usize,
    pub c2_sectors: usize,
    pub error_sectors: usize,
    pub speed_x: f64,
    pub message: String,
}

/// What the engine must do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Proceed,
    /// Restart the current track with C2 pointers disabled.
    RestartWithoutC2,
    /// Slow the drive down (already applied by the caller's speed setting) and carry on.
    SlowDown,
    Stop,
}

#[derive(Debug, Clone, Copy)]
struct Obs {
    c2: bool,
    err: bool,
}

pub struct Health {
    pub policy: Policy,
    pub c2_enabled: bool,
    pub slowed: bool,
    window: VecDeque<Obs>,
    window_secs: VecDeque<(usize, f64)>, // (sectors, seconds) per chunk, aligned with window
    pub alerts: Vec<Alert>,
    tripped_once: Vec<Kind>,
}

impl Health {
    pub fn new(policy: Policy, c2_enabled: bool) -> Self {
        Health {
            policy,
            c2_enabled,
            slowed: false,
            window: VecDeque::new(),
            window_secs: VecDeque::new(),
            alerts: vec![],
            tripped_once: vec![],
        }
    }

    /// Forget the window (after a strategy change or a seek to a new region).
    pub fn reset_window(&mut self) {
        self.window.clear();
        self.window_secs.clear();
    }

    /// Record one chunk of a sequential pass. `c2`/`err` are per-sector flags.
    pub fn observe(&mut self, c2: &[bool], err: &[bool], secs: f64) {
        for (a, b) in c2.iter().zip(err) {
            self.window.push_back(Obs { c2: *a, err: *b });
        }
        self.window_secs.push_back((c2.len(), secs));
        while self.window.len() > WINDOW {
            self.window.pop_front();
        }
        let mut total: usize = self.window_secs.iter().map(|x| x.0).sum();
        while total > WINDOW && self.window_secs.len() > 1 {
            total -= self.window_secs.pop_front().unwrap().0;
        }
    }

    /// Evaluate the window; Some(trip) when a threshold is crossed.
    pub fn check(&self) -> Option<Trip> {
        let n = self.window.len();
        if n < MIN_SAMPLE {
            return None;
        }
        let c2 = self.window.iter().filter(|o| o.c2).count();
        let err = self.window.iter().filter(|o| o.err).count();
        let (s, t) = self.window_secs.iter().fold((0usize, 0f64), |a, x| (a.0 + x.0, a.1 + x.1));
        let speed_x = if t > 0.0 { s as f64 / 75.0 / t } else { f64::INFINITY };
        let pct = |x: usize| 100.0 * x as f64 / n as f64;
        let trip = |kind, message| Some(Trip { kind, sectors_observed: n, c2_sectors: c2, error_sectors: err, speed_x, message });
        if err as f64 > READ_ERRORS * n as f64 {
            return trip(
                Kind::ReadErrors,
                format!("{err} of the last {n} sectors ({:.1}%) could not be read at all", pct(err)),
            );
        }
        if self.c2_enabled && c2 as f64 > C2_FLOOD * n as f64 {
            return trip(
                Kind::C2Flood,
                format!(
                    "{c2} of the last {n} sectors ({:.0}%) were flagged with C2 errors — far too many for \
                     C2 to mark the genuinely bad spots (dirty/scratched disc, or the drive's C2 reporting \
                     misbehaves on this disc)",
                    pct(c2)
                ),
            );
        }
        if speed_x < SLOW_X {
            return trip(
                Kind::Slow,
                format!("the drive is reading at {speed_x:.2}x — slower than real time; it is struggling to read this disc"),
            );
        }
        None
    }

    /// Check a finished pass-1/pass-2 comparison: too many suspect sectors means the retry
    /// loop would grind for a very long time.
    pub fn check_suspects(&self, suspects: usize, sectors: usize) -> Option<Trip> {
        if sectors > 0 && suspects as f64 > MASS_SUSPECTS * sectors as f64 {
            Some(Trip {
                kind: Kind::MassSuspects,
                sectors_observed: sectors,
                c2_sectors: 0,
                error_sectors: suspects,
                speed_x: 0.0,
                message: format!(
                    "{suspects} of {sectors} sectors ({:.0}%) disagree between reads or are flagged — \
                     re-reading them all would take a very long time",
                    100.0 * suspects as f64 / sectors as f64
                ),
            })
        } else {
            None
        }
    }

    /// Decide what to do about a trip under the policy, and record the alert.
    pub fn decide(&mut self, track: u8, trip: &Trip) -> Decision {
        let recurring = self.tripped_once.contains(&trip.kind);
        self.tripped_once.push(trip.kind);
        let (decision, action) = match self.policy {
            Policy::Stop => (Decision::Stop, "stopped".to_string()),
            Policy::Continue => {
                if recurring {
                    (Decision::Proceed, "continuing (already reported)".to_string())
                } else {
                    (Decision::Proceed, "continuing with the current strategy (--on-trouble continue)".to_string())
                }
            }
            Policy::Adapt => match trip.kind {
                Kind::C2Flood if self.c2_enabled => {
                    self.c2_enabled = false;
                    (
                        Decision::RestartWithoutC2,
                        "turned C2 off for the rest of the disc and restarted this track; sectors are now \
                         verified only by repeated identical reads"
                            .to_string(),
                    )
                }
                Kind::MassSuspects | Kind::RetriesStalled if self.c2_enabled => {
                    self.c2_enabled = false;
                    (Decision::RestartWithoutC2, "turned C2 off for the rest of the disc and restarted this track".to_string())
                }
                Kind::ReadErrors | Kind::Slow | Kind::MassSuspects | Kind::RetriesStalled if !self.slowed => {
                    self.slowed = true;
                    (
                        Decision::SlowDown,
                        "dropped the drive to 4x for the rest of the disc and restarted this track".to_string(),
                    )
                }
                _ => (Decision::Stop, "stopped — already adapted once and the problem persists".to_string()),
            },
        };
        let duplicate = self.policy == Policy::Continue && recurring;
        if !duplicate {
            self.alerts.push(Alert { track, kind: trip.kind, message: trip.message.clone(), action: action.clone() });
            eprintln!("ALERT [track {track:02}, {}]: {} → {action}", trip.kind.label(), trip.message);
        }
        self.reset_window();
        decision
    }
}

/// Error returned when the policy says stop. `main` turns it into a partial report and
/// exit code 3.
#[derive(Debug, Clone, Serialize)]
pub struct Trouble {
    pub track: u8,
    pub trip: Trip,
    pub suggestions: Vec<String>,
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stopped on track {}: {}", self.track, self.trip.message)
    }
}
impl std::error::Error for Trouble {}

pub fn suggestions(kind: Kind, c2_enabled: bool) -> Vec<String> {
    let mut s = vec!["Clean the disc (soft cloth, wipe from the centre outwards) and run the same command \
                      again with --tracks for the tracks not yet ripped."
        .to_string()];
    if c2_enabled && matches!(kind, Kind::C2Flood | Kind::MassSuspects | Kind::RetriesStalled) {
        s.push("Or re-run with --no-c2: if the drive's C2 reports are false alarms on this disc, the \
                two-pass comparison alone still catches read errors."
            .to_string());
    }
    if matches!(kind, Kind::ReadErrors | Kind::Slow | Kind::MassSuspects | Kind::RetriesStalled) {
        s.push("Or re-run with --speed 4: slower reads often recover marginal sectors.".to_string());
    }
    s.push("Or re-run with --on-trouble adapt to let cdrip change strategy by itself (it announces every \
            change and still stops if the problem persists)."
        .to_string());
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(h: &mut Health, n: usize, c2_every: usize, err_every: usize, secs_per_26: f64) {
        let mut i = 0;
        while i < n {
            let k = 26.min(n - i);
            let c2: Vec<bool> = (i..i + k).map(|j| c2_every > 0 && j % c2_every == 0).collect();
            let err: Vec<bool> = (i..i + k).map(|j| err_every > 0 && j % err_every == 0).collect();
            h.observe(&c2, &err, secs_per_26 * k as f64 / 26.0);
            i += k;
        }
    }

    #[test]
    fn clean_disc_never_trips() {
        let mut h = Health::new(Policy::Stop, true);
        feed(&mut h, 5000, 0, 0, 0.03); // ~11x
        assert!(h.check().is_none());
    }

    #[test]
    fn no_judgement_before_min_sample() {
        let mut h = Health::new(Policy::Stop, true);
        feed(&mut h, MIN_SAMPLE - 1, 1, 0, 0.03); // every sector C2-flagged, but too few
        assert!(h.check().is_none());
    }

    #[test]
    fn c2_flood_trips_and_adapt_disables_c2_once() {
        // A real disc seen with C2 on: ~99.9% of sectors flagged.
        let mut h = Health::new(Policy::Adapt, true);
        feed(&mut h, 600, 1, 0, 0.03);
        let t = h.check().expect("should trip");
        assert_eq!(t.kind, Kind::C2Flood);
        assert_eq!(h.decide(1, &t), Decision::RestartWithoutC2);
        assert!(!h.c2_enabled);
        // With C2 off, C2 flags can't trip again.
        feed(&mut h, 600, 1, 0, 0.03);
        assert!(h.check().is_none());
    }

    #[test]
    fn stop_policy_stops() {
        let mut h = Health::new(Policy::Stop, true);
        feed(&mut h, 600, 2, 0, 0.03);
        let t = h.check().unwrap();
        assert_eq!(h.decide(3, &t), Decision::Stop);
        assert_eq!(h.alerts.len(), 1);
        assert_eq!(h.alerts[0].action, "stopped");
    }

    #[test]
    fn read_errors_slow_down_then_stop_if_persisting() {
        let mut h = Health::new(Policy::Adapt, false);
        feed(&mut h, 600, 0, 20, 0.03); // 5% unreadable
        let t = h.check().unwrap();
        assert_eq!(t.kind, Kind::ReadErrors);
        assert_eq!(h.decide(2, &t), Decision::SlowDown);
        feed(&mut h, 600, 0, 20, 0.03);
        let t = h.check().unwrap();
        assert_eq!(h.decide(2, &t), Decision::Stop);
    }

    #[test]
    fn slow_reads_trip() {
        // Track 1 of the bad rip: 75 s of audio took 140 s → ~0.5x.
        let mut h = Health::new(Policy::Stop, false);
        feed(&mut h, 600, 0, 0, 26.0 / 75.0 * 2.0);
        assert_eq!(h.check().unwrap().kind, Kind::Slow);
    }

    #[test]
    fn mass_suspects() {
        let h = Health::new(Policy::Stop, true);
        assert!(h.check_suspects(10, 1000).is_none());
        assert_eq!(h.check_suspects(100, 1000).unwrap().kind, Kind::MassSuspects);
    }
}
