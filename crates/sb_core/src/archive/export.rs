//! Exporting a session (PLAN §4.6): its files written out of the archive into a folder the
//! owner picks, byte for byte as they were archived, each at its reading copy (PLAN §4.2) and
//! laid out as the agent had them around the session's own transcript. It is how a session
//! whose files its agent has deleted is had back, and continued ([`Exported::resume`]).
//!
//! An export makes one new folder in the one picked and writes only in there: nothing that
//! exists is overwritten, and a folder of the archive's or of an agent's is refused. The keys
//! the files are named after come from other machines, so each of their components is made a
//! file name that is one on every system ([`file_name`]) before it is joined to a path.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::{Archive, ArchiveError, resolved};
use crate::catalogue::{CatalogueError, CopyOf, Origin, Reading, Session};
use crate::filing::NormalPath;
use crate::location::{Location, LocationId, LocationKind, visible};
use crate::provider::{Provider, Resumed, SessionItems as _};
use crate::resume;

/// The most characters of a session's name its exported folder has: what is added to it and
/// four bytes a character stay within the 255 a file system takes.
const NAME_CHARS: usize = 50;

/// How many folders or files of one name are looked past for a free one.
const TAKEN: u32 = 1000;

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("that folder is in the archive; choose one outside it")]
    InArchive,
    /// It is in the data of an agent at the location of this name (DESIGN §4.11: nothing is
    /// ever written there).
    #[error("that folder is where an agent keeps its own sessions on {0}; choose another")]
    InAgents(String),
    #[error("nothing of it is in the archive")]
    Nothing,
    #[error("the folders {} to … ({TAKEN}) are taken", .0.display())]
    Taken(PathBuf),
    /// One of its files could not be read from the archive.
    #[error("its file {key} couldn't be read from the archive: {source}")]
    Unread {
        key: String,
        #[source]
        source: io::Error,
    },
    #[error("couldn't write {}: {source}", .path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Archive(#[from] ArchiveError),
}

impl From<CatalogueError> for ExportError {
    fn from(error: CatalogueError) -> Self {
        Self::Archive(error.into())
    }
}

/// What an export wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exported {
    /// The folder made for the session.
    pub folder: PathBuf,
    /// The session's own transcript in it; `None` for a session without one.
    pub transcript: Option<PathBuf>,
    pub files: usize,
    pub bytes: u64,
    /// The command that continues the session from `transcript`, for an agent that can.
    pub resume: Option<Resume>,
}

/// A command that continues a session in its agent, and where the owner runs it. scrollback
/// never runs one itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resume {
    pub command: String,
    pub at: RunAt,
}

/// Where a [`Resume`]'s command is run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunAt {
    /// On this machine.
    Here,
    Location(LocationId),
    /// On a host that is none of the locations, or that nothing names.
    Elsewhere(Option<String>),
}

/// Whether a session can be continued where it ran ([`Archive::resume`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resumable {
    With(Resume),
    /// Its transcript is gone from where it ran, so its agent no longer knows it: an export
    /// of it can still be continued.
    Gone,
    /// Its agent has no command for it, or nothing says which conversation it is.
    Never,
}

impl Archive {
    /**
     * Writes the files of `session` into a folder of its own in `into`, named `name` (its day
     * and title) or, when that is taken, `name (2)`. An export that fails leaves nothing of
     * itself. Blocks while it copies.
     */
    pub fn export(
        &self,
        provider: &dyn Provider,
        session: &Session,
        name: &str,
        into: &Path,
    ) -> Result<Exported, ExportError> {
        let location = self.catalogue().location(&session.id.location)?;
        self.exportable(into)?;
        let readings = self.catalogue().session_items(&session.id)?;
        if readings.is_empty() {
            return Err(ExportError::Nothing);
        }
        let folder = make_folder(into, name)?;
        let written = self.write_out(session, &readings, &folder);
        let (transcript, bytes) = match written {
            Ok(written) => written,
            Err(error) => {
                /* The folder is this export's own, made above. */
                fs::remove_dir_all(&folder).ok();
                return Err(error);
            }
        };
        let resume = transcript
            .as_deref()
            .and_then(Path::to_str)
            .and_then(|path| from_file(provider, session, location.as_ref(), path));
        Ok(Exported {
            folder,
            transcript,
            files: readings.len(),
            bytes,
            resume,
        })
    }

    /// The command that continues `session` where it ran.
    pub fn resume(&self, provider: &dyn Provider, session: &Session) -> super::Result<Resumable> {
        let id = &session.id;
        let main = (self.catalogue().session_items(id)?.into_iter())
            .find(|reading| session.main_item == Some(reading.item));
        let Some(main) = main else {
            return Ok(Resumable::Never);
        };
        let item = (self.catalogue()).item(&id.location, &id.provider, &main.key)?;
        let at = match &session.copy {
            None if item.is_some_and(|item| item.gone_since.is_some()) => {
                return Ok(Resumable::Gone);
            }
            None => RunAt::Location(id.location.clone()),
            /* A copy's own file says nothing of whether the original is still there. */
            Some(CopyOf { origin, .. }) => match origin {
                Origin::Location { location, .. } => RunAt::Location(location.clone()),
                Origin::Host { host, .. } => RunAt::Elsewhere(Some(host.clone())),
                Origin::Unsaid(_) => RunAt::Elsewhere(None),
            },
        };
        let command = provider
            .conversation_of(&main.key)
            .and_then(|id| provider.resume(Resumed::Conversation(&id)))
            .and_then(|words| resume::line(session.project_path.as_deref(), &words));
        Ok(command.map_or(Resumable::Never, |command| {
            Resumable::With(Resume { command, at })
        }))
    }

    /// Whether an export may be made in `into`: not in the archive's folder, nor where an
    /// agent keeps its data at a location, as far as this machine's paths reach one.
    fn exportable(&self, into: &Path) -> Result<(), ExportError> {
        let into = resolved(into);
        if into.starts_with(resolved(self.dir())) {
            return Err(ExportError::InArchive);
        }
        let Some(into) = into.to_str().and_then(|into| NormalPath::new(into, None)) else {
            return Ok(());
        };
        for location in self.catalogue().locations()? {
            for found in self.catalogue().providers_at(&location.id)? {
                let root = (found.root.as_deref()).and_then(|root| seen_here(&location, root));
                if root.is_some_and(|root| root.contains(&into)) {
                    return Err(ExportError::InAgents(location.name));
                }
            }
        }
        Ok(())
    }

    /// Copies the items `readings` into `folder`, the session's own transcript last, so that
    /// an export cut short (the app quit) has none. Returns where that is, and the bytes.
    fn write_out(
        &self,
        session: &Session,
        readings: &[Reading],
        folder: &Path,
    ) -> Result<(Option<PathBuf>, u64), ExportError> {
        let items = self.session(&session.id)?;
        let shared = shared_folder(readings.iter().map(|reading| reading.key.as_str()));
        let is_main = |reading: &&Reading| session.main_item == Some(reading.item);
        let (mut transcript, mut bytes) = (None, 0);
        let ordered = (readings.iter().filter(|reading| !is_main(reading)))
            .chain(readings.iter().filter(is_main));
        for reading in ordered {
            let unread = |source| ExportError::Unread {
                key: reading.key.clone(),
                source,
            };
            let mut stored = items.open(&reading.key, 0).map_err(unread)?;
            let (path, file) = make_file(folder, &reading.key[shared..])?;
            let mut file = Writing(file, None);
            match io::copy(&mut stored, &mut file) {
                Ok(copied) => bytes += copied,
                Err(source) => {
                    return Err(match file.1 {
                        Some(()) => ExportError::Write { path, source },
                        None => unread(source),
                    });
                }
            }
            if is_main(&reading) {
                transcript = Some(path);
            }
        }
        Ok((transcript, bytes))
    }
}

/// A file being written, which remembers that a write to it failed: what [`io::copy`] fails
/// with doesn't say which side it was.
struct Writing(File, Option<()>);

impl io::Write for Writing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes).inspect_err(|error| {
            if error.kind() != io::ErrorKind::Interrupted {
                self.1 = Some(());
            }
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// The command that continues `session` from its exported transcript at `path`, a path of this
/// machine: where it ran when that place can read the file, in the folder it worked in, and
/// otherwise here, in whatever folder the owner is in.
fn from_file(
    provider: &dyn Provider,
    session: &Session,
    location: Option<&Location>,
    path: &str,
) -> Option<Resume> {
    let there = location
        .filter(|_| session.copy.is_none())
        .and_then(|location| Some((location, seen_from(location, path)?)));
    let (file, folder, at) = match &there {
        Some((location, file)) => (
            file.as_str(),
            session.project_path.as_deref(),
            RunAt::Location(location.id.clone()),
        ),
        None => (path, None, RunAt::Here),
    };
    let words = provider.resume(Resumed::File(file))?;
    let command = resume::line(folder, &words)?;
    Some(Resume { command, at })
}

/**
 * How `location` names the file this machine has at `path`; `None` where it can't reach it.
 * A WSL distro has the Windows drives under its drive mount, and its own files are under
 * `\\wsl.localhost\<distro>` here.
 */
fn seen_from(location: &Location, path: &str) -> Option<String> {
    match &location.kind {
        LocationKind::Local => Some(path.to_string()),
        LocationKind::Wsl { distro } => {
            crate::filing::distro_form(path, distro, location.drive_mount.as_deref())
        }
        LocationKind::Ssh { .. } => None,
    }
}

/// The path `path` of `location`, as this machine reaches it, to compare with another of its
/// paths that is [`resolved`]; `None` for a location it has no path to.
fn seen_here(location: &Location, path: &str) -> Option<NormalPath> {
    let normal = NormalPath::new(path, location.drive_mount.as_deref())?;
    match &location.kind {
        /* An agent's folder can be behind a link. Only this machine's is looked at: a distro's
        would start the distro. */
        LocationKind::Local => NormalPath::new(resolved(Path::new(path)).to_str()?, None),
        LocationKind::Wsl { .. } if normal.is_drive() => Some(normal),
        LocationKind::Wsl { distro } => NormalPath::new(
            &format!(r"\\wsl.localhost\{distro}{}", normal.as_str()),
            None,
        ),
        LocationKind::Ssh { .. } => None,
    }
}

/// How much of every one of `keys` is the folders they all are in: the longest they share, up
/// to and with its last `/`.
fn shared_folder<'a>(mut keys: impl Iterator<Item = &'a str>) -> usize {
    let folder = |key: &str| key.rfind('/').map_or(0, |at| at + 1);
    let Some(first) = keys.next() else {
        return 0;
    };
    keys.fold(folder(first), |shared, key| {
        let same = (first[..shared].bytes().zip(key.bytes()))
            .take_while(|(a, b)| a == b)
            .count();
        /* Cut after a `/`, which is never inside a character. */
        first.as_bytes()[..same]
            .iter()
            .rposition(|byte| *byte == b'/')
            .map_or(0, |at| at + 1)
    })
}

/**
 * `name` as a file's or a folder's name on every system: without what can't be seen and with
 * `_` for each character Windows refuses or a path gives a meaning (`/`, `\`, `:`), for the
 * dots and spaces it drops from an end, and before a name it keeps for a device (`NUL`,
 * `com1.txt`). `..` and an empty name are then names like any other.
 */
fn file_name(name: &str) -> String {
    let mut name: String = visible(name)
        .chars()
        .map(|c| if r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
        .collect();
    let kept = name.trim_end_matches(['.', ' ']).len();
    let dropped = name.len() - kept;
    name.truncate(kept);
    name.extend(std::iter::repeat_n('_', dropped));
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let numbered = |device: &str| {
        (stem.get(..device.len())).is_some_and(|start| start.eq_ignore_ascii_case(device))
            && matches!(&stem[device.len()..], rest if rest.chars().count() == 1
                && rest.chars().all(|c| "123456789¹²³".contains(c)))
    };
    let device = ["con", "prn", "aux", "nul", "conin$", "conout$"]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
        || numbered("com")
        || numbered("lpt");
    if name.is_empty() || device {
        name.insert(0, '_');
    }
    name
}

/// Makes the folder the export goes in: `name` in `into`, or the first of `name (2)`, `name
/// (3)` that isn't taken.
fn make_folder(into: &Path, name: &str) -> Result<PathBuf, ExportError> {
    let cut: String = visible(name).trim().chars().take(NAME_CHARS).collect();
    let name = file_name(cut.trim_end());
    for n in 1..=TAKEN {
        let folder = into.join(numbered(&name, n));
        match fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(ExportError::Write {
                    path: folder,
                    source,
                });
            }
        }
    }
    Err(ExportError::Taken(into.join(name)))
}

fn numbered(name: &str, n: u32) -> String {
    match n {
        1 => name.to_string(),
        n => format!("{name} ({n})"),
    }
}

/// Makes the file `inside`, a key's components under the export's `folder`, with the folders
/// it is in. Two keys can come to one name here (a file system that doesn't tell case apart, a
/// character replaced): the second is then `name (2)`.
fn make_file(folder: &Path, inside: &str) -> Result<(PathBuf, File), ExportError> {
    let (folders, name) = inside.rsplit_once('/').unwrap_or(("", inside));
    let mut path = folder.to_path_buf();
    path.extend((folders.split('/').filter(|component| !component.is_empty())).map(file_name));
    let write = |path: &Path| {
        let path = path.to_path_buf();
        move |source| ExportError::Write { path, source }
    };
    fs::create_dir_all(&path).map_err(write(&path))?;
    let name = file_name(name);
    for n in 1..=TAKEN {
        let path = path.join(numbered(&name, n));
        match File::create_new(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(write(&path)(source)),
        }
    }
    Err(ExportError::Taken(path.join(name)))
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn a_name_is_one_on_every_system() {
        for (name, kept) in [
            ("agent-01.jsonl", "agent-01.jsonl"),
            ("a:b\\c", "a_b_c"),
            ("what? <yes>", "what_ _yes_"),
            ("..", "__"),
            (".", "_"),
            ("", "_"),
            ("ends. ", "ends__"),
            ("NUL", "_NUL"),
            ("nul.txt", "_nul.txt"),
            ("com1.tar.gz", "_com1.tar.gz"),
            ("lpt", "lpt"),
            ("com10", "com10"),
            ("console", "console"),
            ("line\nbreak\u{202e}", "linebreak"),
            ("Ünïcode ✓", "Ünïcode ✓"),
        ] {
            assert_eq!(file_name(name), kept, "{name:?}");
        }
    }

    #[test]
    fn the_folders_every_key_is_in_are_left_out() {
        let shared = |keys: &[&'static str]| &keys[0][..shared_folder(keys.iter().copied())];
        assert_eq!(
            shared(&["projects/-app/1.jsonl", "projects/-app/1/subagents/a.jsonl"]),
            "projects/-app/"
        );
        assert_eq!(
            shared(&["projects/-app/1/a.txt", "projects/-app/1/b.txt"]),
            "projects/-app/1/"
        );
        assert_eq!(shared(&["projects/-app/1.jsonl"]), "projects/-app/");
        /* A name that starts as another does is not a folder they share. */
        assert_eq!(shared(&["p/abc/1", "p/abd/1"]), "p/");
        assert_eq!(shared(&["p/é/1", "p/è/1"]), "p/");
        assert_eq!(shared(&["one", "two"]), "");
        assert_eq!(shared(&["session:1"]), "");
    }

    #[test]
    fn a_taken_name_is_numbered_and_never_written_into() {
        let dir = tempfile::tempdir().unwrap();
        let name = "2026-11-12 Try tree-sitter-bash/for: command parsing";
        let first = make_folder(dir.path(), name).unwrap();
        fs::write(first.join("mine.txt"), "kept").unwrap();
        let second = make_folder(dir.path(), name).unwrap();
        assert_eq!(
            [&first, &second].map(|it| it.file_name().unwrap().to_str().unwrap().to_string()),
            [
                "2026-11-12 Try tree-sitter-bash_for_ command parsi",
                "2026-11-12 Try tree-sitter-bash_for_ command parsi (2)"
            ]
        );
        let (path, _) = make_file(&first, "mine.txt").unwrap();
        assert_eq!(path, first.join("mine.txt (2)"));
        assert_eq!(fs::read_to_string(first.join("mine.txt")).unwrap(), "kept");
        /* However a key is spelt, its file is under the export's folder. */
        for inside in ["../../out.txt", "/etc/passwd", r"..\out.txt", "a/../b/./c"] {
            let (path, _) = make_file(&second, inside).unwrap();
            assert!(path.starts_with(&second), "{inside}: {path:?}");
            assert!(
                path.components()
                    .all(|it| !matches!(it, std::path::Component::ParentDir)),
                "{inside}: {path:?}"
            );
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
