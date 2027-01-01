//! The archive on disk (PLAN §4): the folder scrollback owns, holding the stored bytes and the
//! catalogue. [`layout`] says where things are, [`segment`] writes and reads the stored bytes,
//! [`disk`] gets files into place and durable, [`verify`] re-hashes everything against the
//! catalogue, [`items`] hands a session's archived items to its provider's parser, and [`export`]
//! writes them out for the owner.
//!
//! What keeps archived bytes safe (PLAN §2.3):
//! - a segment is a new file, written whole before the catalogue records it, and it is moved
//!   into place with a move that fails if a file is already there ([`Archive::store`]), so the
//!   file system itself refuses to replace one;
//! - nothing here deletes a file under `files/` but [`Archive::delete_for_good`], which
//!   removes, by name, the files the catalogue recorded for the items of a session the owner
//!   deleted, and none is ever moved without being looked at. A file the catalogue doesn't
//!   record (a store that was interrupted between the move
//!   and the commit, or a catalogue restored from an older backup) stays where it is until a
//!   segment is to be placed there. If it holds the very bytes being placed, it is kept and
//!   recorded; if not, it is set aside in `orphans/`. [`Archive::verify`] reports all there
//!   are, and [`Archive::set_aside_uncatalogued`] sets them aside when the owner asks;
//! - a catalogue is only ever used with the archive it was made for: the archive's id is in
//!   `archive.json` and in the catalogue, an archive whose catalogue is missing or another's
//!   is not opened, and one is not created over a folder that holds a catalogue or files.

mod delete;
pub(crate) mod disk;
mod export;
mod items;
mod kin;
mod layout;
mod relocate;
mod segment;
mod stats;
mod verify;

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::catalogue::{self, Catalogue, CatalogueError, Commit, Recorded, Stored, Target};
use crate::hash::Hash;
use crate::location::LocationId;
use crate::search::{SearchError, SearchIndex};

pub use delete::{Deleted, Unscrubbed};
pub use disk::{Disk, Lack};
pub use disk::{plain, write_durably};
pub use export::{ExportError, Exported, Resumable, Resume, RunAt};
pub use items::{ArchivedSession, Pinned};
pub use kin::KinMemo;
pub(crate) use layout::item_folder;
pub use relocate::{
    Cleared, MARKER, Move, MoveError, MovePlan, MoveProgress, MoveStage, Refusal, clear_move,
    forget_marker, volume_of,
};
pub use segment::{Problem, SEGMENT_BYTES, SegmentCache, VersionReader};
pub(crate) use segment::{RangeWriter, Sealed};
pub use stats::{
    ArchiveStats, Holds, id_in, on_network, open_or_make, resolved, synced_by, what_is_in,
};
pub(crate) use verify::LAST_VERIFY_VERSION;
pub use verify::{
    Damage, DamageKind, DamageRecord, KEPT_DAMAGES, LastVerify, Unread, VerifyProgress,
    VerifyReport,
};

/// The layout this build writes, in `archive.json`.
const FORMAT: u32 = 1;

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("could not {action} {}: {source}", .path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The folder has no `archive.json`. One is never created in its place silently (PLAN §4.4).
    #[error("{} holds no archive", .0.display())]
    NotAnArchive(PathBuf),
    #[error("{} already holds an archive", .0.display())]
    AlreadyAnArchive(PathBuf),
    /// The folder has no `archive.json` but holds an archive's catalogue or files. It is not
    /// taken for the place of a new archive.
    #[error(
        "{} holds the catalogue or the files of an archive without its archive.json; a new \
         archive is not created over them",
        .0.display()
    )]
    HoldsAnArchivesFiles(PathBuf),
    #[error("the archive at {} is open in another scrollback", .0.display())]
    Locked(PathBuf),
    #[error("{} is not an archive's manifest: {source}", .path.display())]
    Manifest {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error(
        "the archive at {} was made by a newer scrollback (format {found}; this one reads {FORMAT})",
        .dir.display()
    )]
    NewerFormat { dir: PathBuf, found: u32 },
    /// The archive's catalogue is gone. A new one is not started in its place: that would make
    /// everything archived look unknown.
    #[error(
        "the archive at {} has lost its catalogue.{}",
        .dir.display(),
        match .newest_backup {
            Some(backup) => format!(" The newest backup of it is {}.", backup.display()),
            None => " There is no backup of it.".to_string(),
        }
    )]
    CatalogueMissing {
        dir: PathBuf,
        newest_backup: Option<PathBuf>,
    },
    /// The catalogue in the archive's folder was made for another archive, or for none.
    #[error(
        "the catalogue in {} is not this archive's (the archive is {archive}; the catalogue is {})",
        .dir.display(),
        .catalogue.as_deref().unwrap_or("no archive's")
    )]
    AnothersCatalogue {
        dir: PathBuf,
        archive: String,
        catalogue: Option<String>,
    },
    /// A segment was about to be stored where the catalogue already records one.
    #[error("{} is already archived and is never overwritten", .0.display())]
    SegmentExists(PathBuf),
    /// The catalogue records nothing while `files/` holds files: it is this archive's from
    /// before its first sync, back from a backup. Setting aside what it doesn't record would
    /// empty the archive.
    #[error(
        "the catalogue of {} records nothing, so nothing under its files/ is set aside",
        .0.display()
    )]
    NothingRecorded(PathBuf),
    #[error("version {0} is not in the catalogue")]
    UnknownVersion(i64),
    #[error("verify was cancelled")]
    Cancelled,
    /// A session is not deleted for good, nor its tombstone put back, while its location is
    /// being synced.
    #[error("location {0} is being synced")]
    Syncing(LocationId),
    /// An archive is not made inside another, nor around one (PLAN §4.4): opening the outer
    /// would empty the inner's `tmp/`, and a sync of either could reach the other's files.
    #[error("{} is inside the archive in {}, or holds one", .dir.display(), .other.display())]
    Nested { dir: PathBuf, other: PathBuf },
    /// The folder is on a network file system, which SQLite's write-ahead log isn't safe on
    /// (PLAN §4.4): no archive is opened or made there by choosing it.
    #[error("{} is on a network drive", .0.display())]
    OnNetwork(PathBuf),
    #[error(transparent)]
    Catalogue(#[from] CatalogueError),
    #[error(transparent)]
    Search(#[from] SearchError),
}

type Result<T, E = ArchiveError> = std::result::Result<T, E>;

fn io_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> ArchiveError {
    let path = path.to_path_buf();
    move |source| ArchiveError::Io {
        action,
        path,
        source,
    }
}

/// `archive.json`.
#[derive(Serialize, Deserialize)]
struct Manifest {
    format: u32,
    id: String,
    /// Unix milliseconds.
    created: i64,
}

/// An item's `source.json`: enough to say what its folder holds without the catalogue.
#[derive(Serialize)]
struct SourceManifest<'a> {
    provider: &'a str,
    location: &'a str,
    key: &'a str,
}

/// An open archive. Only one can be open on a folder at a time (PLAN §4.4): the lock is held
/// until this is dropped.
#[derive(Debug)]
pub struct Archive {
    dir: PathBuf,
    id: String,
    catalogue: Catalogue,
    /// The search text, in a database of its own (`crate::search`), once it is first wanted
    /// and could be opened: a derived file never stops, nor slows, the archive opening
    /// ([`Archive::search_index`]).
    search: Arc<Mutex<Option<Arc<SearchIndex>>>>,
    /// The locations a sync is running on.
    syncing: Mutex<HashSet<LocationId>>,
    /// Held shared from a segment's move into place until its commit, and exclusively by
    /// whoever has to tell the files the catalogue doesn't record from those it is about to,
    /// or removes a deleted item's.
    placing: Arc<RwLock<()>>,
    /// The background removal of deleted items' files ([`delete`]).
    removals: Arc<delete::Removals>,
    /// Held by the index that takes the backlog ([`Archive::backlog`]).
    backlog: Mutex<()>,
    _lock: File,
}

impl Drop for Archive {
    /// Stops the background removal before its next item, and waits for it: what is left
    /// is the next start's.
    fn drop(&mut self) {
        self.removals.stop();
    }
}

impl Archive {
    /// Creates an archive in `dir`, which is made if missing and must not hold one already,
    /// nor what is left of one.
    pub fn create(dir: &Path) -> Result<Self> {
        let dir = &absolute(dir)?;
        let manifest_path = dir.join(layout::MANIFEST);
        /* The refusals that look at the folder alone come first: what is left of an archive
        is refused without walking its files. */
        let refusal = |dir: &Path| {
            if manifest_path.exists() {
                return Some(ArchiveError::AlreadyAnArchive(dir.to_path_buf()));
            }
            fs::read_dir(dir.join(layout::FILES))
                .is_ok_and(|mut entries| entries.next().is_some())
                .then(|| ArchiveError::HoldsAnArchivesFiles(dir.to_path_buf()))
        };
        if let Some(refused) = refusal(dir) {
            return Err(refused);
        }
        if let Some(other) = stats::archive_around(dir).or_else(|| stats::archive_within(dir)) {
            return Err(ArchiveError::Nested {
                dir: dir.to_path_buf(),
                other,
            });
        }
        fs::create_dir_all(dir).map_err(io_error("create", dir))?;
        let lock = lock(dir)?;
        /* Again under the lock: another scrollback may have made one meanwhile. */
        if let Some(refused) = refusal(dir) {
            return Err(refused);
        }
        let (catalogue, tmp) = Self::prepare(dir)?;
        /* A catalogue that is here already is what a create that was cut short left, with
        nothing in it, or it is an archive's. */
        if catalogue.has_locations()? {
            return Err(ArchiveError::HoldsAnArchivesFiles(dir.to_path_buf()));
        }
        let id = match catalogue.archive_id()? {
            Some(id) => id,
            None => {
                let id = uuid::Uuid::new_v4().simple().to_string();
                catalogue.set_archive_id(&id)?;
                id
            }
        };
        /* The manifest comes last: it is what says the folder holds an archive, catalogue
        included. */
        let json = serde_json::to_vec_pretty(&Manifest {
            format: FORMAT,
            id: id.clone(),
            created: catalogue::now_ms(),
        })
        .expect("a struct of numbers and text always serializes");
        disk::write_new(&tmp, &manifest_path, &json)
            .and_then(|()| disk::push_dir(dir))
            .and_then(|()| disk::settle(dir))
            .map_err(io_error("write", &manifest_path))?;
        Self::opened(dir, lock, id, catalogue)
    }

    /// Opens the archive in `dir`. A folder without one is [`ArchiveError::NotAnArchive`]; an
    /// archive without its catalogue, or with another's, is not opened either.
    pub fn open(dir: &Path) -> Result<Self> {
        let dir = &absolute(dir)?;
        let manifest_path = dir.join(layout::MANIFEST);
        /* Only a folder that says it has no manifest has none: one that can't be read may
        hold an archive, and is not taken for a place to make one. */
        match fs::metadata(&manifest_path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(ArchiveError::NotAnArchive(dir.to_path_buf())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ArchiveError::NotAnArchive(dir.to_path_buf()));
            }
            Err(error) => return Err(io_error("read", &manifest_path)(error)),
        }
        let archive = Self::open_locked(dir, lock(dir)?)?;
        /* What a delete for good left to remove, and then today's backup, which so holds no
        removal still to do; in the background, as nothing else waits for them. */
        archive.start_removals(true);
        Ok(archive)
    }

    /// Opens the archive in `dir`, absolute and holding an `archive.json`, whose `lock` is
    /// held already, and starts nothing in the background: [`Archive::open`], and a move
    /// opening its copy (`relocate`).
    fn open_locked(dir: &Path, lock: File) -> Result<Self> {
        let manifest_path = dir.join(layout::MANIFEST);
        if !dir.join(catalogue::DATABASE).is_file() {
            return Err(ArchiveError::CatalogueMissing {
                dir: dir.to_path_buf(),
                newest_backup: catalogue::newest_backup(dir),
            });
        }
        let json = fs::read(&manifest_path).map_err(io_error("read", &manifest_path))?;
        let manifest: Manifest =
            serde_json::from_slice(&json).map_err(|source| ArchiveError::Manifest {
                path: manifest_path,
                source,
            })?;
        if manifest.format > FORMAT {
            return Err(ArchiveError::NewerFormat {
                dir: dir.to_path_buf(),
                found: manifest.format,
            });
        }
        let (catalogue, _) = Self::prepare(dir)?;
        let owner = catalogue.archive_id()?;
        if owner.as_deref() != Some(&manifest.id) {
            return Err(ArchiveError::AnothersCatalogue {
                dir: dir.to_path_buf(),
                archive: manifest.id,
                catalogue: owner,
            });
        }
        let archive = Self::opened(dir, lock, manifest.id, catalogue)?;
        /* A search index that is gone holds no session's text. */
        if !dir.join(crate::search::SEARCH_DATABASE).exists() {
            archive.catalogue.none_searchable()?;
        }
        Ok(archive)
    }

    /// What every start does, once the lock is held: makes sure the archive's folders are
    /// there, empties `tmp/` and opens the catalogue. Returns the catalogue and `tmp/`.
    fn prepare(dir: &Path) -> Result<(Catalogue, PathBuf)> {
        let tmp = dir.join(layout::TMP);
        for sub in [&tmp, &dir.join(layout::FILES)] {
            fs::create_dir_all(sub).map_err(io_error("create", sub))?;
        }
        for entry in fs::read_dir(&tmp).map_err(io_error("list", &tmp))? {
            let path = entry.map_err(io_error("list", &tmp))?.path();
            let removed = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            /* A leftover another program holds open is no reason not to start. */
            if let Err(error) = removed {
                log::warn!("could not remove {}: {error}", path.display());
            }
        }
        Ok((Catalogue::open(dir)?, tmp))
    }

    fn opened(dir: &Path, lock: File, id: String, catalogue: Catalogue) -> Result<Self> {
        Ok(Self {
            dir: dir.to_path_buf(),
            id,
            catalogue,
            search: Arc::default(),
            syncing: Mutex::default(),
            placing: Arc::default(),
            removals: Arc::default(),
            backlog: Mutex::default(),
            _lock: lock,
        })
    }

    /**
     * Leave to take the index's backlog (PLAN §7.5): the rows another version of the parser
     * or of the index made, and the text not yet of its rows. One index takes it at a time, so
     * no two parse the same sessions for it; `wait` waits for leave (the index of every
     * location, which is what takes it), else none is given while another index has it.
     */
    pub(crate) fn backlog(&self, wait: bool) -> Option<MutexGuard<'_, ()>> {
        if wait {
            return Some(self.backlog.lock().unwrap_or_else(PoisonError::into_inner));
        }
        match self.backlog.try_lock() {
            Ok(held) => Some(held),
            Err(std::sync::TryLockError::Poisoned(held)) => Some(held.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// The search text (`crate::search`), opened now if it was not before ([`open_search`]).
    pub(crate) fn search_index(&self) -> Result<Arc<SearchIndex>, SearchError> {
        open_search(&self.dir, &self.search, &self.catalogue)
    }

    /// The search text, if it was opened already: opening it costs a check of the whole file.
    pub(crate) fn search_index_if_open(&self) -> Option<Arc<SearchIndex>> {
        self.search
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The id written when the archive was created (PLAN §2.1).
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn catalogue(&self) -> &Catalogue {
        &self.catalogue
    }

    /// The archive's folder for work in flight. What is left in it is removed at the next start.
    pub(crate) fn tmp(&self) -> PathBuf {
        self.dir.join(layout::TMP)
    }

    /// The content of a version, read from its segments in order and checked against the
    /// catalogue as it is read.
    pub fn read_version(&self, version: i64) -> Result<VersionReader> {
        self.read_version_from(version, 0)
    }

    /// The content of a version from its byte `offset` on. Only the segment that holds that
    /// byte and the ones after it are read; each is checked as [`Archive::read_version`] does.
    pub fn read_version_from(&self, version: i64, offset: u64) -> Result<VersionReader> {
        self.read_version_cached(version, offset, None)
    }

    /// [`Archive::read_version_from`], keeping the segments it decodes in `cache` and taking
    /// those already there from it.
    pub(crate) fn read_version_cached(
        &self,
        version: i64,
        offset: u64,
        cache: Option<Arc<SegmentCache>>,
    ) -> Result<VersionReader> {
        let stored = self
            .catalogue
            .stored_version(version)?
            .ok_or(ArchiveError::UnknownVersion(version))?;
        Ok(self.reader(stored, offset, cache))
    }

    fn reader(
        &self,
        stored: Stored,
        start: u64,
        cache: Option<Arc<SegmentCache>>,
    ) -> VersionReader {
        VersionReader::new(
            self.dir
                .join(layout::item_dir(
                    &stored.location,
                    &stored.provider,
                    &stored.folder,
                ))
                .join(layout::version_dir(stored.version.number)),
            stored.segments,
            stored.version.length,
            stored.version.hash,
            start,
            cache,
        )
    }

    /// Marks `location` as being synced until the guard is dropped; `None` while it already is
    /// (PLAN §5: one location runs one pass at a time).
    pub(crate) fn begin_sync(&self, location: &LocationId) -> Option<SyncGuard<'_>> {
        self.syncing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(location.clone())
            .then(|| SyncGuard {
                archive: self,
                location: location.clone(),
            })
    }

    /// A range of a version to fill, starting at `offset` of the version, in `tmp/`.
    pub(crate) fn range_writer(&self, offset: u64) -> RangeWriter {
        RangeWriter::new(self.tmp(), offset)
    }

    /**
     * Stores a batch (PLAN §4.1): for each commit, puts its item on disk, with its folder, its
     * `source.json` and the range's segments in their places; makes all of it durable; and only
     * then commits all of them to the catalogue in one transaction. Returns, for each, whether
     * a version it starts is held back; or, for one whose files could not be put in their
     * places (a file left there that another program holds, say), why: nothing of that one is
     * recorded, and the others are stored all the same.
     *
     * A file already where one goes is one the catalogue never recorded: it is what a store
     * that was interrupted before its commit leaves. When it holds the very bytes that are
     * being placed, it stays and is recorded now, so a pass that takes up where another was
     * killed moves nothing. When it holds anything else, or is no file, it is set aside, and
     * so is what sits where one of the item's folders goes. A segment the catalogue does
     * record is never touched: [`ArchiveError::SegmentExists`]. An item's `source.json` says
     * only what the catalogue says too, so one that is not what it should be is set aside and
     * written again.
     */
    pub(crate) fn store(&self, batch: Vec<(Commit<'_>, Vec<Sealed>)>) -> Result<Vec<Result<bool>>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let _placing = self.placing.read().unwrap_or_else(PoisonError::into_inner);
        /* The folders whose entries this batch relies on, each pushed once, at the end: an
        item's folder and the ones it is in, whether this store made them or an earlier one
        that never got as far as its flush. */
        let mut folders = BTreeSet::new();
        let mut commits = Vec::new();
        let mut unplaced = Vec::new();
        for (commit, segments) in batch {
            /* The folders of an item that is not placed are not this batch's to flush. */
            let mut its_folders = BTreeSet::new();
            match self.put(&commit, segments, &mut its_folders) {
                Ok(segments) => {
                    folders.append(&mut its_folders);
                    commits.push(Recorded { commit, segments });
                    unplaced.push(None);
                }
                /* The file system's refusal is this item's alone. */
                Err(error @ ArchiveError::Io { .. }) => unplaced.push(Some(error)),
                Err(error) => return Err(error),
            }
        }
        let files = self.dir.join(layout::FILES);
        folders
            .iter()
            .try_for_each(|folder| disk::push_dir(folder))
            .and_then(|()| disk::settle(&files))
            .map_err(io_error("flush", &files))?;
        let mut held_back = self.catalogue.commit(&commits)?.into_iter();
        Ok(unplaced
            .into_iter()
            .map(|unplaced| match unplaced {
                Some(error) => Err(error),
                None => Ok(held_back.next().unwrap_or(false)),
            })
            .collect())
    }

    /// Puts one commit's item on disk: its folder, its `source.json` and the range's
    /// `segments`, each in its place ([`Archive::store`]). `folders` gains the folders whose
    /// entries that relies on. Returns the segments as the catalogue records them.
    fn put(
        &self,
        commit: &Commit<'_>,
        segments: Vec<Sealed>,
        folders: &mut BTreeSet<PathBuf>,
    ) -> Result<Vec<(u64, u64, Hash)>> {
        let folder = item_folder(&commit.scanned.key);
        let item = layout::item_dir(commit.location, commit.provider, &folder);
        let item_dir = self.dir.join(&item);
        self.make_folder(&item)?;
        folders.extend(
            item.ancestors()
                .take_while(|folder| !folder.as_os_str().is_empty())
                .map(|folder| self.dir.join(folder)),
        );
        let json = serde_json::to_vec_pretty(&SourceManifest {
            provider: commit.provider,
            location: commit.location.as_str(),
            key: &commit.scanned.key,
        })
        .expect("a struct of text always serializes");
        let source = item.join(layout::SOURCE);
        /* An item that is recorded has had its `source.json` made durable. Before that,
        one that is there goes through `place` like a segment, which also sets aside one
        that is not this. */
        if matches!(commit.target, Target::NewItem)
            || !fs::read(self.dir.join(&source)).is_ok_and(|existing| existing == json)
        {
            let file = disk::new_file(&self.tmp(), &json).map_err(io_error("write", &item_dir))?;
            self.place(file, &source, || Ok(false))?;
        }

        let version = item.join(layout::version_dir(commit.number));
        let mut placed = Vec::new();
        for sealed in segments {
            self.make_folder(&version)?;
            folders.insert(self.dir.join(&version));
            self.place(
                sealed.file,
                &version.join(layout::segment_file(sealed.offset)),
                || {
                    Ok(self.catalogue.has_segment(
                        commit.location,
                        commit.provider,
                        &folder,
                        commit.number,
                        sealed.offset,
                    )?)
                },
            )?;
            placed.push((sealed.offset, sealed.length, sealed.hash));
        }
        Ok(placed)
    }

    /// Moves the whole, pushed `file` from `tmp/` to `relative` (to the archive, under
    /// `files/`), which nothing is ever replaced at ([`Archive::store`]). `recorded` says
    /// whether the catalogue records a file there.
    fn place(
        &self,
        mut file: tempfile::TempPath,
        relative: &Path,
        recorded: impl Fn() -> Result<bool>,
    ) -> Result<()> {
        let to = self.dir.join(relative);
        /* The move refuses to replace a file, so nothing here can overwrite one. */
        while let Err((error, unplaced)) = disk::place(file, &to) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(io_error("store", &to)(error));
            }
            if recorded()? {
                return Err(ArchiveError::SegmentExists(to));
            }
            if disk::same_file(&unplaced, &to).map_err(io_error("read", &unplaced))? {
                /* Whoever left it may have been stopped before making it durable. */
                return disk::push_at(&to).map_err(io_error("flush", &to));
            }
            self.set_aside(relative)?;
            file = unplaced;
        }
        Ok(())
    }

    /// Makes the folder `relative` (to the archive, under `files/`) and the ones it is in. What
    /// sits where one of them goes and is no folder is set aside: the catalogue records
    /// nothing there.
    fn make_folder(&self, relative: &Path) -> Result<()> {
        let dir = self.dir.join(relative);
        if fs::create_dir_all(&dir).is_ok() {
            return Ok(());
        }
        let in_the_way = relative.ancestors().find(|ancestor| {
            let path = self.dir.join(ancestor);
            fs::symlink_metadata(&path).is_ok() && !path.is_dir()
        });
        if let Some(in_the_way) = in_the_way {
            self.set_aside(in_the_way)?;
        }
        fs::create_dir_all(&dir).map_err(io_error("create", &dir))
    }

    /// Moves the file or folder at `relative` (to the archive, under `files/`) to the same path
    /// under `orphans/`, or as near to it as is free.
    fn set_aside(&self, relative: &Path) -> Result<()> {
        let from = self.dir.join(relative);
        let mut to = self.dir.join(layout::ORPHANS);
        let mut names = relative.iter().peekable();
        while let Some(name) = names.next() {
            /* Never onto something set aside earlier: its name is taken, and so is, for a
            folder on the way, the name of anything that is no folder. */
            let last = names.peek().is_none();
            let mut next = to.join(name);
            let mut again = 0;
            while fs::symlink_metadata(&next).is_ok_and(|taken| last || !taken.is_dir()) {
                again += 1;
                let mut numbered = name.to_owned();
                numbered.push(format!(".{again}"));
                next = to.join(numbered);
            }
            to = next;
        }
        if let Some(dir) = to.parent() {
            fs::create_dir_all(dir).map_err(io_error("create", dir))?;
        }
        fs::rename(&from, &to).map_err(io_error("set aside", &from))
    }

    /**
     * Sets aside, in `orphans/`, everything under `files/` that the catalogue doesn't account
     * for: what [`Archive::verify`] reports as uncatalogued. Nothing does this unasked. Returns
     * the paths that were moved, relative to the archive. One that can't be moved (a file
     * another program holds) stays where it is.
     */
    pub fn set_aside_uncatalogued(&self) -> Result<Vec<PathBuf>> {
        /* No segment is between its place and its commit while this looks and moves. */
        let _quiet = self.placing.write().unwrap_or_else(PoisonError::into_inner);
        let uncatalogued = self.uncatalogued(
            &self.accounted(&self.catalogue.stored()?)?,
            &self.removing()?,
        )?;
        if !uncatalogued.is_empty() && !self.catalogue.has_items()? {
            return Err(ArchiveError::NothingRecorded(self.dir.clone()));
        }
        let mut moved = Vec::new();
        for relative in uncatalogued {
            match self.set_aside(&relative) {
                Ok(()) => moved.push(relative),
                Err(error) => log::warn!("{error}"),
            }
        }
        Ok(moved)
    }

    /// Every path under `files/`, relative to the archive, that is not among `accounted`
    /// ([`accounted`]), but what is in the folders of deleted items still to be removed,
    /// `removing`. A folder that is not is one path, whatever it holds.
    fn uncatalogued(
        &self,
        accounted: &HashSet<PathBuf>,
        removing: &HashSet<PathBuf>,
    ) -> Result<Vec<PathBuf>> {
        let mut uncatalogued = Vec::new();
        let mut folders = vec![PathBuf::from(layout::FILES)];
        while let Some(folder) = folders.pop() {
            let dir = self.dir.join(&folder);
            for entry in fs::read_dir(&dir).map_err(io_error("list", &dir))? {
                let entry = entry.map_err(io_error("list", &dir))?;
                let path = folder.join(entry.file_name());
                let is_dir = entry.file_type().map_err(io_error("list", &dir))?.is_dir();
                if accounted.contains(&path) {
                    if is_dir && !removing.contains(&path) {
                        folders.push(path);
                    }
                } else if !is_dir || holds_files(&self.dir.join(&path)) {
                    uncatalogued.push(path);
                }
            }
        }
        Ok(uncatalogued)
    }
}

/**
 * The search text of the archive in `dir` (`crate::search`), from `slot` once it is open, and
 * opened into it if it is not; or why it can't be, which is also said in the log. One opened
 * anew holds no session's text, which the catalogue is told.
 */
fn open_search(
    dir: &Path,
    slot: &Mutex<Option<Arc<SearchIndex>>>,
    catalogue: &Catalogue,
) -> Result<Arc<SearchIndex>, SearchError> {
    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(search) = &*slot {
        return Ok(Arc::clone(search));
    }
    let (search, anew) = SearchIndex::open(dir).map_err(|error| {
        log::warn!("search is not available: {error}");
        match error {
            SearchError::Unavailable(_) => error,
            error => SearchError::Unavailable(error.to_string()),
        }
    })?;
    if anew {
        catalogue.none_searchable()?;
    } else {
        /* A row says its text is searchable only when the text is there: the two are written
        to two files, and a crash between could leave one without the other. */
        let unflagged = catalogue.unflag_without(&search.docs()?)?;
        if unflagged > 0 {
            log::warn!("{unflagged} sessions' text was not searchable as their rows said");
        }
    }
    let search = Arc::new(search);
    *slot = Some(Arc::clone(&search));
    Ok(search)
}

/// The paths under `files/`, relative to the archive, that `stored` accounts for: the folders
/// of its items and the folders those are in, their `source.json`, their versions' folders and
/// their segments, each under exactly the name the layout gives it.
fn accounted(stored: &[Stored]) -> HashSet<PathBuf> {
    let mut accounted = HashSet::new();
    for stored in stored {
        let item = layout::item_dir(&stored.location, &stored.provider, &stored.folder);
        if accounted.insert(item.clone()) {
            accounted.extend(item.ancestors().skip(1).map(Path::to_path_buf));
            accounted.insert(item.join(layout::SOURCE));
        }
        if !stored.segments.is_empty() {
            let version = item.join(layout::version_dir(stored.version.number));
            accounted.extend(
                stored
                    .segments
                    .iter()
                    .map(|segment| version.join(layout::segment_file(segment.offset))),
            );
            accounted.insert(version);
        }
    }
    accounted
}

/// Whether the folder `dir` holds a file, however deep: an empty folder is nothing to report.
fn holds_files(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_type()
                .is_ok_and(|kind| !kind.is_dir() || holds_files(&entry.path()))
        })
    })
}

/// `dir` as an absolute path: the archive stays the folder it was opened on wherever the
/// process's working directory goes, and the catalogue's own reads of its database, which name
/// it by a `file:` URI, need the whole path.
fn absolute(dir: &Path) -> Result<PathBuf> {
    std::path::absolute(dir).map_err(io_error("resolve", dir))
}

/**
 * Takes the archive's lock, which lasts as long as the returned file is open.
 *
 * The file is not passed on to the programs this process starts (it is opened close-on-exec,
 * and on Windows as a handle that is not inherited), so a long-lived `ssh` or `wsl.exe` never
 * holds the lock. On Unix a child that is just being started still has the file open for the
 * instant before its program runs, though, and with it a lock that an archive closed a
 * moment ago held. So a lock that is taken is tried again for a moment before the archive is
 * said to be open elsewhere.
 */
fn lock(dir: &Path) -> Result<File> {
    /* How often, and how long apart, a lock that is taken is tried again. */
    const TRIES: u32 = 25;
    const APART: Duration = Duration::from_millis(10);
    let path = dir.join(layout::LOCK);
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(io_error("open", &path))?;
    for tried in 0.. {
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if tried < TRIES => thread::sleep(APART),
            Err(TryLockError::WouldBlock) => return Err(ArchiveError::Locked(dir.to_path_buf())),
            Err(TryLockError::Error(error)) => return Err(io_error("lock", &path)(error)),
        }
    }
    Ok(file)
}

/// A location's sync in progress.
pub(crate) struct SyncGuard<'a> {
    archive: &'a Archive,
    location: LocationId,
}

impl Drop for SyncGuard<'_> {
    fn drop(&mut self) {
        self.archive
            .syncing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.location);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::{SessionId, Target};
    use crate::hash::Hash;
    use crate::location::LocationKind;
    use crate::provider::{ItemKind, ScannedItem};

    fn scanned(key: &str) -> ScannedItem {
        ScannedItem {
            key: key.to_string(),
            kind: ItemKind::Sidecar,
            session: None,
            length: 5,
            stamp: "1".to_string(),
            lines: false,
            export_version: None,
        }
    }

    /// What storing `bytes` as version 1 of the new item `scanned` takes.
    fn first<'a>(
        archive: &Archive,
        location: &'a LocationId,
        scanned: &'a ScannedItem,
        bytes: &[u8],
    ) -> (Commit<'a>, Vec<Sealed>) {
        let mut writer = archive.range_writer(0);
        writer.write(bytes).unwrap();
        let commit = Commit {
            location,
            provider: "fixture",
            scanned,
            target: Target::NewItem,
            number: 1,
            from: 0,
            length: bytes.len() as u64,
            hash: Hash::of(bytes),
        };
        (commit, writer.finish().unwrap())
    }

    fn archive() -> (tempfile::TempDir, Archive, LocationId) {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::create(dir.path()).unwrap();
        let location = archive
            .catalogue()
            .add_location(LocationKind::Local, "fixture")
            .unwrap()
            .id;
        (dir, archive, location)
    }

    /// Where version 1's first segment of the item `scanned` goes, relative to the archive.
    fn first_segment(location: &LocationId, scanned: &ScannedItem) -> PathBuf {
        layout::item_dir(location, "fixture", &item_folder(&scanned.key))
            .join("v0001/0000000000000000.zst")
    }

    fn orphans(archive: &Archive) -> usize {
        fn count(dir: &Path) -> usize {
            fs::read_dir(dir).map_or(0, |entries| {
                entries
                    .map(|entry| entry.unwrap().path())
                    .map(|path| if path.is_dir() { count(&path) } else { 1 })
                    .sum()
            })
        }
        count(&archive.dir().join(layout::ORPHANS))
    }

    #[test]
    fn a_file_in_the_way_is_kept_if_it_is_the_segment_and_set_aside_if_not() {
        let (_dir, archive, location) = archive();
        let (same, other) = (scanned("items/same"), scanned("items/other"));
        /* What a store that never reached its commit left for the first item: its segment, as
        this store would write it. For the second: files of other bytes where its segment and
        its source.json go, the segment's as many as this store would write. */
        let place = archive.dir().join(first_segment(&location, &same));
        fs::create_dir_all(place.parent().unwrap()).unwrap();
        fs::copy(
            &first(&archive, &location, &same, b"first").1[0].file,
            &place,
        )
        .unwrap();
        let different = archive.dir().join(first_segment(&location, &other));
        let source = different.parent().unwrap().with_file_name(layout::SOURCE);
        fs::create_dir_all(different.parent().unwrap()).unwrap();
        let mut left = fs::read(&first(&archive, &location, &other, b"other").1[0].file).unwrap();
        *left.last_mut().unwrap() ^= 1;
        fs::write(&different, &left).unwrap();
        fs::write(&source, "{").unwrap();

        archive
            .store(vec![
                first(&archive, &location, &same, b"first"),
                first(&archive, &location, &other, b"other"),
            ])
            .unwrap();
        /* The first was adopted where it was, the second's files set aside with their bytes. */
        assert_eq!(orphans(&archive), 2);
        assert!(fs::read_to_string(source).unwrap().contains("items/other"));
        let orphan = archive
            .dir()
            .join(layout::ORPHANS)
            .join(first_segment(&location, &other));
        assert!(fs::read(orphan).unwrap() == left);
        assert_eq!(fs::read_dir(archive.tmp()).unwrap().count(), 0);
        let report = archive
            .verify(&toolbox_process::CancelToken::new())
            .unwrap();
        assert_eq!((report.versions, report.damaged.len()), (2, 0));
        assert!(report.uncatalogued.is_empty());
    }

    #[test]
    fn what_sits_where_a_segment_or_its_folders_go_is_set_aside_whatever_it_is() {
        let (_dir, archive, location) = archive();
        let items = [
            scanned("items/one"),
            scanned("items/two"),
            scanned("items/three"),
        ];
        let segments = items
            .each_ref()
            .map(|item| archive.dir().join(first_segment(&location, item)));
        let [segment, version, item] = [
            segments[0].as_path(),
            segments[1].parent().unwrap(),
            segments[2].parent().unwrap().parent().unwrap(),
        ];
        /* A folder where the first item's segment goes, and files where the second's version
        folder and the third's own folder go. */
        fs::create_dir_all(segment).unwrap();
        fs::write(segment.join("inside"), "a folder").unwrap();
        fs::create_dir_all(version.parent().unwrap()).unwrap();
        fs::write(version, "a version").unwrap();
        fs::create_dir_all(item.parent().unwrap()).unwrap();
        fs::write(item, "an item").unwrap();
        /* And, set aside earlier, a file of the name the folder they are set aside in has. */
        let earlier = archive.dir().join(layout::ORPHANS).join(layout::FILES);
        fs::create_dir_all(earlier.parent().unwrap()).unwrap();
        fs::write(&earlier, "earlier").unwrap();

        archive
            .store(
                items
                    .iter()
                    .map(|item| first(&archive, &location, item, b"first"))
                    .collect(),
            )
            .unwrap();
        let report = archive
            .verify(&toolbox_process::CancelToken::new())
            .unwrap();
        assert_eq!((report.versions, report.damaged.len()), (3, 0));
        assert!(report.uncatalogued.is_empty());
        /* Each was set aside with what it held, beside what was there already. */
        assert_eq!(fs::read_to_string(&earlier).unwrap(), "earlier");
        let aside = |path: &Path| {
            let relative = path
                .strip_prefix(archive.dir().join(layout::FILES))
                .unwrap();
            fs::read_to_string(earlier.with_file_name("files.1").join(relative)).unwrap()
        };
        assert_eq!(aside(&segment.join("inside")), "a folder");
        assert_eq!(aside(version), "a version");
        assert_eq!(aside(item), "an item");
        assert_eq!(orphans(&archive), 4);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_where_a_segment_goes_is_not_taken_for_the_segment() {
        use std::os::unix::fs::symlink;

        use std::os::unix::fs::PermissionsExt as _;

        let (dir, archive, location) = archive();
        let (same, dangling) = (scanned("items/same"), scanned("items/dangling"));
        /* A file as long as the segment that can't be read: not known to be the segment. */
        let unread = scanned("items/unread");
        let closed = archive.dir().join(first_segment(&location, &unread));
        fs::create_dir_all(closed.parent().unwrap()).unwrap();
        fs::copy(
            &first(&archive, &location, &unread, b"first").1[0].file,
            &closed,
        )
        .unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        /* A link to a file elsewhere that holds the very segment, and a link to nothing. */
        let elsewhere = dir.path().join("elsewhere");
        fs::copy(
            &first(&archive, &location, &same, b"first").1[0].file,
            &elsewhere,
        )
        .unwrap();
        let places =
            [&same, &dangling].map(|item| archive.dir().join(first_segment(&location, item)));
        for (place, target) in places.iter().zip([&elsewhere, &dir.path().join("nothing")]) {
            fs::create_dir_all(place.parent().unwrap()).unwrap();
            symlink(target, place).unwrap();
        }

        archive
            .store(vec![
                first(&archive, &location, &same, b"first"),
                first(&archive, &location, &dangling, b"first"),
                first(&archive, &location, &unread, b"first"),
            ])
            .unwrap();
        assert_eq!(orphans(&archive), 3);
        /* Both segments are files of the archive's own, and the links were set aside. */
        for (place, item) in places.iter().zip([&same, &dangling]) {
            assert!(fs::symlink_metadata(place).unwrap().is_file());
            let orphan = archive
                .dir()
                .join(layout::ORPHANS)
                .join(first_segment(&location, item));
            assert!(fs::symlink_metadata(orphan).unwrap().is_symlink());
        }
        assert!(elsewhere.exists());
        let report = archive
            .verify(&toolbox_process::CancelToken::new())
            .unwrap();
        assert_eq!((report.versions, report.damaged.len()), (3, 0));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_kept_as_the_segment_is_flushed_before_it_is_recorded() {
        use std::os::unix::fs::PermissionsExt as _;

        /* Once the segment and once the item's source.json is the file that can't be opened
        for its flush. */
        for segment_locked in [true, false] {
            let (_dir, archive, location) = archive();
            let scanned = scanned("items/one");
            /* What a store that was stopped before its commit left, as this one writes it. */
            let segment = archive.dir().join(first_segment(&location, &scanned));
            let source = segment.parent().unwrap().with_file_name(layout::SOURCE);
            fs::create_dir_all(segment.parent().unwrap()).unwrap();
            fs::copy(
                &first(&archive, &location, &scanned, b"first").1[0].file,
                &segment,
            )
            .unwrap();
            let json = serde_json::to_vec_pretty(&SourceManifest {
                provider: "fixture",
                location: location.as_str(),
                key: &scanned.key,
            });
            fs::write(&source, json.unwrap()).unwrap();
            let locked = if segment_locked { &segment } else { &source };
            fs::set_permissions(locked, fs::Permissions::from_mode(0o400)).unwrap();

            /* The item is not recorded, and the one stored with it is: what can't be done
            with one item's files is that item's alone. */
            let other = self::scanned("items/two");
            let stored = archive
                .store(vec![
                    first(&archive, &location, &scanned, b"first"),
                    first(&archive, &location, &other, b"other"),
                ])
                .unwrap();
            assert!(
                matches!(
                    stored[..],
                    [
                        Err(ArchiveError::Io {
                            action: "flush",
                            ..
                        }),
                        Ok(false)
                    ]
                ),
                "{stored:?}"
            );
            let recorded = |scanned: &ScannedItem| {
                archive
                    .catalogue()
                    .item(&location, "fixture", &scanned.key)
                    .unwrap()
                    .is_some()
            };
            assert!(!recorded(&scanned) && recorded(&other));

            fs::set_permissions(locked, fs::Permissions::from_mode(0o600)).unwrap();
            archive
                .store(vec![first(&archive, &location, &scanned, b"first")])
                .unwrap();
            assert!(recorded(&scanned));
            assert_eq!(orphans(&archive), 0);
        }
    }

    #[test]
    fn an_item_that_is_stored_stops_waiting() {
        let (_dir, archive, location) = archive();
        let scanned = scanned("items/one");
        let catalogue = archive.catalogue();
        catalogue
            .record_waiting(
                &location,
                "fixture",
                &[(&scanned.key, "it changed"), ("items/other", "it changed")],
            )
            .unwrap();

        /* Whether or not the pass that stored it gets as far as saying what still waits. */
        archive
            .store(vec![first(&archive, &location, &scanned, b"first")])
            .unwrap();
        let waiting = catalogue.waiting(&location, "fixture").unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].key, "items/other");
    }

    #[test]
    fn a_segment_the_catalogue_records_is_never_replaced_or_moved() {
        let (_dir, archive, location) = archive();
        let scanned = scanned("items/one");
        let place = archive.dir().join(first_segment(&location, &scanned));
        archive
            .store(vec![first(&archive, &location, &scanned, b"first")])
            .unwrap();
        let recorded = fs::read(&place).unwrap();

        /* Other bytes, and the very same ones: neither is put where a recorded segment is. */
        for bytes in [&b"other"[..], b"first"] {
            let refused = archive.store(vec![first(&archive, &location, &scanned, bytes)]);
            assert!(
                matches!(refused, Err(ArchiveError::SegmentExists(_))),
                "{refused:?}"
            );
            assert!(fs::read(&place).unwrap() == recorded);
            assert_eq!(fs::read_dir(archive.tmp()).unwrap().count(), 0);
            assert_eq!(orphans(&archive), 0);
        }
    }

    #[test]
    fn a_range_planned_for_a_version_of_another_length_is_not_recorded() {
        let (_dir, archive, location) = archive();
        let scanned = scanned("items/one");
        archive
            .store(vec![first(&archive, &location, &scanned, b"first")])
            .unwrap();
        let item = archive
            .catalogue()
            .item(&location, "fixture", &scanned.key)
            .unwrap()
            .unwrap();
        let version = archive.catalogue().versions(item.id).unwrap().remove(0);
        /* A plan made when the version was 7 bytes long; it is 5. */
        let mut writer = archive.range_writer(7);
        writer.write(b" more").unwrap();
        let stale = Commit {
            location: &location,
            provider: "fixture",
            scanned: &scanned,
            target: Target::Append {
                item: item.id,
                version: version.id,
            },
            number: 1,
            from: 7,
            length: 12,
            hash: Hash::of(b"first??more"),
        };
        let refused = archive.store(vec![(stale, writer.finish().unwrap())]);
        assert!(
            matches!(
                refused,
                Err(ArchiveError::Catalogue(CatalogueError::VersionMoved {
                    length: 7,
                    ..
                }))
            ),
            "{refused:?}"
        );
        let after = archive.catalogue().versions(item.id).unwrap().remove(0);
        assert_eq!((after.length, after.hash), (5, version.hash));
        assert_eq!(archive.catalogue().segments(version.id).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_committed_before_it_is_flushed() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_dir, archive, location) = archive();
        let scanned = scanned("items/one");
        archive
            .store(vec![first(&archive, &location, &scanned, b"first")])
            .unwrap();
        let item = archive
            .catalogue()
            .item(&location, "fixture", &scanned.key)
            .unwrap()
            .unwrap();
        let version = archive.catalogue().versions(item.id).unwrap().remove(0);
        /* The version's folder can be written into and not opened, so the segment is placed
        and its folder can't be flushed. */
        let folder = archive.dir().join(first_segment(&location, &scanned));
        let folder = folder.parent().unwrap();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o300)).unwrap();
        let mut writer = archive.range_writer(5);
        writer.write(b" more").unwrap();
        let append = Commit {
            location: &location,
            provider: "fixture",
            scanned: &scanned,
            target: Target::Append {
                item: item.id,
                version: version.id,
            },
            number: 1,
            from: 5,
            length: 10,
            hash: Hash::of(b"first more"),
        };
        let failed = archive.store(vec![(append, writer.finish().unwrap())]);
        fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            matches!(
                failed,
                Err(ArchiveError::Io {
                    action: "flush",
                    ..
                })
            ),
            "{failed:?}"
        );
        assert!(folder.join("0000000000000005.zst").exists());
        /* The catalogue records nothing of what could not be made durable. */
        let version = archive.catalogue().versions(item.id).unwrap().remove(0);
        assert_eq!(version.length, 5);
        assert_eq!(archive.catalogue().segments(version.id).unwrap().len(), 1);
    }

    /**
     * Deleting for good commits and then removes the files; a crash between the two leaves
     * the removal pending, and the next start finishes it, before it makes the day's backup.
     * The deleted item's files and folders go, and its neighbour's in the same folder of
     * `files/` stay. A deleted item archived again before that start keeps the files it has
     * again; one the catalogue records nothing in goes whole, whatever its bytes.
     */
    #[test]
    fn a_delete_for_good_cut_short_is_finished_at_the_next_start() {
        let (dir, archive, location) = archive();
        let transcript = |key: &str, session: &str| ScannedItem {
            kind: ItemKind::Transcript,
            session: Some(session.to_string()),
            ..scanned(key)
        };
        /* Two items whose folders are in one folder of files/. */
        let mut by_start = std::collections::HashMap::new();
        let (doomed, kept) = (0..)
            .map(|n| format!("items/{n}"))
            .find_map(|key| {
                let start = item_folder(&key)[..2].to_string();
                by_start
                    .insert(start, key.clone())
                    .map(|other| (key, other))
            })
            .unwrap();
        let items = [
            transcript(&doomed, "doomed"),
            transcript(&kept, "kept"),
            transcript("items/again", "again"),
            transcript("items/other", "other"),
        ];
        archive
            .store(
                items
                    .iter()
                    .map(|item| first(&archive, &location, item, b"bytes"))
                    .collect(),
            )
            .unwrap();
        let session = |key: &str| SessionId {
            location: location.clone(),
            provider: "fixture".to_string(),
            key: key.to_string(),
        };
        let catalogue = archive.catalogue();
        for key in ["doomed", "again", "other"] {
            catalogue.trash(&session(key)).unwrap();
            let shown = catalogue.deletion(&session(key)).unwrap();
            catalogue.delete_for_good(&shown).unwrap();
        }
        let file = |item: &ScannedItem| archive.dir().join(first_segment(&location, item));
        assert!(items.iter().all(|item| file(item).is_file()));
        assert_eq!(catalogue.removals().unwrap().len(), 3);
        /* The third is archived again before the crash, and the fourth's file holds other
        bytes by then. */
        archive
            .store(vec![first(&archive, &location, &items[2], b"bytes")])
            .unwrap();
        let [doomed_file, kept_file, again_file, other_file] = items.each_ref().map(file);
        fs::copy(
            &first(&archive, &location, &items[3], b"other").1[0].file,
            &other_file,
        )
        .unwrap();
        drop(archive);

        let archive = Archive::open(dir.path()).unwrap();
        archive.wait_for_removals();
        assert!(!doomed_file.exists());
        assert!(!doomed_file.parent().unwrap().parent().unwrap().exists());
        assert!(kept_file.is_file() && again_file.is_file() && !other_file.exists());
        assert!(archive.catalogue().removals().unwrap().is_empty());
        let report = archive
            .verify(&toolbox_process::CancelToken::new())
            .unwrap();
        assert_eq!((report.versions, report.damaged.len()), (2, 0));
        assert!(report.uncatalogued.is_empty(), "{:?}", report.uncatalogued);
        /* Today's backup was made once nothing was pending. */
        let backups = archive.dir().join("backups");
        let backup = fs::read_dir(&backups)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let pending: i64 = toolbox_store::rusqlite::Connection::open(backup)
            .unwrap()
            .query_row("SELECT count(*) FROM removal", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pending, 0);
    }

    /**
     * Verify reads what is stored and then marks what it found: a version deleted for good
     * meanwhile, whose id a new version may have taken, is neither reported nor marked.
     */
    #[test]
    fn verify_marks_only_the_versions_it_read() {
        let (_dir, archive, location) = archive();
        let item = ScannedItem {
            kind: ItemKind::Transcript,
            session: Some("gone".to_string()),
            ..scanned("items/gone")
        };
        archive
            .store(vec![first(&archive, &location, &item, b"bytes")])
            .unwrap();
        let read = archive.catalogue().stored().unwrap();
        let id = SessionId {
            location: location.clone(),
            provider: "fixture".to_string(),
            key: "gone".to_string(),
        };
        let catalogue = archive.catalogue();
        catalogue.trash(&id).unwrap();
        catalogue
            .delete_for_good(&catalogue.deletion(&id).unwrap())
            .unwrap();
        /* Another item, which takes the ids the deleted one had. */
        let other = scanned("items/other");
        archive
            .store(vec![first(&archive, &location, &other, b"bytes")])
            .unwrap();
        let stored = archive.catalogue().stored().unwrap();
        assert_eq!(stored[0].version.id, read[0].version.id);
        assert_eq!(
            catalogue.mark_as_read(&[(&read[0], true)]).unwrap(),
            [false]
        );
        assert!(!archive.catalogue().stored().unwrap()[0].version.damaged);
        assert_eq!(
            catalogue.mark_as_read(&[(&stored[0], false)]).unwrap(),
            [true]
        );
    }

    /// An archive with two sessions, `doomed` and `kept`, each with a row and its text.
    fn two_with_text() -> (tempfile::TempDir, Archive, [SessionId; 2]) {
        use crate::catalogue::Indexed;
        use crate::search::Text;
        let (dir, archive, location) = archive();
        let catalogue = archive.catalogue();
        let sessions = ["doomed", "kept"].map(|key| SessionId {
            location: location.clone(),
            provider: "fixture".to_string(),
            key: key.to_string(),
        });
        let items = sessions.each_ref().map(|id| ScannedItem {
            kind: ItemKind::Transcript,
            session: Some(id.key.clone()),
            ..scanned(&format!("items/{}", id.key))
        });
        archive
            .store(
                items
                    .iter()
                    .map(|item| first(&archive, &location, item, b"bytes"))
                    .collect(),
            )
            .unwrap();
        for id in &sessions {
            catalogue
                .record_session(
                    id,
                    1,
                    Hash::of(b""),
                    Indexed::Faulted("no parser"),
                    None,
                    None,
                )
                .unwrap();
        }
        let texts: Vec<Text> = catalogue
            .unsearchable(None, None)
            .unwrap()
            .into_iter()
            .map(|(id, made)| Text {
                id,
                made,
                title: Some("a title".to_string()),
                spans: Vec::new(),
            })
            .collect();
        let search = archive.search_index().unwrap();
        let flag = |written: &[_]| Ok(catalogue.set_searchable(written)?);
        assert_eq!(
            search.record(&texts, false, |_| Ok(true), flag).unwrap(),
            crate::search::Recorded::Written(2)
        );
        assert_eq!(catalogue.count_unsearchable().unwrap(), 0);
        drop(search);
        (dir, archive, sessions)
    }

    /**
     * A delete for good that stopped between its commit and taking the session's text out of
     * the search index: the next start takes it out, and no other session's.
     */
    #[test]
    fn the_text_of_a_session_deleted_before_a_crash_is_taken_out_at_the_next_start() {
        let (dir, archive, sessions) = two_with_text();
        let catalogue = archive.catalogue();
        let search = archive.search_index().unwrap();
        catalogue.trash(&sessions[0]).unwrap();
        catalogue
            .delete_for_good(&catalogue.deletion(&sessions[0]).unwrap())
            .unwrap();
        drop((search, archive));

        let archive = Archive::open(dir.path()).unwrap();
        archive.wait_for_removals();
        let docs = archive.search_index().unwrap().docs().unwrap();
        assert_eq!(docs.into_keys().collect::<Vec<_>>(), [sessions[1].clone()]);
    }

    /// Forgetting as many sessions as have text, none of them with any, forgets none: the
    /// text of the rest stays.
    #[test]
    fn forgetting_sessions_without_text_leaves_the_text_of_the_rest() {
        let (_dir, archive, sessions) = two_with_text();
        let search = archive.search_index().unwrap();
        let without = ["never", "indexed"].map(|key| SessionId {
            key: key.to_string(),
            ..sessions[0].clone()
        });
        search.forget(&without).unwrap();
        assert_eq!(search.docs().unwrap().len(), 2);
        /* One session given as many times as there are sessions with text is still one. */
        search
            .forget(&[sessions[0].clone(), sessions[0].clone()])
            .unwrap();
        assert_eq!(
            search.docs().unwrap().into_keys().collect::<Vec<_>>(),
            [sessions[1].clone()]
        );
        search.forget(&sessions).unwrap();
        assert!(search.docs().unwrap().is_empty());
    }

    /**
     * A row that says its text is searchable when the text is not there (a crash between the
     * two databases' writes) is said not to be once search is opened, and the next index
     * makes its text.
     */
    #[test]
    fn a_row_whose_text_is_not_there_is_unflagged_when_search_opens() {
        let (dir, archive, sessions) = two_with_text();
        archive
            .search_index()
            .unwrap()
            .forget(&sessions[..1])
            .unwrap();
        assert_eq!(archive.catalogue().count_unsearchable().unwrap(), 0);
        drop(archive);
        let archive = Archive::open(dir.path()).unwrap();
        archive.search_index().unwrap();
        let unsearchable = archive.catalogue().unsearchable(None, None).unwrap();
        assert_eq!(
            unsearchable
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            [sessions[0].clone()]
        );
    }

    /**
     * A catalogue too large to write anew here leaves its part of erasing a delete for good
     * for the next start, said as such, and not tried again meanwhile; the search index's part
     * is done all the same, and not done again for it.
     */
    #[test]
    fn a_catalogue_too_large_to_scrub_waits_for_the_next_start_alone() {
        use std::sync::atomic::Ordering;

        use crate::catalogue::Scrub;
        let (dir, archive, sessions) = two_with_text();
        archive
            .removals
            .catalogue_too_large
            .store(true, Ordering::Relaxed);
        let catalogue = archive.catalogue();
        catalogue.trash(&sessions[0]).unwrap();
        let shown = catalogue.deletion(&sessions[0]).unwrap();
        archive.delete_for_good(&shown).unwrap();
        archive.wait_for_removals();
        assert!(catalogue.to_scrub(Scrub::Search).unwrap().is_none());
        assert!(catalogue.to_scrub(Scrub::Catalogue).unwrap().is_some());
        assert!(!archive.scrub_wanted().unwrap());
        assert_eq!(
            archive.unscrubbed().unwrap(),
            Some(Unscrubbed {
                lacks: None,
                catalogue_too_large: true
            })
        );
        drop(archive);

        /* The next start tries again, and the catalogue, not too large after all, is done. */
        let archive = Archive::open(dir.path()).unwrap();
        archive.wait_for_removals();
        let catalogue = archive.catalogue();
        assert!(catalogue.to_scrub(Scrub::Catalogue).unwrap().is_none());
        assert_eq!(archive.unscrubbed().unwrap(), None);
    }

    /// What an index says a row is made of is what the catalogue says it is.
    #[test]
    fn what_a_row_is_made_of_is_said_the_same_by_both() {
        use crate::catalogue::{Indexed, made};
        let (_dir, archive, sessions) = two_with_text();
        let catalogue = archive.catalogue();
        let from = Hash::of(b"items");
        catalogue
            .record_session(&sessions[1], 7, from, Indexed::Faulted("x"), None, None)
            .unwrap();
        assert_eq!(
            catalogue.made_of(&sessions[1]).unwrap(),
            Some(made(from, 7))
        );
    }
}
