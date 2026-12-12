//! Local clock vs venue clock (F2, 2026-12-11).
//!
//! The paper step judges book freshness, cancel timing and print eligibility with the local
//! wall clock. On 2026-12-10 the host booted with its clock 7200 s ahead; the first tick saw
//! every book as 2 hours old, regime `Halted`, and cancelled all 25 resting bids, while the
//! venue `Date` header in the same responses showed the venue 7200 s behind us.
//!
//! This module compares the two clocks on every tick, using only evidence the tick already
//! has: the uncached venue `Date` of each book response (`venue_served_at`), the local time
//! the body was read (`completed_at_ms`), and the venue book clock (`book_ts_ms`), which can
//! never be later than the venue's own now. When the clocks disagree by more than
//! [`MAX_CLOCK_SKEW_SECS`] the tick must not act: no fill, cancel, placement or merge is
//! derived from a clock that is wrong. Prints stay unseen and are matched on the next tick
//! whose clock agrees, so nothing is lost and nothing is invented.

use std::sync::atomic::{AtomicI64, Ordering};

/// Largest |local − venue| the paper step accepts. `Date` has 1 s resolution and the body
/// is read after the header is stamped, so a healthy host measures 0–2 s.
pub const MAX_CLOCK_SKEW_SECS: i64 = 10;
/// Uncached `Date` samples needed before a skew is trusted either way.
pub const MIN_DATE_SAMPLES: usize = 3;
/// How long a detected skew keeps the selection loop paused after the last bad tick.
pub const SUSPECT_HOLD_SECS: i64 = 120;

/// One book read: local read completion (ms), uncached venue `Date` (s), venue book clock (ms).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClockSample {
    pub local_completed_ms: i64,
    pub venue_served_at: Option<i64>,
    pub book_ts_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockVerdict {
    /// The clocks agree within [`MAX_CLOCK_SKEW_SECS`].
    Agrees,
    /// Too few uncached venue clocks to judge; nothing contradicts the local clock.
    NoEvidence,
    /// The local clock is ahead of the venue by this many seconds.
    LocalAhead(i64),
    /// The local clock is behind the venue by this many seconds.
    LocalBehind(i64),
}

impl ClockVerdict {
    /// The tick must not be applied.
    pub fn suspect(self) -> bool {
        matches!(
            self,
            ClockVerdict::LocalAhead(_) | ClockVerdict::LocalBehind(_)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClockCheck {
    pub verdict: ClockVerdict,
    /// Median local − venue `Date`, seconds (positive: local ahead). `None` without samples.
    pub skew_secs: Option<i64>,
    pub date_samples: usize,
    /// Books whose venue clock is later than our local read by more than the tolerance.
    pub books_from_the_future: usize,
}

/// Judges one tick's reads. Pure: no clock is read here.
pub fn assess(samples: &[ClockSample]) -> ClockCheck {
    let mut skews: Vec<i64> = samples
        .iter()
        .filter_map(|s| {
            s.venue_served_at
                .filter(|venue| *venue > 0)
                .map(|venue| s.local_completed_ms.div_euclid(1000) - venue)
        })
        .collect();
    skews.sort_unstable();
    let date_samples = skews.len();
    let skew_secs = (!skews.is_empty()).then(|| skews[skews.len() / 2]);
    // A venue book clock is stamped by the venue before it serves the book: one later than
    // our own read means our clock is behind, whatever `Date` says (or when it is missing).
    let future: Vec<i64> = samples
        .iter()
        .filter_map(|s| {
            s.book_ts_ms
                .filter(|ts| *ts > 0)
                .map(|ts| ts.div_euclid(1000) - s.local_completed_ms.div_euclid(1000))
        })
        .filter(|ahead| *ahead > MAX_CLOCK_SKEW_SECS)
        .collect();
    let books_from_the_future = future.len();
    let verdict = match skew_secs {
        Some(skew) if date_samples >= MIN_DATE_SAMPLES && skew > MAX_CLOCK_SKEW_SECS => {
            ClockVerdict::LocalAhead(skew)
        }
        Some(skew) if date_samples >= MIN_DATE_SAMPLES && skew < -MAX_CLOCK_SKEW_SECS => {
            ClockVerdict::LocalBehind(-skew)
        }
        _ if books_from_the_future >= MIN_DATE_SAMPLES => {
            let mut ahead = future;
            ahead.sort_unstable();
            ClockVerdict::LocalBehind(ahead[ahead.len() / 2])
        }
        Some(_) if date_samples >= MIN_DATE_SAMPLES => ClockVerdict::Agrees,
        _ => ClockVerdict::NoEvidence,
    };
    ClockCheck {
        verdict,
        skew_secs,
        date_samples,
        books_from_the_future,
    }
}

/// Local wall time (s) of the last tick whose clock was suspect; 0 = never.
static LAST_SUSPECT_AT: AtomicI64 = AtomicI64::new(0);
/// Last measured median skew (s), for the selection loop's log line.
static LAST_SKEW: AtomicI64 = AtomicI64::new(0);

/// Records a tick's verdict for the rest of the process (the selection loop reads it).
pub fn note(check: &ClockCheck, local_now: i64) {
    if let Some(skew) = check.skew_secs {
        LAST_SKEW.store(skew, Ordering::Relaxed);
    }
    if check.verdict.suspect() {
        LAST_SUSPECT_AT.store(local_now, Ordering::Relaxed);
    } else if check.verdict == ClockVerdict::Agrees {
        LAST_SUSPECT_AT.store(0, Ordering::Relaxed);
    }
}

/// Whether a skew was seen on a recent tick and not yet cleared by an agreeing tick.
/// Compared on the same (possibly wrong) local clock, so a step either way still expires.
pub fn recently_suspect(local_now: i64) -> Option<i64> {
    let at = LAST_SUSPECT_AT.load(Ordering::Relaxed);
    if at == 0 || (local_now - at).abs() > SUSPECT_HOLD_SECS {
        return None;
    }
    Some(LAST_SKEW.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_796_944_938;

    fn read(local_s: i64, venue_date: Option<i64>, book_s: Option<i64>) -> ClockSample {
        ClockSample {
            local_completed_ms: local_s * 1000 + 400,
            venue_served_at: venue_date,
            book_ts_ms: book_s.map(|s| s * 1000),
        }
    }

    #[test]
    fn a_healthy_host_agrees() {
        let samples: Vec<_> = (0..40)
            .map(|i| read(NOW, Some(NOW - (i % 2)), Some(NOW - 30)))
            .collect();
        let c = assess(&samples);
        assert_eq!(c.verdict, ClockVerdict::Agrees);
        assert!(c.skew_secs.unwrap().abs() <= 1);
        assert!(!c.verdict.suspect());
    }

    #[test]
    fn the_2026_12_10_boot_two_hours_ahead_is_caught() {
        // Recorded on the first tick after the reboot: local 1796952138, venue Date
        // 1796944938, venue book clock 1796944937.
        let samples: Vec<_> = (0..40)
            .map(|_| read(1_796_952_138, Some(1_796_944_938), Some(1_796_944_937)))
            .collect();
        let c = assess(&samples);
        assert_eq!(c.verdict, ClockVerdict::LocalAhead(7200));
        assert!(c.verdict.suspect());
    }

    #[test]
    fn a_clock_behind_is_caught_by_date() {
        let samples: Vec<_> = (0..5).map(|_| read(NOW - 300, Some(NOW), None)).collect();
        assert_eq!(assess(&samples).verdict, ClockVerdict::LocalBehind(300));
    }

    #[test]
    fn a_clock_behind_is_caught_by_future_books_even_without_date() {
        // Cached responses carry no usable Date; the venue book clocks are 5 minutes ahead.
        let samples: Vec<_> = (0..6).map(|_| read(NOW - 300, None, Some(NOW))).collect();
        let c = assess(&samples);
        assert_eq!(c.date_samples, 0);
        assert_eq!(c.verdict, ClockVerdict::LocalBehind(300));
    }

    #[test]
    fn a_forward_skew_without_any_venue_clock_cannot_be_judged() {
        // Old books are normal on quiet markets: they are not evidence of a forward skew.
        let samples: Vec<_> = (0..6)
            .map(|_| read(NOW + 7200, None, Some(NOW - 3600)))
            .collect();
        assert_eq!(assess(&samples).verdict, ClockVerdict::NoEvidence);
    }

    #[test]
    fn one_or_two_odd_dates_do_not_decide() {
        let samples = vec![
            read(NOW, Some(NOW - 500), None),
            read(NOW, Some(NOW - 500), None),
        ];
        assert_eq!(assess(&samples).verdict, ClockVerdict::NoEvidence);
        // A minority of odd values does not move the median.
        let mut many: Vec<_> = (0..9).map(|_| read(NOW, Some(NOW), None)).collect();
        many.push(read(NOW, Some(NOW - 500), None));
        assert_eq!(assess(&many).verdict, ClockVerdict::Agrees);
    }

    #[test]
    fn the_boundary_is_inclusive_of_the_tolerance() {
        let at: Vec<_> = (0..5)
            .map(|_| read(NOW, Some(NOW - MAX_CLOCK_SKEW_SECS), None))
            .collect();
        assert_eq!(assess(&at).verdict, ClockVerdict::Agrees);
        let over: Vec<_> = (0..5)
            .map(|_| read(NOW, Some(NOW - MAX_CLOCK_SKEW_SECS - 1), None))
            .collect();
        assert!(assess(&over).verdict.suspect());
    }

    #[test]
    fn no_samples_is_no_evidence() {
        let c = assess(&[]);
        assert_eq!(c.verdict, ClockVerdict::NoEvidence);
        assert_eq!(c.skew_secs, None);
    }
}
