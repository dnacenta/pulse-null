//! Model calls a pulse makes that no `/chat` caller asked for: compaction
//! summaries, refusal fallbacks, archive extraction, and agent-CLI calls
//! made outside a conversation turn. Each is counted where it happens and
//! reported once, as `hidden_calls` on the next `/chat` response or stream
//! `done` of the same pulse.
//!
//! The counts live in memory only. A restart starts from zero, and whatever
//! was counted but not yet reported is lost with it.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// What one count is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HiddenKind {
    /// A compaction summary invoke, whether or not it succeeded.
    Compaction,
    /// A refusal-fallback invoke.
    Fallback,
    /// An archive extraction.
    ExtractionRuns,
    /// Tokens an archive extraction spent: measured, or estimated where the
    /// provider reported nothing.
    ExtractionTokens,
    /// An agent-CLI model call spawned outside a conversation turn.
    BackgroundCli,
}

/// One pulse's hidden-call counters since a response last took them.
#[derive(Debug, Default)]
pub struct HiddenCalls {
    compaction: AtomicU64,
    fallback: AtomicU64,
    extraction_runs: AtomicU64,
    extraction_tokens: AtomicU64,
    background_cli: AtomicU64,
}

/// The counts one response reports.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiddenCallCounts {
    pub compaction: u64,
    pub fallback: u64,
    pub extraction_runs: u64,
    pub extraction_tokens: u64,
    pub background_cli: u64,
    /// `compaction + fallback + extraction_runs + background_cli`. Tokens
    /// are not calls.
    pub total: u64,
}

impl HiddenCalls {
    /// Count `n` of `kind`.
    pub fn record(&self, kind: HiddenKind, n: u64) {
        self.counter(kind).fetch_add(n, Ordering::Relaxed);
    }

    /// Everything counted since the last take, leaving zero behind. Each
    /// counter is swapped on its own: a call counted while this runs is in
    /// this take or the next, never both and never neither.
    #[must_use]
    pub fn take(&self) -> HiddenCallCounts {
        let take = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
        let compaction = take(&self.compaction);
        let fallback = take(&self.fallback);
        let extraction_runs = take(&self.extraction_runs);
        let extraction_tokens = take(&self.extraction_tokens);
        let background_cli = take(&self.background_cli);
        HiddenCallCounts {
            compaction,
            fallback,
            extraction_runs,
            extraction_tokens,
            background_cli,
            total: compaction + fallback + extraction_runs + background_cli,
        }
    }

    fn counter(&self, kind: HiddenKind) -> &AtomicU64 {
        match kind {
            HiddenKind::Compaction => &self.compaction,
            HiddenKind::Fallback => &self.fallback,
            HiddenKind::ExtractionRuns => &self.extraction_runs,
            HiddenKind::ExtractionTokens => &self.extraction_tokens,
            HiddenKind::BackgroundCli => &self.background_cli,
        }
    }
}

tokio::task_local! {
    static TURN: ();
}

/// Run `f` as a conversation turn: an agent-CLI call it makes is the turn's
/// own, not a hidden one. Compaction and the refusal fallback run inside it
/// and are counted where they are made, so nothing is counted twice. Work
/// the turn spawns onto another task is outside it.
pub async fn in_turn<F: Future>(f: F) -> F::Output {
    TURN.scope((), f).await
}

/// Whether this task is inside [`in_turn`].
#[must_use]
pub fn inside_turn() -> bool {
    TURN.try_with(|_| ()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KINDS: [HiddenKind; 5] = [
        HiddenKind::Compaction,
        HiddenKind::Fallback,
        HiddenKind::ExtractionRuns,
        HiddenKind::ExtractionTokens,
        HiddenKind::BackgroundCli,
    ];

    #[test]
    fn nothing_recorded_takes_all_zero() {
        assert_eq!(HiddenCalls::default().take(), HiddenCallCounts::default());
    }

    #[test]
    fn a_take_reports_each_kind_and_a_total_of_calls() {
        let ledger = HiddenCalls::default();
        ledger.record(HiddenKind::Compaction, 1);
        ledger.record(HiddenKind::Fallback, 2);
        ledger.record(HiddenKind::ExtractionRuns, 3);
        ledger.record(HiddenKind::ExtractionTokens, 4_000);
        ledger.record(HiddenKind::BackgroundCli, 5);
        ledger.record(HiddenKind::Compaction, 1);

        assert_eq!(
            ledger.take(),
            HiddenCallCounts {
                compaction: 2,
                fallback: 2,
                extraction_runs: 3,
                extraction_tokens: 4_000,
                background_cli: 5,
                total: 12,
            }
        );
    }

    #[test]
    fn a_take_leaves_zero_behind() {
        let ledger = HiddenCalls::default();
        for kind in KINDS {
            ledger.record(kind, 7);
        }
        assert_eq!(ledger.take().total, 28);
        assert_eq!(ledger.take(), HiddenCallCounts::default());

        ledger.record(HiddenKind::BackgroundCli, 1);
        let next = ledger.take();
        assert_eq!((next.background_cli, next.total), (1, 1));
    }

    #[test]
    fn concurrent_takes_report_every_count_exactly_once() {
        const WRITERS: u64 = 4;
        const PER_WRITER: u64 = 5_000;
        let ledger = std::sync::Arc::new(HiddenCalls::default());
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let taker = {
            let ledger = std::sync::Arc::clone(&ledger);
            let done = std::sync::Arc::clone(&done);
            std::thread::spawn(move || {
                let mut seen = Vec::new();
                while !done.load(Ordering::SeqCst) {
                    seen.push(ledger.take());
                }
                seen
            })
        };
        let writers: Vec<_> = (0..WRITERS)
            .map(|_| {
                let ledger = std::sync::Arc::clone(&ledger);
                std::thread::spawn(move || {
                    for _ in 0..PER_WRITER {
                        for kind in KINDS {
                            ledger.record(kind, 1);
                        }
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        done.store(true, Ordering::SeqCst);
        let mut seen = taker.join().unwrap();
        seen.push(ledger.take());

        let sum = |field: fn(&HiddenCallCounts) -> u64| seen.iter().map(field).sum::<u64>();
        let each = WRITERS * PER_WRITER;
        assert_eq!(sum(|c| c.compaction), each);
        assert_eq!(sum(|c| c.fallback), each);
        assert_eq!(sum(|c| c.extraction_runs), each);
        assert_eq!(sum(|c| c.extraction_tokens), each);
        assert_eq!(sum(|c| c.background_cli), each);
        assert_eq!(sum(|c| c.total), 4 * each);
        assert!(seen
            .iter()
            .all(|c| c.total == c.compaction + c.fallback + c.extraction_runs + c.background_cli));
    }

    #[tokio::test]
    async fn only_the_turn_task_is_inside_the_turn() {
        assert!(!inside_turn());
        let (inside, spawned) = in_turn(async {
            let spawned = tokio::spawn(async { inside_turn() }).await.unwrap();
            (inside_turn(), spawned)
        })
        .await;
        assert!(inside);
        assert!(!spawned, "a task the turn spawns is not the turn");
        assert!(!inside_turn());
    }

    #[test]
    fn counts_serialise_with_every_field() {
        let counts = HiddenCallCounts {
            compaction: 1,
            total: 1,
            ..HiddenCallCounts::default()
        };
        assert_eq!(
            serde_json::to_value(counts).unwrap(),
            serde_json::json!({
                "compaction": 1,
                "fallback": 0,
                "extraction_runs": 0,
                "extraction_tokens": 0,
                "background_cli": 0,
                "total": 1,
            })
        );
    }
}
