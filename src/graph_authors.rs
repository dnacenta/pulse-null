//! Who wrote each archive the graph holds episodes of, so a turn recalls
//! only what its sender may see.
//!
//! ```text
//! <pulse>/graph_authors.json   (0600)
//!   {"7":{"class":"owner","session_key":"owner"},"8":{"class":"guest","session_key":"guest:dee"},"9":{"class":"task"}}
//!   key           the log number of the pulse's archive conversation-NNN
//!   class         owner | task | local-peer | guest | peer | untrusted
//!   session_key   the session key in the archive's header, when it has one
//! ```
//!
//! - **Only the pulse's own archives.** The graph also holds episodes of
//!   recall-echo's own archives (its hooks and transcript capture), numbered
//!   on their own and labelled with a CLI session id. An episode counts as
//!   the pulse's archive `N` only when it was ingested under the label the
//!   pulse uses for `N`, [`archive_label`] (`conversation-NNN`, the file stem
//!   every pulse-null version has written and ingested under). Anything
//!   else is never recalled, whatever its log number.
//! - **Recorded at ingest.** The graph service records every archive it
//!   ingests, whichever path sent it (a reset, the TTL cleanup, the
//!   shutdown, a task or research run, a peer dialogue, the boot catch-up),
//!   from the archive's own header, read by the catch-up's classifier
//!   ([`crate::graph_ingest::archive_authorship`]). An archive the caller
//!   sent never to be extracted is never recorded above a guest's class.
//! - **Older episodes on demand.** An episode ingested before this record
//!   existed is classified from its archive's header when recall first
//!   meets it (the first [`crate::graph_ingest::HEADER_BYTES`] of a regular
//!   file only), and the answer is kept. An episode with no log number, or
//!   whose archive is missing or cannot be read, is left out, and its
//!   archive is read again the next time.
//! - **Who sees what.** An owner's turn recalls the owner's sessions, the
//!   pulse's own tasks and research runs, and dialogues with an
//!   authenticated local peer. A guest's or a peer's turn recalls only its
//!   own earlier sessions: episodes whose recorded session key is exactly
//!   its own. Both choose from the same closest candidates of the whole
//!   graph, so on a graph that is mostly the owner's a guest's recall is
//!   often empty.
//! - **The ingest wins.** What an ingest records is never replaced by what
//!   recall read from a header meanwhile.
//! - **Atomic.** Written like the ingest ledger: beside itself under a name
//!   of this process's own (created 0600, a stale one removed), synced,
//!   renamed into place, and the directory synced; never while the record is
//!   locked. A file that cannot be read or parsed is left as it is, with one
//!   WARN, and the record is kept in memory for this boot.

use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::graph_service::{Extraction, Recalled};
use crate::session_key::SessionKey;

/// The record, in the pulse root beside the ingest ledger.
const AUTHORS_FILE: &str = "graph_authors.json";

/// The label the pulse ingests its archive `log_number` under: the file
/// stem of `conversation-NNN.md`, at least three digits.
#[must_use]
pub fn archive_label(log_number: u32) -> String {
    format!("conversation-{log_number:03}")
}

/// Who wrote an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthorClass {
    /// A session with the owner's key.
    Owner,
    /// A scheduled task or a research run: the pulse's own work.
    Task,
    /// A dialogue with an authenticated local peer.
    LocalPeer,
    /// A guest's session.
    Guest,
    /// A peer's `/chat` session.
    Peer,
    /// Anything else: no key, conflicting keys, an unauthenticated peer, an
    /// archive no live path ingests.
    Untrusted,
}

/// An archive's author class and the session key in its header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorship {
    pub class: AuthorClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
}

impl Authorship {
    #[must_use]
    pub fn untrusted() -> Self {
        Self {
            class: AuthorClass::Untrusted,
            session_key: None,
        }
    }

    #[must_use]
    pub fn of(class: AuthorClass, session_key: Option<&str>) -> Self {
        Self {
            class,
            session_key: session_key.map(str::to_string),
        }
    }

    /// Whether the owner's turns may recall it: the owner's sessions, the
    /// pulse's own work, an authenticated local peer.
    #[must_use]
    pub fn trusted(&self) -> bool {
        matches!(
            self.class,
            AuthorClass::Owner | AuthorClass::Task | AuthorClass::LocalPeer
        )
    }

    /// As the ingest's caller sent it: an archive never to be extracted is
    /// never more trusted than a guest's.
    #[must_use]
    pub fn capped(self, extraction: Extraction) -> Self {
        if extraction == Extraction::Never && self.trusted() {
            Self::untrusted()
        } else {
            self
        }
    }
}

/// Whose turn is recalling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Audience {
    Owner,
    /// A guest or a peer, by its session key as stored.
    Own(String),
}

impl Audience {
    #[must_use]
    pub fn of(key: &SessionKey) -> Self {
        if key.is_owner() {
            Self::Owner
        } else {
            Self::Own(key.as_str().to_string())
        }
    }

    fn admits(&self, authorship: &Authorship) -> bool {
        match self {
            Self::Owner => authorship.trusted(),
            Self::Own(key) => authorship.session_key.as_deref() == Some(key.as_str()),
        }
    }
}

/// What the record holds, and whether it may be written this boot.
#[derive(Debug, Default)]
struct Records {
    by_log: BTreeMap<u32, Authorship>,
    writable: bool,
}

/// The pulse's author record. Shared by the graph service, which records at
/// ingest, and turn recall, which reads it and fills it in for older
/// episodes; this process is its only writer.
#[derive(Debug)]
pub struct ArchiveAuthors {
    path: PathBuf,
    /// Where the pulse's session archives are.
    archives: PathBuf,
    records: Mutex<Records>,
    /// Held while the file is written, so writes land in order without
    /// holding `records`.
    writing: Mutex<()>,
}

impl ArchiveAuthors {
    /// The record of the pulse at `root_dir`. A missing file is an empty
    /// record; one that cannot be read or parsed is left as it is, with one
    /// WARN, and kept in memory only.
    pub fn open(root_dir: &Path) -> Self {
        let path = root_dir.join(AUTHORS_FILE);
        let records = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(by_log) => Records {
                    by_log,
                    writable: true,
                },
                Err(e) => unusable(&path, &e.to_string()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Records {
                by_log: BTreeMap::new(),
                writable: true,
            },
            Err(e) => unusable(&path, &e.to_string()),
        };
        // Left by an earlier process that had this one's id and stopped
        // mid-write.
        let _ = std::fs::remove_file(temp_path(&path));
        Self {
            path,
            archives: crate::session::conversations_dir(root_dir),
            records: Mutex::new(records),
            writing: Mutex::new(()),
        }
    }

    /// Record who wrote archive `log_number`.
    pub fn record(&self, log_number: u32, authorship: Authorship) {
        let changed = {
            let mut records = self.lock();
            records.by_log.insert(log_number, authorship.clone()) != Some(authorship)
        };
        if changed {
            self.persist();
        }
    }

    /// Who wrote archive `log_number`, as recorded.
    #[cfg(test)]
    pub(crate) fn recorded(&self, log_number: u32) -> Option<Authorship> {
        self.lock().by_log.get(&log_number).cloned()
    }

    /// The episodes of `found` that `audience` may see, in their order.
    /// Only the pulse's own archives' episodes count ([`own_log`]). Those
    /// with no record are classified from their archive's header and the
    /// answer kept; one whose archive cannot be read is left out. Reads
    /// files: call it off the async workers.
    pub fn admit(&self, found: Vec<Recalled>, audience: &Audience) -> Vec<Recalled> {
        let logs: Vec<Option<u32>> = found.iter().map(own_log).collect();
        let unknown: Vec<u32> = {
            let records = self.lock();
            let mut unknown: Vec<u32> = logs
                .iter()
                .flatten()
                .filter(|log| !records.by_log.contains_key(log))
                .copied()
                .collect();
            unknown.sort_unstable();
            unknown.dedup();
            unknown
        };
        let read: Vec<(u32, Authorship)> = unknown
            .into_iter()
            .filter_map(|log| Some((log, self.read_header(log)?)))
            .collect();
        if learn(&mut self.lock().by_log, read) {
            self.persist();
        }
        let records = self.lock();
        found
            .into_iter()
            .zip(logs)
            .filter(|(_, log)| {
                log.and_then(|log| records.by_log.get(&log))
                    .is_some_and(|authorship| audience.admits(authorship))
            })
            .map(|(item, _)| item)
            .collect()
    }

    /// Who wrote archive `log_number`, from its header: untrusted when it
    /// is not one a live path ingests, `None` when it cannot be read.
    fn read_header(&self, log_number: u32) -> Option<Authorship> {
        let path = self
            .archives
            .join(format!("{}.md", archive_label(log_number)));
        match crate::graph_ingest::read_head(&path) {
            Ok(Some(head)) => Some(
                crate::graph_ingest::archive_authorship(&head)
                    .unwrap_or_else(Authorship::untrusted),
            ),
            Ok(None) | Err(_) => None,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Records> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Write the record as it stands, outside its lock: the snapshot is
    /// taken under the write lock, so the last write is the newest state.
    fn persist(&self) {
        let _writing = self
            .writing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = {
            let records = self.lock();
            if !records.writable {
                return;
            }
            records.by_log.clone()
        };
        if let Err(e) = write_atomically(&self.path, &snapshot) {
            tracing::warn!(
                "graph: cannot write the author record {}: {e}",
                self.path.display()
            );
        }
    }
}

/// Add what headers said for logs with no record yet; a record an ingest
/// made meanwhile wins. Says whether anything was added.
fn learn(by_log: &mut BTreeMap<u32, Authorship>, read: Vec<(u32, Authorship)>) -> bool {
    let mut learned = false;
    for (log, authorship) in read {
        if let Entry::Vacant(slot) = by_log.entry(log) {
            slot.insert(authorship);
            learned = true;
        }
    }
    learned
}

/// The pulse's log number of an episode of one of its own archives: one
/// ingested under [`archive_label`] for its log number. `None` for anything
/// else, recall-echo's own archives included.
fn own_log(item: &Recalled) -> Option<u32> {
    let log = u32::try_from(item.log_number?).ok()?;
    (item.session_id == archive_label(log)).then_some(log)
}

fn unusable(path: &Path, why: &str) -> Records {
    tracing::warn!(
        "graph: the author record {} cannot be used ({why}); it is left as it is and kept in \
         memory this boot, and older episodes are classified from their archives",
        path.display()
    );
    Records::default()
}

/// This process's own temporary file for the record at `path`.
fn temp_path(path: &Path) -> PathBuf {
    path.with_extension(format!("json.{}.tmp", std::process::id()))
}

/// Write `by_log` beside `path` under a name of this process's own, created
/// 0600, sync it, rename it into place and sync the directory. A failed
/// write leaves no temporary file.
fn write_atomically(path: &Path, by_log: &BTreeMap<u32, Authorship>) -> std::io::Result<()> {
    let tmp = temp_path(path);
    let written = write_then_rename(&tmp, path, &serde_json::to_vec(by_log)?);
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn write_then_rename(tmp: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    match path.parent() {
        Some(dir) => std::fs::File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pulse() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(crate::session::conversations_dir(root.path())).unwrap();
        root
    }

    fn write_archive(root: &Path, log: u32, text: &str) {
        let path =
            crate::session::conversations_dir(root).join(format!("conversation-{log:03}.md"));
        std::fs::write(path, text).unwrap();
    }

    /// A session archive as the pulse writes it.
    fn session_archive(trigger: &str, key: &str) -> String {
        format!(
            "---\nlog: 1\ntrigger: {trigger}\nchannel: chat\npulse: \"Echo\"\n\
             session_key: \"{key}\"\nmessage_count: 2\n---\n\n# Conversation\n\nhello\n"
        )
    }

    /// An episode of the pulse's own archive `log`, labelled as the pulse
    /// ingests it.
    fn episode(log: Option<i64>, id: &str) -> Recalled {
        let session_id = log
            .and_then(|log| u32::try_from(log).ok())
            .map(archive_label)
            .unwrap_or_default();
        Recalled {
            score: 0.5,
            log_number: log,
            session_id,
            id: id.to_string(),
            text: id.to_string(),
        }
    }

    /// An episode of one of recall-echo's own archives.
    fn foreign_episode(log: i64, session_id: &str, id: &str) -> Recalled {
        Recalled {
            session_id: session_id.to_string(),
            ..episode(Some(log), id)
        }
    }

    fn ids(items: &[Recalled]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_str()).collect()
    }

    fn owner() -> Authorship {
        Authorship::of(AuthorClass::Owner, Some("owner"))
    }

    #[test]
    fn the_record_round_trips_through_an_atomic_write() {
        let root = pulse();
        let authors = ArchiveAuthors::open(root.path());
        authors.record(7, owner());
        authors.record(8, Authorship::of(AuthorClass::Guest, Some("guest:dee")));
        authors.record(9, Authorship::of(AuthorClass::Task, None));

        let text = std::fs::read_to_string(root.path().join(AUTHORS_FILE)).unwrap();
        assert_eq!(
            text,
            r#"{"7":{"class":"owner","session_key":"owner"},"8":{"class":"guest","session_key":"guest:dee"},"9":{"class":"task"}}"#
        );
        let again = ArchiveAuthors::open(root.path());
        assert_eq!(again.recorded(7), Some(owner()));
        assert_eq!(
            again.recorded(9),
            Some(Authorship::of(AuthorClass::Task, None))
        );
        let leftovers: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// recall-echo's own archives are numbered on their own: a log number
    /// is the pulse's only under the pulse's label.
    #[test]
    fn an_episode_of_another_archive_series_with_the_same_log_is_never_admitted() {
        let root = pulse();
        write_archive(root.path(), 12, &session_archive("session-reset", "owner"));
        let authors = ArchiveAuthors::open(root.path());
        authors.record(13, Authorship::of(AuthorClass::Guest, Some("guest:dee")));
        let found = vec![
            foreign_episode(12, "0b7e5d2c-cli-session", "captured transcript"),
            episode(Some(12), "the pulse's own"),
            foreign_episode(12, "conversation-12", "unpadded name"),
            foreign_episode(13, "0b7e5d2c-cli-session", "captured, guest's number"),
            episode(Some(13), "dee's own"),
        ];

        assert_eq!(
            ids(&authors.admit(found.clone(), &Audience::Owner)),
            ["the pulse's own"]
        );
        assert_eq!(
            ids(&authors.admit(found, &Audience::Own("guest:dee".into()))),
            ["dee's own"]
        );
    }

    #[test]
    fn the_label_is_the_file_stem_the_pulse_writes() {
        assert_eq!(archive_label(7), "conversation-007");
        assert_eq!(archive_label(42), "conversation-042");
        assert_eq!(archive_label(1234), "conversation-1234");
    }

    /// What an ingest recorded is never replaced by a header read that
    /// raced it.
    #[test]
    fn a_header_read_never_replaces_what_an_ingest_recorded() {
        let mut by_log = BTreeMap::from([(7, Authorship::untrusted())]);
        let learned = learn(
            &mut by_log,
            vec![(7, owner()), (8, Authorship::of(AuthorClass::Task, None))],
        );
        assert!(learned);
        assert_eq!(by_log.get(&7), Some(&Authorship::untrusted()));
        assert_eq!(
            by_log.get(&8),
            Some(&Authorship::of(AuthorClass::Task, None))
        );
        assert!(!learn(&mut by_log, vec![(7, owner())]), "nothing new");
    }

    #[test]
    fn the_record_is_private_and_a_stale_temporary_file_is_removed() {
        use std::os::unix::fs::PermissionsExt;
        let root = pulse();
        let stale = temp_path(&root.path().join(AUTHORS_FILE));
        std::fs::write(&stale, "half a write").unwrap();

        let authors = ArchiveAuthors::open(root.path());
        assert!(!stale.exists(), "removed at open");
        authors.record(1, owner());

        let mode = std::fs::metadata(root.path().join(AUTHORS_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!stale.exists());
    }

    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let root = pulse();
        let path = root.path().join(AUTHORS_FILE);
        std::fs::create_dir(&path).unwrap();
        assert!(write_atomically(&path, &BTreeMap::from([(1, owner())])).is_err());
        assert!(!temp_path(&path).exists());
    }

    #[test]
    fn an_unusable_record_is_left_as_it_is_and_kept_in_memory() {
        let root = pulse();
        let path = root.path().join(AUTHORS_FILE);
        std::fs::write(&path, "not json").unwrap();

        let authors = ArchiveAuthors::open(root.path());
        authors.record(1, owner());

        assert_eq!(authors.recorded(1), Some(owner()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
    }

    #[test]
    fn an_archive_never_to_extract_is_never_recorded_above_a_guest() {
        for class in [
            AuthorClass::Owner,
            AuthorClass::Task,
            AuthorClass::LocalPeer,
        ] {
            let capped = Authorship::of(class, Some("owner")).capped(Extraction::Never);
            assert_eq!(capped, Authorship::untrusted(), "{class:?}");
        }
        let guest = Authorship::of(AuthorClass::Guest, Some("guest:dee"));
        assert_eq!(guest.clone().capped(Extraction::Never), guest);
        assert_eq!(owner().capped(Extraction::Now), owner());
        assert_eq!(owner().capped(Extraction::Later), owner());
    }

    #[test]
    fn the_owner_sees_owner_task_and_local_peer_episodes_only() {
        let root = pulse();
        let authors = ArchiveAuthors::open(root.path());
        let classes = [
            (1, Authorship::of(AuthorClass::Owner, Some("owner"))),
            (2, Authorship::of(AuthorClass::Task, None)),
            (3, Authorship::of(AuthorClass::LocalPeer, None)),
            (4, Authorship::of(AuthorClass::Guest, Some("guest:dee"))),
            (5, Authorship::of(AuthorClass::Peer, Some("peer:nova"))),
            (6, Authorship::untrusted()),
        ];
        for (log, authorship) in classes {
            authors.record(log, authorship);
        }
        let found: Vec<Recalled> = (1..=6)
            .map(|log| episode(Some(log), &format!("e{log}")))
            .collect();

        let owner = authors.admit(found.clone(), &Audience::Owner);
        assert_eq!(ids(&owner), ["e1", "e2", "e3"]);

        let dee = authors.admit(
            found.clone(),
            &Audience::of(&SessionKey::from_stored("guest:dee")),
        );
        assert_eq!(ids(&dee), ["e4"]);
        let nova = authors.admit(found.clone(), &Audience::of(&SessionKey::peer("nova")));
        assert_eq!(ids(&nova), ["e5"], "a peer too sees only its own sessions");
        let other = authors.admit(found, &Audience::Own("guest:someone-else".into()));
        assert!(other.is_empty());
    }

    #[test]
    fn a_guest_key_must_match_exactly() {
        let root = pulse();
        let authors = ArchiveAuthors::open(root.path());
        authors.record(1, Authorship::of(AuthorClass::Guest, Some("guest:dee")));
        let found = vec![episode(Some(1), "e1")];
        for near in ["guest:Dee", "guest:dee ", "guest:de", "dee"] {
            assert!(
                authors
                    .admit(found.clone(), &Audience::Own(near.into()))
                    .is_empty(),
                "{near:?}"
            );
        }
    }

    #[test]
    fn an_episode_without_a_log_number_or_a_readable_archive_is_left_out() {
        let root = pulse();
        let authors = ArchiveAuthors::open(root.path());
        let archive_dir = crate::session::conversations_dir(root.path());
        std::fs::create_dir(archive_dir.join("conversation-004.md")).unwrap();
        let elsewhere = root.path().join("elsewhere.md");
        std::fs::write(&elsewhere, session_archive("session-reset", "owner")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, archive_dir.join("conversation-005.md")).unwrap();
        let found = vec![
            episode(None, "no log"),
            episode(Some(-1), "negative log"),
            episode(Some(3), "missing archive"),
            episode(Some(4), "a directory"),
            episode(Some(5), "a link"),
        ];

        assert!(authors.admit(found, &Audience::Owner).is_empty());
        assert_eq!(authors.recorded(3), None, "read again next time");
        assert!(!root.path().join(AUTHORS_FILE).exists(), "nothing learned");
    }

    #[test]
    fn an_older_archive_is_classified_from_its_header_once_and_kept() {
        let root = pulse();
        write_archive(root.path(), 7, &session_archive("session-reset", "owner"));
        write_archive(
            root.path(),
            8,
            &session_archive("session-expired", "guest:dee"),
        );
        write_archive(
            root.path(),
            9,
            "---\nlog: 9\nsession_id: \"abc\"\n---\n\nhook archive\n",
        );
        let authors = ArchiveAuthors::open(root.path());
        let found = vec![
            episode(Some(7), "owner"),
            episode(Some(8), "guest"),
            episode(Some(9), "no trigger"),
        ];

        assert_eq!(
            ids(&authors.admit(found.clone(), &Audience::Owner)),
            ["owner"]
        );
        assert_eq!(authors.recorded(7), Some(owner()));
        assert_eq!(
            authors.recorded(8),
            Some(Authorship::of(AuthorClass::Guest, Some("guest:dee")))
        );
        assert_eq!(authors.recorded(9), Some(Authorship::untrusted()));

        // Kept: the archives are not read again, and the answer survives.
        for log in 7..=9 {
            std::fs::remove_file(
                crate::session::conversations_dir(root.path())
                    .join(format!("conversation-{log:03}.md")),
            )
            .unwrap();
        }
        let again = ArchiveAuthors::open(root.path());
        assert_eq!(
            ids(&again.admit(found, &Audience::Own("guest:dee".into()))),
            ["guest"]
        );
    }
}
