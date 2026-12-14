//! Model calls a pulse makes that no `/chat` caller asked for: compaction
//! summaries, refusal fallbacks, archive extraction, agent-CLI calls made
//! outside a conversation turn, and the turns plugins run in-process. Each
//! is counted where it happens and reported once, as `hidden_calls` on the
//! next `/chat` response or stream `done` of the same pulse.
//!
//! The counts live in memory only. A restart starts from zero, and whatever
//! was counted but not yet reported is lost with it.

use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

/// What one count is of. An archive extraction has its own
/// [`HiddenCalls::record_extraction`], so its run and its tokens move
/// together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HiddenKind {
    /// A compaction summary invoke, whether or not it succeeded.
    Compaction,
    /// A refusal-fallback invoke.
    Fallback,
    /// An agent-CLI model call spawned outside a conversation turn.
    BackgroundCli,
    /// A turn a plugin ran in-process. Its reply goes to the plugin, which
    /// has nowhere to show `hidden_calls`, so its own model call is one.
    PluginTurns,
}

/// One pulse's hidden-call counts since a response last took them, behind
/// one lock: a take is a single snapshot.
#[derive(Debug, Default)]
pub struct HiddenCalls {
    counts: Mutex<HiddenCallCounts>,
}

/// The counts one response reports. A field missing on the wire reads as
/// zero.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HiddenCallCounts {
    pub compaction: u64,
    pub fallback: u64,
    pub extraction_runs: u64,
    pub extraction_tokens: u64,
    pub background_cli: u64,
    pub plugin_turns: u64,
    /// `compaction + fallback + extraction_runs + background_cli +
    /// plugin_turns`, set when the counts are taken. Tokens are not calls.
    pub total: u64,
}

impl HiddenCalls {
    /// Count `n` of `kind`.
    pub fn record(&self, kind: HiddenKind, n: u64) {
        let mut counts = self.lock();
        let counter = match kind {
            HiddenKind::Compaction => &mut counts.compaction,
            HiddenKind::Fallback => &mut counts.fallback,
            HiddenKind::BackgroundCli => &mut counts.background_cli,
            HiddenKind::PluginTurns => &mut counts.plugin_turns,
        };
        *counter = counter.saturating_add(n);
    }

    /// One archive extraction: a run when it may have called a model, and
    /// the tokens it spent, in one update so a take never splits them.
    pub fn record_extraction(&self, run: bool, tokens: u64) {
        let mut counts = self.lock();
        counts.extraction_runs = counts.extraction_runs.saturating_add(u64::from(run));
        counts.extraction_tokens = counts.extraction_tokens.saturating_add(tokens);
    }

    /// Everything counted since the last take, as one snapshot, leaving
    /// zero behind. A call counted while this runs is in this take or the
    /// next, never both and never neither.
    #[must_use]
    pub fn take(&self) -> HiddenCallCounts {
        let mut counts = std::mem::take(&mut *self.lock());
        counts.total = [
            counts.compaction,
            counts.fallback,
            counts.extraction_runs,
            counts.background_cli,
            counts.plugin_turns,
        ]
        .into_iter()
        .fold(0, u64::saturating_add);
        counts
    }

    fn lock(&self) -> MutexGuard<'_, HiddenCallCounts> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    const KINDS: [HiddenKind; 4] = [
        HiddenKind::Compaction,
        HiddenKind::Fallback,
        HiddenKind::BackgroundCli,
        HiddenKind::PluginTurns,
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
        ledger.record_extraction(true, 4_000);
        ledger.record_extraction(true, 0);
        ledger.record_extraction(false, 0);
        ledger.record(HiddenKind::BackgroundCli, 5);
        ledger.record(HiddenKind::PluginTurns, 6);
        ledger.record(HiddenKind::Compaction, 1);

        assert_eq!(
            ledger.take(),
            HiddenCallCounts {
                compaction: 2,
                fallback: 2,
                extraction_runs: 2,
                extraction_tokens: 4_000,
                background_cli: 5,
                plugin_turns: 6,
                total: 17,
            }
        );
    }

    #[test]
    fn a_take_leaves_zero_behind() {
        let ledger = HiddenCalls::default();
        for kind in KINDS {
            ledger.record(kind, 7);
        }
        ledger.record_extraction(true, 7);
        assert_eq!(
            ledger.take().total,
            4 * 7 + 1,
            "one run; tokens are not calls"
        );
        assert_eq!(ledger.take(), HiddenCallCounts::default());

        ledger.record(HiddenKind::BackgroundCli, 1);
        let next = ledger.take();
        assert_eq!((next.background_cli, next.total), (1, 1));
    }

    /// Writers record every kind while a taker takes: summed over all
    /// takes, each count appears exactly once.
    #[test]
    fn concurrent_takes_report_every_count_exactly_once() {
        const WRITERS: u64 = 4;
        const PER_WRITER: u64 = 5_000;
        let ledger = Arc::new(HiddenCalls::default());
        let seen = take_while_writing(&ledger, WRITERS, |ledger| {
            for _ in 0..PER_WRITER {
                for kind in KINDS {
                    ledger.record(kind, 1);
                }
                ledger.record_extraction(true, 1);
            }
        });

        let sum = |field: fn(&HiddenCallCounts) -> u64| seen.iter().map(field).sum::<u64>();
        let each = WRITERS * PER_WRITER;
        assert_eq!(sum(|c| c.compaction), each);
        assert_eq!(sum(|c| c.fallback), each);
        assert_eq!(sum(|c| c.extraction_runs), each);
        assert_eq!(sum(|c| c.extraction_tokens), each);
        assert_eq!(sum(|c| c.background_cli), each);
        assert_eq!(sum(|c| c.plugin_turns), each);
        assert_eq!(sum(|c| c.total), 5 * each);
        assert!(seen.iter().all(|c| c.total
            == c.compaction + c.fallback + c.extraction_runs + c.background_cli + c.plugin_turns));
    }

    /// One extraction's run and its tokens are always taken together: no
    /// snapshot holds the tokens of a run it does not count.
    #[test]
    fn an_extraction_run_and_its_tokens_are_taken_together() {
        const TOKENS: u64 = 250;
        let ledger = Arc::new(HiddenCalls::default());
        let seen = take_while_writing(&ledger, 2, |ledger| {
            for _ in 0..10_000 {
                ledger.record_extraction(true, TOKENS);
            }
        });
        assert!(seen
            .iter()
            .all(|c| c.extraction_tokens == c.extraction_runs * TOKENS));
        assert_eq!(seen.iter().map(|c| c.extraction_runs).sum::<u64>(), 20_000);
    }

    /// Run `writers` threads of `write` against `ledger` while one thread
    /// takes in a loop; every non-empty take, then the final one.
    fn take_while_writing(
        ledger: &Arc<HiddenCalls>,
        writers: u64,
        write: fn(&HiddenCalls),
    ) -> Vec<HiddenCallCounts> {
        let done = Arc::new(AtomicBool::new(false));
        let taker = {
            let ledger = Arc::clone(ledger);
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let mut seen = Vec::new();
                while !done.load(Ordering::SeqCst) {
                    let counts = ledger.take();
                    if counts != HiddenCallCounts::default() {
                        seen.push(counts);
                    }
                }
                seen
            })
        };
        let handles: Vec<_> = (0..writers)
            .map(|_| {
                let ledger = Arc::clone(ledger);
                std::thread::spawn(move || write(&ledger))
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        done.store(true, Ordering::SeqCst);
        let mut seen = taker.join().unwrap();
        seen.push(ledger.take());
        seen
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
                "plugin_turns": 0,
                "total": 1,
            })
        );
    }

    #[test]
    fn a_partial_object_parses_with_the_rest_zero() {
        let counts: HiddenCallCounts =
            serde_json::from_str(r#"{"compaction":2,"total":2}"#).unwrap();
        assert_eq!(
            counts,
            HiddenCallCounts {
                compaction: 2,
                total: 2,
                ..HiddenCallCounts::default()
            }
        );
        let empty: HiddenCallCounts = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, HiddenCallCounts::default());
    }
}
