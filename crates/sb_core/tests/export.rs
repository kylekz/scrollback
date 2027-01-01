//! Exporting a session and the command that continues one (PLAN §4.6): the files an export
//! writes are the ones archived, byte for byte, laid out around the session's transcript, and
//! nothing else is touched. The agent is the first provider's, its files generated.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use pretty_assertions::assert_eq;
use sb_core::CancelToken;
use sb_core::archive::{Archive, ExportError, Exported, Resumable, Resume, RunAt};
use sb_core::catalogue::{Session, Shelf};
use sb_core::location::{Location, LocationId, LocationKind};
use sb_core::provider::{self, Provider, Resumed};
use sb_core::sync::sync_location;
use sb_test_support::{ProjectsTree, Session as Written};
use tempfile::TempDir;

const PROJECT: &str = "/home/user/code/app";
const NAME: &str = "2026-11-12 Add retries";

/// An archive of one location, and a folder to export into.
struct Bench {
    dir: TempDir,
    archive: Archive,
    location: LocationId,
    tree: ProjectsTree,
    agents: Vec<Box<dyn Provider>>,
}

impl Bench {
    fn new(kind: LocationKind) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::create(&dir.path().join("archive")).unwrap();
        let location = archive.catalogue().add_location(kind, "the place").unwrap();
        fs::create_dir(dir.path().join("exports")).unwrap();
        Self {
            dir,
            archive,
            location: location.id,
            tree: ProjectsTree::new(),
            agents: provider::builtin(),
        }
    }

    /// A session with a subagent, its metadata and tool output saved beside it, archived.
    fn session(&mut self) -> Written {
        let mut session = self.tree.session(PROJECT, 2);
        session.transcript.prompt("Add retries to the fetcher");
        session.subagent(2);
        session.tool_result(4096);
        self.sync();
        session
    }

    /// The line that has the agent continue `what` in `folder`.
    fn command(&self, folder: Option<&str>, what: Resumed<'_>) -> String {
        sb_core::resume::line(folder, &self.agents[0].resume(what).unwrap()).unwrap()
    }

    fn sync(&self) {
        for pass in sync_location(
            &self.archive,
            &self.location,
            &self.tree.transport(),
            &self.agents,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap()
        {
            pass.outcome.unwrap();
        }
    }

    fn the_one(&self) -> Session {
        let mut shown = self.archive.catalogue().sessions(Shelf::All).unwrap();
        assert_eq!(shown.len(), 1, "{shown:#?}");
        shown.remove(0)
    }

    fn location(&self) -> Location {
        self.archive
            .catalogue()
            .location(&self.location)
            .unwrap()
            .unwrap()
    }

    fn exports(&self) -> PathBuf {
        self.dir.path().join("exports")
    }

    fn export(&self, session: &Session, into: &Path) -> Result<Exported, ExportError> {
        self.archive
            .export(self.agents[0].as_ref(), session, NAME, into)
    }

    fn resume(&self, session: &Session) -> Resumable {
        self.archive
            .resume(self.agents[0].as_ref(), session)
            .unwrap()
    }
}

/// The files under `dir`, by their path in it, with `/` between its parts.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn read(dir: &Path, prefix: &str, into: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = format!("{prefix}{}", entry.file_name().to_str().unwrap());
            if entry.file_type().unwrap().is_dir() {
                read(&entry.path(), &format!("{name}/"), into);
            } else {
                into.insert(name, fs::read(entry.path()).unwrap());
            }
        }
    }
    let mut found = BTreeMap::new();
    read(dir, "", &mut found);
    found
}

#[test]
fn an_export_is_the_sessions_files_as_the_agent_had_them() {
    let mut bench = Bench::new(LocationKind::Local);
    let written = bench.session();
    let key = written.key;
    let project = bench.tree.path(&key).parent().unwrap().to_path_buf();
    let had = files(&project);
    assert!(had.len() >= 3, "{:?}", had.keys());

    let exported = bench.export(&bench.the_one(), &bench.exports()).unwrap();
    assert_eq!(exported.folder, bench.exports().join(NAME));
    assert_eq!(files(&exported.folder), had);
    assert_eq!(
        (exported.files, exported.bytes),
        (
            had.len(),
            had.values().map(|bytes| bytes.len() as u64).sum::<u64>()
        )
    );
    let transcript = exported.transcript.clone().unwrap();
    assert_eq!(
        transcript,
        exported.folder.join(key.rsplit('/').next().unwrap())
    );
    /* It goes on from the exported file, in the folder it worked in. */
    let resume = exported.resume.unwrap();
    assert_eq!(resume.at, RunAt::Location(bench.location.clone()));
    assert_eq!(
        resume.command,
        bench.command(Some(PROJECT), Resumed::File(transcript.to_str().unwrap()))
    );

    /* The same again goes beside it. */
    let again = bench.export(&bench.the_one(), &bench.exports()).unwrap();
    assert_eq!(again.folder, bench.exports().join(format!("{NAME} (2)")));
    assert_eq!(files(&again.folder), had);
    /* And what the agent has is as it was. */
    assert_eq!(files(&project), had);
}

#[test]
fn a_session_gone_from_its_place_is_exported_and_continued_from_the_export() {
    let mut bench = Bench::new(LocationKind::Local);
    let written = bench.session();
    assert_eq!(
        bench.resume(&bench.the_one()),
        Resumable::With(Resume {
            command: bench.command(Some(PROJECT), Resumed::Conversation(&written.id)),
            at: RunAt::Location(bench.location.clone()),
        })
    );

    let project = bench.tree.path(&written.key);
    let project = project.parent().unwrap();
    let had = files(project);
    fs::remove_dir_all(project).unwrap();
    bench.sync();
    let session = bench.the_one();
    assert_eq!(bench.resume(&session), Resumable::Gone);
    let exported = bench.export(&session, &bench.exports()).unwrap();
    assert_eq!(files(&exported.folder), had);
    assert!(exported.resume.is_some());
}

#[test]
fn an_export_is_never_made_in_the_archive_or_where_an_agent_keeps_its_own() {
    let mut bench = Bench::new(LocationKind::Local);
    let written = bench.session();
    let session = bench.the_one();
    let archive = bench.dir.path().join("archive");
    let before = files(&archive.join("files"));
    for into in [archive.clone(), archive.join("files")] {
        assert!(matches!(
            bench.export(&session, &into),
            Err(ExportError::InArchive)
        ));
    }
    assert_eq!(files(&archive.join("files")), before);

    /* The location is this machine only where its root is one of this machine's paths, as it
    is when no test shell stands between. */
    let project = bench.tree.path(&written.key);
    let project = project.parent().unwrap();
    let root = bench.archive.catalogue().providers_at(&bench.location);
    let root = root.unwrap()[0].root.clone().unwrap();
    if Path::new(&root).is_absolute() && Path::new(&root).is_dir() {
        let had = files(project);
        for into in [project, project.parent().unwrap()] {
            assert!(matches!(
                bench.export(&session, into),
                Err(ExportError::InAgents(name)) if name == bench.location().name
            ));
        }
        assert_eq!(files(project), had);
    }
    assert_eq!(fs::read_dir(bench.exports()).unwrap().count(), 0);

    /* Nowhere at all. */
    assert!(matches!(
        bench.export(&session, &bench.dir.path().join("missing")),
        Err(ExportError::Write { .. })
    ));
}

#[test]
fn a_session_from_a_host_is_continued_there_and_its_export_here() {
    let mut bench = Bench::new(LocationKind::Ssh {
        host: "user@macbook".to_string(),
    });
    bench.session();
    let session = bench.the_one();
    let Resumable::With(there) = bench.resume(&session) else {
        panic!("its agent can continue it");
    };
    assert_eq!(there.at, RunAt::Location(bench.location.clone()));
    /* The host has no path to this machine's files, nor this machine its folder. */
    let exported = bench.export(&session, &bench.exports()).unwrap();
    let here = exported.resume.unwrap();
    assert_eq!(here.at, RunAt::Here);
    let transcript = exported.transcript.unwrap();
    assert_eq!(
        here.command,
        bench.command(None, Resumed::File(transcript.to_str().unwrap()))
    );
}

#[test]
fn a_damaged_file_leaves_no_export() {
    let mut bench = Bench::new(LocationKind::Local);
    bench.session();
    let session = bench.the_one();
    let segments = bench.dir.path().join("archive").join("files");
    for (path, _) in files(&segments) {
        if path.ends_with(".zst") {
            let path = segments.join(path);
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "a scratch file, removed with its folder"
            )]
            permissions.set_readonly(false);
            fs::set_permissions(&path, permissions).unwrap();
            fs::write(&path, b"not what was stored").unwrap();
        }
    }
    assert!(matches!(
        bench.export(&session, &bench.exports()),
        Err(ExportError::Unread { .. })
    ));
    assert_eq!(fs::read_dir(bench.exports()).unwrap().count(), 0);
}
