//! Which session archives the graph holds, and the boot catch-up for the
//! rest.
//!
//! An archive is ingested as it is written: by a session reset at its
//! limits, the TTL cleanup, the shutdown, a scheduled task or research run, a
//! peer dialogue. Some never land: the model was not cached, the graph queue
//! was full, the store was down or slow, or the shutdown ran out of time. The
//! ingest ledger remembers what did land, and every boot feeds back what did
//! not.
//!
//! ```text
//! <pulse>/graph_ingest.json      {"watermark":41,"above":[43,47]}
//!   watermark   every archive up to this log is ingested, or is not one to ingest
//!   above       logs past the watermark that are ingested or passed over
//! ```
//!
//! - **Advanced only by a complete ingest.** The graph service records a log
//!   once all its episodes are in the store (or it had none to write) and,
//!   for an archive never to be extracted, once that mark is made. A
//!   refused, dropped, timed-out, failed or partial ingest records nothing:
//!   the archive stays pending.
//! - **Boot catch-up, in the background.** Once the graph service and the
//!   extractor are up, a task looks at the archives past the watermark (at
//!   most [`EXAMINE_LIMIT`], off the async workers) and feeds the pending
//!   ones to the graph one at a time, oldest first, at most
//!   [`CATCH_UP_LIMIT`]; live requests get in between. The rest wait for the
//!   next boot. Nothing is caught up while `[graph] enabled` or
//!   `auto_ingest` is off, or while the pulse is isolated.
//! - **Only what a live path ingests.** An archive is caught up only when
//!   its trigger is a live ingest's: a reset at the session's limits, the
//!   TTL cleanup, the shutdown, a scheduled task or research run, a peer
//!   dialogue. Everything else is passed over for good: voice calls stay out
//!   of the graph, and so do manual resets, crash recoveries, WAL
//!   checkpoints, compaction archives, recall-echo's own archives (they have
//!   no trigger) and anything unknown.
//! - **Trust from the header.** A session archive is the owner's only with
//!   the owner's key in its header; a peer dialogue is trusted only when its
//!   header says `trust: local-peer`; a task's or a research run's is the
//!   pulse's own. A key that is not the owner's anywhere in what was read
//!   makes it episodes only, never extracted (#148). Only regular files are
//!   read, and only their first [`HEADER_BYTES`]. The same reading gives the
//!   author class the graph service records for every archive it ingests
//!   ([`archive_authorship`], [`crate::graph_authors`]): only an archive the
//!   owner's turns may recall is ever extracted.
//! - **No history replay.** The first boot with a ledger starts the
//!   watermark at the newest archive on disk. The store cannot cheaply say
//!   which older archives it holds, and replaying the history is a backfill
//!   decision, not a side effect of a deploy. A ledger that cannot be read is
//!   left as it is, and there is no catch-up that boot.
//! - **Atomic.** The file is written beside itself under a name of this
//!   process's own, synced, and renamed into place, so a crash leaves the old
//!   state or the new one.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::graph_authors::{AuthorClass, Authorship};
use crate::graph_service::{Extraction, GraphHandle};
use crate::server::AppState;
use crate::session_key::SessionKey;

/// The ledger, in the pulse root beside the extraction ledger.
const LEDGER_FILE: &str = "graph_ingest.json";
/// Archives one boot's catch-up feeds to the graph at most.
pub const CATCH_UP_LIMIT: usize = 32;
/// Archives one boot's catch-up looks at most.
pub const EXAMINE_LIMIT: usize = 256;
/// Bytes of an archive read to classify it: its header, and then some.
pub const HEADER_BYTES: u64 = 8 * 1024;
/// Longest the catch-up waits on one archive before it leaves the rest for
/// the next boot.
const ARCHIVE_WAIT: Duration = Duration::from_secs(360);

/// How far one boot's catch-up goes.
#[derive(Debug, Clone, Copy)]
struct Limits {
    queue: usize,
    examine: usize,
}

const LIMITS: Limits = Limits {
    queue: CATCH_UP_LIMIT,
    examine: EXAMINE_LIMIT,
};

/// What the ledger file holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestState {
    /// Every archive up to this log is ingested, or is not one to ingest.
    pub watermark: u32,
    /// Logs past the watermark that are ingested or passed over.
    #[serde(default)]
    pub above: BTreeSet<u32>,
}

impl IngestState {
    /// Record `log_number` as settled and move the watermark past every log
    /// now settled in a row. Says whether anything changed.
    fn record(&mut self, log_number: u32) -> bool {
        if log_number <= self.watermark || !self.above.insert(log_number) {
            return false;
        }
        while self.above.remove(&(self.watermark + 1)) {
            self.watermark += 1;
        }
        true
    }
}

/// The pulse's ingest ledger. Shared by the graph service, which records
/// complete ingests, and the boot catch-up; this process is its only
/// writer. `None` inside when the file could not be used this boot.
#[derive(Debug)]
pub struct IngestLedger {
    path: PathBuf,
    state: Mutex<Option<IngestState>>,
}

impl IngestLedger {
    /// The ledger of the pulse at `root_dir`. Only a missing file is a first
    /// boot, which starts at the newest archive on disk; a file that cannot
    /// be read or parsed is left as it is, with one WARN, and the ledger
    /// does nothing this boot.
    pub fn open(root_dir: &Path) -> Self {
        let path = root_dir.join(LEDGER_FILE);
        let state = match std::fs::read_to_string(&path) {
            Ok(text) => parse(&path, &text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(start(&path, root_dir)),
            Err(e) => {
                unusable(&path, &e.to_string());
                None
            }
        };
        Self {
            path,
            state: Mutex::new(state),
        }
    }

    /// Record archive `log_number` as ingested.
    pub fn record(&self, log_number: u32) {
        let mut guard = self.lock();
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.record(log_number) {
            self.persist(state);
        }
    }

    /// What the ledger holds now.
    #[cfg(test)]
    pub(crate) fn state(&self) -> IngestState {
        self.lock().clone().expect("a usable ledger")
    }

    #[cfg(test)]
    fn usable(&self) -> bool {
        self.lock().is_some()
    }

    /// The catch-up for `archives` (log, path; ascending): settles what it
    /// can and returns, oldest first, the archives to ingest with their
    /// extraction. Nothing when the ledger is unusable.
    fn plan(
        &self,
        archives: &[(u32, PathBuf)],
        examine: impl Fn(&Path) -> Examined,
        limits: Limits,
    ) -> Vec<(PathBuf, Extraction)> {
        let mut guard = self.lock();
        let Some(state) = guard.as_mut() else {
            return Vec::new();
        };
        let before = state.clone();
        let pending = plan_catch_up(state, archives, examine, limits);
        if *state != before {
            self.persist(state);
        }
        pending
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<IngestState>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn persist(&self, state: &IngestState) {
        if let Err(e) = write_atomically(&self.path, state) {
            tracing::warn!(
                "graph: cannot write the ingest ledger {}: {e}",
                self.path.display()
            );
        }
    }
}

fn parse(path: &Path, text: &str) -> Option<IngestState> {
    serde_json::from_str(text)
        .inspect_err(|e| unusable(path, &e.to_string()))
        .ok()
}

fn unusable(path: &Path, why: &str) {
    tracing::warn!(
        "graph: the ingest ledger {} cannot be used ({why}); no catch-up this boot, and the file \
         is left as it is",
        path.display()
    );
}

/// A new ledger at the newest archive on disk.
fn start(path: &Path, root_dir: &Path) -> IngestState {
    let newest = session_archives(&crate::session::conversations_dir(root_dir))
        .last()
        .map_or(0, |(log, _)| *log);
    let state = IngestState {
        watermark: newest,
        above: BTreeSet::new(),
    };
    if let Err(e) = write_atomically(path, &state) {
        tracing::warn!(
            "graph: cannot write the ingest ledger {}: {e}",
            path.display()
        );
    }
    tracing::info!(
        "graph: ingest ledger started at log {newest}; earlier archives are not caught up"
    );
    state
}

/// Write `state` beside `path` under a name of this process's own, sync it,
/// and rename it into place.
fn write_atomically(path: &Path, state: &IngestState) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(state)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// The `conversation-<N>.md` archives in `dir`, by log number, ascending.
fn session_archives(dir: &Path) -> Vec<(u32, PathBuf)> {
    let mut archives: Vec<(u32, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let log = entry
                .file_name()
                .to_str()?
                .strip_prefix("conversation-")?
                .strip_suffix(".md")?
                .parse()
                .ok()?;
            Some((log, entry.path()))
        })
        .collect();
    archives.sort_unstable_by_key(|(log, _)| *log);
    archives
}

/// What looking at one archive found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Examined {
    /// Ingest it, with this extraction.
    Catch(Extraction),
    /// Not one to catch up, ever.
    PassOver,
    /// Could not be read; it stays pending.
    Unreadable,
}

/// Walk the archives past the watermark, oldest first. An ingested or
/// passed-over archive is settled: the watermark moves past every settled
/// archive before the first pending or unreadable one, and later settled
/// ones are kept in `above` so they are not read again. Stops after
/// `limits.examine` archives looked at, or `limits.queue` pending.
fn plan_catch_up(
    state: &mut IngestState,
    archives: &[(u32, PathBuf)],
    examine: impl Fn(&Path) -> Examined,
    limits: Limits,
) -> Vec<(PathBuf, Extraction)> {
    let start = state.watermark;
    let mut pending = Vec::new();
    let mut held = false;
    let mut examined = 0;
    for (log, path) in archives.iter().filter(|(log, _)| *log > start) {
        if state.above.contains(log) {
            settle(state, *log, held);
            continue;
        }
        if examined == limits.examine || pending.len() == limits.queue {
            break;
        }
        examined += 1;
        match examine(path) {
            Examined::PassOver => settle(state, *log, held),
            Examined::Catch(extraction) => {
                held = true;
                pending.push((path.clone(), extraction));
            }
            Examined::Unreadable => held = true,
        }
    }
    let watermark = state.watermark;
    state.above.retain(|log| *log > watermark);
    pending
}

/// A settled archive moves the watermark, unless an earlier one still
/// holds it.
fn settle(state: &mut IngestState, log: u32, held: bool) {
    if held {
        state.above.insert(log);
    } else {
        state.watermark = log;
    }
}

/// Look at one archive: its first [`HEADER_BYTES`], a regular file only.
fn examine(path: &Path, pulse_extracts: bool) -> Examined {
    match read_head(path) {
        Ok(Some(head)) => {
            catch_up_extraction(&head, pulse_extracts).map_or(Examined::PassOver, Examined::Catch)
        }
        Ok(None) => {
            tracing::warn!(
                "graph: ingest catch-up passes over {}: not a regular file",
                path.display()
            );
            Examined::PassOver
        }
        Err(e) => {
            tracing::warn!(
                "graph: ingest catch-up cannot read {} ({e}); it stays pending",
                path.display()
            );
            Examined::Unreadable
        }
    }
}

/// The first [`HEADER_BYTES`] of the regular file at `path`; `None` for a
/// link, a FIFO, a device or a directory. Opened without following a link
/// and without blocking, and checked again once open.
pub(crate) fn read_head(path: &Path) -> std::io::Result<Option<String>> {
    use std::os::unix::fs::OpenOptionsExt;
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Ok(None);
    }
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut head = Vec::new();
    file.take(HEADER_BYTES).read_to_end(&mut head)?;
    Ok(Some(String::from_utf8_lossy(&head).into_owned()))
}

/// Why an archive is caught up, by its trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A session ended by a reset at its limits, the TTL cleanup or the
    /// shutdown: the owner's only with the owner's key in its header.
    Session,
    /// A scheduled task or a research run: the pulse's own work.
    OwnWork,
    /// A peer dialogue: trusted only with an authenticated local peer.
    Dialogue,
}

/// The kind of archive `trigger` names, when a live path ingests that kind.
/// Anything else is passed over for good: voice calls (`call-ended`,
/// `call-shutdown`), manual resets (`manual-reset`), crash recoveries
/// (`crash-recovery`), WAL checkpoints, compaction archives and unknown
/// triggers.
fn caught_up_kind(trigger: &str) -> Option<Kind> {
    match trigger {
        crate::session_store::RESET_AT_LIMIT | "session-expired" | "server-shutdown" => {
            Some(Kind::Session)
        }
        t if t.starts_with("task-end-") || t.starts_with("research-end-") => Some(Kind::OwnWork),
        t if t.starts_with("comms-end") => Some(Kind::Dialogue),
        _ => None,
    }
}

/// How an archive is caught up, from the start of its text: `None` when it
/// is not one to catch up. Only an archive whose author the owner's turns
/// may recall ([`archive_authorship`]) is ever extracted.
fn catch_up_extraction(head: &str, pulse_extracts: bool) -> Option<Extraction> {
    archive_authorship(head).map(|authorship| {
        if authorship.trusted() {
            Extraction::for_session(true, pulse_extracts)
        } else {
            Extraction::Never
        }
    })
}

/// Who wrote an archive, from the start of its text: `None` when it is not
/// one a live path ingests. The catch-up's extraction and the author record
/// ([`crate::graph_authors`]) both come from here. Trust is read from the
/// header alone; a key that is not the owner's anywhere in `head` only ever
/// refuses.
pub(crate) fn archive_authorship(head: &str) -> Option<Authorship> {
    let header = header_lines(head)?;
    let trigger = header
        .iter()
        .find_map(|line| line.strip_prefix("trigger:"))?
        .trim();
    let kind = caught_up_kind(trigger)?;
    if crate::graph_extract::non_owner_key(head).is_some() {
        return Some(match kind {
            Kind::Session => sender(&header, head),
            Kind::OwnWork | Kind::Dialogue => Authorship::untrusted(),
        });
    }
    // Any key line left names the owner: a non-owner one was refused above.
    let header_key = header
        .iter()
        .find_map(|line| line.trim_start().strip_prefix("session_key:"))
        .and_then(quoted);
    Some(match kind {
        Kind::Session => match header_key {
            Some(key) => Authorship::of(AuthorClass::Owner, Some(key)),
            None => Authorship::untrusted(),
        },
        Kind::OwnWork => Authorship::of(AuthorClass::Task, None),
        Kind::Dialogue if from_a_local_peer(&header) => {
            Authorship::of(AuthorClass::LocalPeer, None)
        }
        Kind::Dialogue => Authorship::untrusted(),
    })
}

/// A session archive with a key that is not the owner's: a guest's or a
/// peer's, when every key line in `head` names the same one and the header
/// has it; anything else is untrusted.
fn sender(header: &[&str], head: &str) -> Authorship {
    let (Some(all), Some(in_header)) =
        (key_values(head.lines()), key_values(header.iter().copied()))
    else {
        return Authorship::untrusted();
    };
    let Some(&key) = in_header.first() else {
        return Authorship::untrusted();
    };
    if all.iter().any(|other| *other != key) {
        return Authorship::untrusted();
    }
    let stored = SessionKey::from_stored(key);
    let class = if stored.is_guest() {
        AuthorClass::Guest
    } else if stored.is_peer() {
        AuthorClass::Peer
    } else {
        return Authorship::untrusted();
    };
    Authorship::of(class, Some(key))
}

/// The value of every `session_key:` line in `lines`; `None` when one is not
/// quoted.
fn key_values<'a>(lines: impl Iterator<Item = &'a str>) -> Option<Vec<&'a str>> {
    lines
        .filter_map(|line| line.trim_start().strip_prefix("session_key:"))
        .map(quoted)
        .collect()
}

/// The text inside a value's double quotes.
fn quoted(value: &str) -> Option<&str> {
    value.trim().strip_prefix('"')?.strip_suffix('"')
}

/// The header between the opening `---` and the next one; `None` when
/// there is none, or it does not close within what was read.
fn header_lines(head: &str) -> Option<Vec<&str>> {
    let mut lines = head.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut header = Vec::new();
    for line in lines {
        if line.trim_end() == "---" {
            return Some(header);
        }
        header.push(line);
    }
    None
}

/// A dialogue header that says, on every `trust:` line and at least one,
/// that the peer was an authenticated local one.
fn from_a_local_peer(header: &[&str]) -> bool {
    let trust: Vec<&str> = header
        .iter()
        .filter_map(|line| line.strip_prefix("trust:"))
        .map(str::trim)
        .collect();
    !trust.is_empty() && trust.iter().all(|t| *t == "local-peer")
}

/// Feed the graph the session archives it does not hold yet: look at them
/// off the async workers, then ingest the pending ones one at a time, oldest
/// first, at most [`CATCH_UP_LIMIT`]. Returns how many were fed.
pub async fn catch_up(graph: &GraphHandle, root_dir: &Path, pulse_extracts: bool) -> usize {
    let Some(ledger) = graph.ingest_ledger() else {
        return 0;
    };
    let dir = crate::session::conversations_dir(root_dir);
    let planned = tokio::task::spawn_blocking(move || {
        ledger.plan(
            &session_archives(&dir),
            |path| examine(path, pulse_extracts),
            LIMITS,
        )
    })
    .await;
    match planned {
        Ok(pending) => feed(graph, root_dir, pending).await,
        Err(e) => {
            tracing::warn!("graph: ingest catch-up failed: {e}");
            0
        }
    }
}

/// Ingest `pending` one at a time, so live requests get in between. Stops at
/// an archive that takes longer than [`ARCHIVE_WAIT`], or once the pulse is
/// isolated; the rest wait for the next boot.
async fn feed(graph: &GraphHandle, root_dir: &Path, pending: Vec<(PathBuf, Extraction)>) -> usize {
    let mut fed = 0;
    for (path, extraction) in pending {
        if crate::server::isolation::is_active(root_dir) {
            tracing::info!("graph: ingest catch-up paused: the pulse is isolated");
            break;
        }
        let ingest = graph.ingest_and_wait(path, extraction);
        if tokio::time::timeout(ARCHIVE_WAIT, ingest).await.is_err() {
            tracing::warn!(
                "graph: ingest catch-up stopped: an archive took longer than {}s; the rest wait \
                 for the next boot",
                ARCHIVE_WAIT.as_secs()
            );
            break;
        }
        fed += 1;
    }
    if fed > 0 {
        tracing::info!(
            "graph: ingest catch-up fed {fed} archive(s) the graph did not hold (at most \
             {CATCH_UP_LIMIT} per boot)"
        );
    }
    fed
}

/// Start the catch-up in the background at boot: only when the pulse ingests
/// archives (`[graph] enabled` and `auto_ingest`), and never while it is
/// isolated. Boot does not wait for it.
pub fn catch_up_at_boot(state: &AppState) -> Option<JoinHandle<usize>> {
    let graph = state.ingest_graph()?.clone();
    if crate::server::isolation::is_active(&state.root_dir) {
        tracing::info!("graph: ingest catch-up skipped while the pulse is isolated");
        return None;
    }
    let root_dir = state.root_dir.clone();
    let pulse_extracts = state.config.graph.extract;
    Some(tokio::spawn(async move {
        catch_up(&graph, &root_dir, pulse_extracts).await
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::graph_service::testing::fake_graph_with_ledger;

    /// An archive as the pulse writes it: `header_extra` goes into its
    /// header, `body` after it.
    fn archive_text(trigger: &str, key: Option<&str>, header_extra: &str, body: &str) -> String {
        let key_line = key.map_or_else(String::new, |k| format!("session_key: \"{k}\"\n"));
        format!(
            "---\nlog: 1\ndate: \"2026-12-15T00:00:00Z\"\ntrigger: {trigger}\nchannel: chat\n\
             pulse: \"Echo\"\n{key_line}{header_extra}message_count: 2\n---\n\n\
             # Conversation 001\n\n### D\n\n{body}\n"
        )
    }

    /// A pulse root with an empty archive dir.
    fn pulse() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(crate::session::conversations_dir(root.path())).unwrap();
        root
    }

    fn archive_path(root: &Path, log: u32) -> PathBuf {
        crate::session::conversations_dir(root).join(format!("conversation-{log:03}.md"))
    }

    fn write_archive(root: &Path, log: u32, text: String) {
        std::fs::write(archive_path(root, log), text).unwrap();
    }

    fn owner_archive(root: &Path, log: u32) {
        let text = archive_text("session-reset", Some("owner"), "", "hello");
        write_archive(root, log, text);
    }

    fn ingested(calls: &[String]) -> Vec<String> {
        calls
            .iter()
            .filter(|call| call.starts_with("ingest"))
            .cloned()
            .collect()
    }

    fn classify(
        trigger: &str,
        key: Option<&str>,
        header_extra: &str,
        body: &str,
    ) -> Option<Extraction> {
        catch_up_extraction(&archive_text(trigger, key, header_extra, body), true)
    }

    // ── The ledger ──────────────────────────────────────────────────────

    #[test]
    fn the_ledger_round_trips_through_an_atomic_write() {
        let root = pulse();
        let ledger = IngestLedger::open(root.path());
        assert_eq!(ledger.state(), IngestState::default());

        ledger.record(2);
        assert_eq!(ledger.state().above, BTreeSet::from([2]));
        ledger.record(1);
        ledger.record(1);
        ledger.record(5);

        let expected = IngestState {
            watermark: 2,
            above: BTreeSet::from([5]),
        };
        assert_eq!(ledger.state(), expected);
        assert_eq!(IngestLedger::open(root.path()).state(), expected);
        let leftovers: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let text = std::fs::read_to_string(root.path().join(LEDGER_FILE)).unwrap();
        assert_eq!(text, r#"{"watermark":2,"above":[5]}"#);
    }

    #[test]
    fn a_first_run_starts_at_the_newest_archive() {
        let root = pulse();
        for log in 1..=5 {
            owner_archive(root.path(), log);
        }
        assert_eq!(IngestLedger::open(root.path()).state().watermark, 5);
    }

    /// Only a missing ledger is a first run. One that cannot be parsed or
    /// read is left as it is, and nothing is caught up or recorded.
    #[tokio::test]
    async fn an_unusable_ledger_is_left_as_it_is_and_skips_the_catch_up() {
        let root = pulse();
        owner_archive(root.path(), 1);
        let ledger_path = root.path().join(LEDGER_FILE);
        std::fs::write(&ledger_path, "not json").unwrap();

        let ledger = Arc::new(IngestLedger::open(root.path()));
        assert!(!ledger.usable());
        ledger.record(1);
        let (graph, fake) = fake_graph_with_ledger(Arc::clone(&ledger));
        assert_eq!(catch_up(&graph, root.path(), true).await, 0);

        assert!(fake.calls().is_empty());
        assert_eq!(std::fs::read_to_string(&ledger_path).unwrap(), "not json");

        std::fs::remove_file(&ledger_path).unwrap();
        std::fs::create_dir(&ledger_path).unwrap();
        assert!(
            !IngestLedger::open(root.path()).usable(),
            "a read error too"
        );
        assert!(ledger_path.is_dir());
    }

    // ── What is caught up, and how ──────────────────────────────────────

    #[test]
    fn the_live_ingest_paths_are_caught_up_with_their_trust() {
        let now = Some(Extraction::Now);
        let never = Some(Extraction::Never);
        for trigger in ["session-reset", "session-expired", "server-shutdown"] {
            assert_eq!(classify(trigger, Some("owner"), "", "hi"), now, "{trigger}");
            assert_eq!(
                classify(trigger, Some("guest:x"), "", "hi"),
                never,
                "{trigger}"
            );
            assert_eq!(
                classify(trigger, Some("peer:nova"), "", "hi"),
                never,
                "{trigger}"
            );
        }
        assert_eq!(
            catch_up_extraction(
                &archive_text("session-expired", Some("owner"), "", "hi"),
                false
            ),
            Some(Extraction::Later)
        );
        assert_eq!(classify("task-end-morning", None, "", "hi"), now);
        assert_eq!(classify("research-end-rust", None, "", "hi"), now);
        assert_eq!(
            classify("comms-end", None, "trust: local-peer\n", "hi"),
            now
        );
        assert_eq!(classify("comms-end", None, "trust: public\n", "hi"), never);
        assert_eq!(classify("comms-end", None, "", "hi"), never);
    }

    fn author_of(
        trigger: &str,
        key: Option<&str>,
        header_extra: &str,
        body: &str,
    ) -> Option<Authorship> {
        archive_authorship(&archive_text(trigger, key, header_extra, body))
    }

    #[test]
    fn the_author_class_comes_from_the_header() {
        use AuthorClass::{Guest, LocalPeer, Owner, Peer, Task};
        let untrusted = Some(Authorship::untrusted());
        for trigger in ["session-reset", "session-expired", "server-shutdown"] {
            assert_eq!(
                author_of(trigger, Some("owner"), "", "hi"),
                Some(Authorship::of(Owner, Some("owner"))),
                "{trigger}"
            );
            assert_eq!(
                author_of(trigger, Some("guest:dee"), "", "hi"),
                Some(Authorship::of(Guest, Some("guest:dee"))),
                "{trigger}"
            );
            assert_eq!(
                author_of(trigger, Some("peer:nova"), "", "hi"),
                Some(Authorship::of(Peer, Some("peer:nova"))),
                "{trigger}"
            );
            assert_eq!(author_of(trigger, None, "", "hi"), untrusted, "{trigger}");
        }
        for trigger in ["task-end-morning", "research-end-rust"] {
            assert_eq!(
                author_of(trigger, None, "", "hi"),
                Some(Authorship::of(Task, None))
            );
        }
        assert_eq!(
            author_of("comms-end", None, "trust: local-peer\n", "hi"),
            Some(Authorship::of(LocalPeer, None))
        );
        assert_eq!(
            author_of(
                "comms-end",
                None,
                "trust: local-peer\ntrust: public\n",
                "hi"
            ),
            untrusted,
            "every trust line must say local-peer"
        );
        assert_eq!(
            author_of("comms-end", None, "trust: public\n", "hi"),
            untrusted
        );
        assert_eq!(author_of("call-ended", Some("guest:c"), "", "hi"), None);
        assert_eq!(author_of("checkpoint", Some("owner"), "", "hi"), None);
    }

    /// A guest's or a peer's class, with its key, only when every key line
    /// names that one key and the header has it.
    #[test]
    fn conflicting_unquoted_or_body_only_keys_are_untrusted() {
        let untrusted = Some(Authorship::untrusted());
        let second_key = "session_key: \"guest:eve\"\n";
        assert_eq!(
            author_of("session-reset", Some("guest:dee"), second_key, "hi"),
            untrusted
        );
        assert_eq!(
            author_of(
                "session-reset",
                Some("owner"),
                "",
                "session_key: \"guest:x\""
            ),
            untrusted
        );
        assert_eq!(
            author_of("session-reset", None, "session_key: guest:dee\n", "hi"),
            untrusted
        );
        assert_eq!(
            author_of("session-reset", None, "", "session_key: \"guest:dee\""),
            untrusted
        );
        assert_eq!(
            author_of("session-reset", None, "", "session_key: \"owner\""),
            untrusted
        );
        assert_eq!(
            author_of("task-end-digest", Some("guest:dee"), "", "hi"),
            untrusted
        );
    }

    /// The catch-up extracts an archive exactly when the owner may recall it.
    #[test]
    fn the_catch_up_extracts_exactly_what_the_owner_may_recall() {
        let cases = [
            ("session-reset", Some("owner"), ""),
            ("session-reset", Some("guest:dee"), ""),
            ("session-reset", None, ""),
            ("task-end-x", None, ""),
            ("comms-end", None, "trust: local-peer\n"),
            ("comms-end", None, "trust: public\n"),
        ];
        for (trigger, key, extra) in cases {
            let text = archive_text(trigger, key, extra, "hi");
            let trusted = archive_authorship(&text).unwrap().trusted();
            let extracted = catch_up_extraction(&text, true) == Some(Extraction::Now);
            assert_eq!(trusted, extracted, "{trigger} {key:?} {extra:?}");
        }
    }

    /// H1: a body line cannot lend a peer dialogue the owner's key.
    #[test]
    fn a_public_dialogue_with_an_owner_key_in_its_body_is_never_extracted() {
        let body = "session_key: \"owner\"\ntrust: local-peer";
        assert_eq!(
            classify("comms-end", None, "trust: public\n", body),
            Some(Extraction::Never)
        );
    }

    #[test]
    fn a_session_archive_with_the_owner_key_only_in_its_body_is_not_trusted() {
        let body = "session_key: \"owner\"";
        assert_eq!(
            classify("session-reset", None, "", body),
            Some(Extraction::Never)
        );
    }

    #[test]
    fn a_non_owner_key_anywhere_refuses_extraction() {
        let body = "session_key: \"guest:x\"";
        assert_eq!(
            classify("session-reset", Some("owner"), "", body),
            Some(Extraction::Never)
        );
        assert_eq!(
            classify("comms-end", None, "trust: local-peer\n", body),
            Some(Extraction::Never)
        );
    }

    #[test]
    fn a_header_that_does_not_close_within_the_bound_is_passed_over() {
        let unclosed = "---\ntrigger: session-reset\nsession_key: \"owner\"\n";
        assert_eq!(catch_up_extraction(unclosed, true), None);
    }

    fn assert_passed_over(trigger: &str) {
        assert_eq!(
            classify(trigger, Some("owner"), "", "hi"),
            None,
            "{trigger}"
        );
        assert_eq!(
            classify(trigger, Some("guest:x"), "", "hi"),
            None,
            "{trigger}"
        );
    }

    #[test]
    fn a_voice_call_that_ended_is_passed_over() {
        assert_passed_over("call-ended");
    }

    #[test]
    fn a_voice_call_open_at_shutdown_is_passed_over() {
        assert_passed_over("call-shutdown");
    }

    #[test]
    fn a_manual_reset_is_passed_over() {
        assert_passed_over(crate::session_store::RESET_BY_HAND);
    }

    #[test]
    fn a_crash_recovery_is_passed_over() {
        assert_passed_over("crash-recovery");
    }

    #[test]
    fn a_wal_checkpoint_is_passed_over() {
        assert_passed_over("checkpoint");
    }

    #[test]
    fn a_compaction_archive_is_passed_over() {
        assert_passed_over("compaction");
    }

    #[test]
    fn an_unknown_trigger_is_passed_over() {
        assert_passed_over("session-end");
        assert_passed_over("");
    }

    /// recall-echo's own hook archives share the directory and carry no
    /// trigger.
    #[test]
    fn a_recall_echo_archive_without_a_trigger_is_passed_over() {
        let hook =
            "---\nlog: 7\nsession_id: \"abc\"\ndate: \"2026-12-15\"\n---\n\n# Conversation\n";
        assert_eq!(catch_up_extraction(hook, true), None);
        assert_eq!(catch_up_extraction("no header at all", true), None);
    }

    // ── Reading archives ────────────────────────────────────────────────

    #[test]
    fn only_a_regular_file_is_read_and_only_its_head() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("conversation-001.md");
        std::fs::write(&big, "x".repeat(3 * HEADER_BYTES as usize)).unwrap();
        let head = read_head(&big).unwrap().unwrap();
        assert_eq!(head.len(), HEADER_BYTES as usize);

        let link = dir.path().join("conversation-002.md");
        std::os::unix::fs::symlink(&big, &link).unwrap();
        assert_eq!(read_head(&link).unwrap(), None);
        assert_eq!(examine(&link, true), Examined::PassOver);

        let fifo = dir.path().join("conversation-003.md");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        assert_eq!(
            read_head(&fifo).unwrap(),
            None,
            "a FIFO never blocks the scan"
        );

        let missing = dir.path().join("conversation-004.md");
        assert!(read_head(&missing).is_err());
        assert_eq!(examine(&missing, true), Examined::Unreadable);
    }

    // ── Planning ────────────────────────────────────────────────────────

    fn archives(logs: std::ops::RangeInclusive<u32>) -> Vec<(u32, PathBuf)> {
        logs.map(|log| (log, PathBuf::from(format!("conversation-{log:03}.md"))))
            .collect()
    }

    /// Classify by log number, from the file name.
    fn by_log(rule: impl Fn(u32) -> Examined) -> impl Fn(&Path) -> Examined {
        move |path: &Path| {
            let name = path.to_string_lossy();
            let log = name
                .trim_start_matches("conversation-")
                .trim_end_matches(".md")
                .parse()
                .unwrap();
            rule(log)
        }
    }

    #[test]
    fn the_plan_settles_in_order_and_remembers_what_it_passed_over() {
        let mut state = IngestState {
            watermark: 1,
            above: BTreeSet::from([2, 5]),
        };
        // 3 and 6 are passed over, 4 and 7 pending, 5 ingested.
        let examine = by_log(|log| match log {
            3 | 6 => Examined::PassOver,
            _ => Examined::Catch(Extraction::Now),
        });

        let pending = plan_catch_up(&mut state, &archives(1..=7), examine, LIMITS);

        let names: Vec<String> = pending
            .iter()
            .map(|(path, _)| path.display().to_string())
            .collect();
        assert_eq!(names, ["conversation-004.md", "conversation-007.md"]);
        assert_eq!(
            state,
            IngestState {
                watermark: 3,
                above: BTreeSet::from([5, 6])
            },
            "6 is remembered, not read again"
        );
    }

    #[test]
    fn an_unreadable_archive_holds_the_watermark_and_stays_pending() {
        let mut state = IngestState::default();
        let examine = by_log(|log| match log {
            2 => Examined::Unreadable,
            _ => Examined::PassOver,
        });

        let pending = plan_catch_up(&mut state, &archives(1..=3), examine, LIMITS);

        assert!(pending.is_empty());
        assert_eq!(
            state,
            IngestState {
                watermark: 1,
                above: BTreeSet::from([3])
            }
        );
    }

    #[test]
    fn the_plan_stops_at_the_examine_and_queue_limits() {
        let pass_over = by_log(|_| Examined::PassOver);
        let mut state = IngestState::default();
        let limits = Limits {
            queue: 32,
            examine: 5,
        };
        assert!(plan_catch_up(&mut state, &archives(1..=10), pass_over, limits).is_empty());
        assert_eq!(state.watermark, 5, "only 5 looked at");

        let catch = by_log(|_| Examined::Catch(Extraction::Later));
        let mut state = IngestState::default();
        let limits = Limits {
            queue: 3,
            examine: 256,
        };
        let pending = plan_catch_up(&mut state, &archives(1..=10), catch, limits);
        assert_eq!(pending.len(), 3);
    }

    // ── The catch-up, end to end over a fake graph ──────────────────────

    #[tokio::test]
    async fn catch_up_feeds_oldest_first_skips_ingested_and_stops_at_the_cap() {
        let root = pulse();
        let ledger = Arc::new(IngestLedger::open(root.path()));
        let (graph, fake) = fake_graph_with_ledger(Arc::clone(&ledger));
        for log in (1..=40).rev() {
            owner_archive(root.path(), log);
        }
        ledger.record(3);

        assert_eq!(catch_up(&graph, root.path(), true).await, CATCH_UP_LIMIT);

        let expected: Vec<String> = (1..=33)
            .filter(|log| *log != 3)
            .map(|log| format!("ingest conversation-{log:03}"))
            .collect();
        assert_eq!(ingested(&fake.calls()), expected);
        assert_eq!(
            fake.extracted().len(),
            CATCH_UP_LIMIT,
            "the owner's are extracted"
        );
        assert_eq!(
            ledger.state().watermark,
            33,
            "complete ingests move the watermark"
        );
    }

    #[tokio::test]
    async fn a_second_catch_up_feeds_nothing_new() {
        let root = pulse();
        let ledger = Arc::new(IngestLedger::open(root.path()));
        let (graph, fake) = fake_graph_with_ledger(Arc::clone(&ledger));
        for log in 1..=3 {
            owner_archive(root.path(), log);
        }

        assert_eq!(catch_up(&graph, root.path(), true).await, 3);
        assert_eq!(catch_up(&graph, root.path(), true).await, 0);

        assert_eq!(ingested(&fake.calls()).len(), 3);
        assert_eq!(
            ledger.state(),
            IngestState {
                watermark: 3,
                above: BTreeSet::new()
            }
        );
    }

    #[tokio::test]
    async fn a_first_run_catches_up_only_what_comes_after_it() {
        let root = pulse();
        for log in 1..=4 {
            owner_archive(root.path(), log);
        }
        let ledger = Arc::new(IngestLedger::open(root.path()));
        let (graph, fake) = fake_graph_with_ledger(Arc::clone(&ledger));

        assert_eq!(
            catch_up(&graph, root.path(), true).await,
            0,
            "no history replay"
        );
        owner_archive(root.path(), 5);
        assert_eq!(catch_up(&graph, root.path(), true).await, 1);

        assert_eq!(ingested(&fake.calls()), ["ingest conversation-005"]);
    }

    #[tokio::test]
    async fn a_guest_archive_is_caught_up_as_episodes_only() {
        let root = pulse();
        let ledger = Arc::new(IngestLedger::open(root.path()));
        let (graph, fake) = fake_graph_with_ledger(Arc::clone(&ledger));
        let text = archive_text("session-expired", Some("guest:stranger"), "", "hello");
        write_archive(root.path(), 1, text);

        assert_eq!(catch_up(&graph, root.path(), true).await, 1);

        assert_eq!(fake.calls(), ["ingest conversation-001", "never-extract 1"]);
        assert!(fake.extracted().is_empty());
        assert_eq!(ledger.state().watermark, 1);
    }

    #[tokio::test]
    async fn passed_over_archives_never_reach_the_graph_and_are_settled() {
        let root = pulse();
        let ledger = Arc::new(IngestLedger::open(root.path()));
        let (graph, fake) = fake_graph_with_ledger(Arc::clone(&ledger));
        write_archive(
            root.path(),
            1,
            archive_text("compaction", Some("owner"), "", "x"),
        );
        write_archive(
            root.path(),
            2,
            archive_text("call-ended", Some("guest:c"), "", "x"),
        );
        owner_archive(root.path(), 3);
        write_archive(
            root.path(),
            4,
            archive_text("crash-recovery", Some("owner"), "", "x"),
        );

        assert_eq!(catch_up(&graph, root.path(), true).await, 1);

        assert_eq!(ingested(&fake.calls()), ["ingest conversation-003"]);
        assert_eq!(ledger.state().watermark, 4, "every one is settled");
    }
}
