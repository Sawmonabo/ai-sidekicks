use std::cell::RefCell;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::json;
use sidekicks_platforms::HeldFolder;
use tokio_util::sync::CancellationToken;

use super::{
    CopiedIndex, CopiedIndexCheck, LiveGitFolders, MirrorCopySource, MirrorDirectory, MirrorError,
    MirrorReport, MirrorRoot, UnwrittenGitFolders, bring_level, copy_file, in_progress_path,
    mirror_roots, prepare_mirror_folder, probe_time_precision,
};

thread_local! {
    // What a git folder's copy runs, on the copying thread, each time it has listed `pack` and
    // `info`; none outside a test that sets it.
    static ON_OBJECT_LISTING: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
}
// Git folders whose hold runs `on_hold` the first time a copy takes it, held or not as `is_held`
// says; their indexes always check whole.
struct OnFirstHold {
    on_hold: Box<dyn Fn() + Send + Sync>,
    is_held: bool,
    is_run: AtomicBool,
}

// A changed file is copied with its modification time, a same-size rewrite a second later
// among them, since this folder keeps finer times than a second; a file whose source is gone,
// and a root no longer listed, are deleted; a third run copies nothing. Each root is found
// under the home it is given. Killed by the size-and-time compare dropped, by a blanket
// tolerance of two seconds, by the modification time not kept, and by the removal of gone
// copies dropped.
#[test]
fn a_run_copies_what_changed_and_deletes_what_is_gone() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path();
    let workspace = scratch.path().join("workspace");
    fs::create_dir_all(workspace.join("notes")).expect("the source folder is made");
    fs::write(workspace.join("notes/kept.md"), b"kept").expect("written");
    fs::write(workspace.join("notes/changed.md"), b"first").expect("written");
    fs::write(workspace.join("gone.md"), b"gone").expect("written");
    let settings = scratch.path().join("machine-settings.json");
    fs::write(&settings, b"{}").expect("written");
    let mirror = scratch.path().join("backups/mirror");
    let destination = prepare_mirror_folder(&mirror).expect("a private mirror");
    let roots = [
        MirrorRoot::new("workspace".to_owned(), Path::new("workspace")).expect("a root"),
        MirrorRoot::new("settings".to_owned(), Path::new("machine-settings.json")).expect("a root"),
    ];
    let stop = CancellationToken::new();
    let first = mirror_roots(
        &destination,
        || Ok(()),
        home,
        &roots,
        &UnwrittenGitFolders,
        &stop,
    )
    .expect("the first run copies");
    assert_eq!(first.copied_files, 4);
    assert_eq!(fs::read(mirror.join("settings")).expect("read"), b"{}");

    // The rewritten file keeps its size and is written a second after its copy's time.
    let rewritten = workspace.join("notes/kept.md");
    let rewritten_time = modified(&rewritten) + Duration::from_secs(1);
    fs::write(&rewritten, b"KEPT").expect("written");
    File::options()
        .write(true)
        .open(&rewritten)
        .and_then(|file| file.set_modified(rewritten_time))
        .expect("the source's time is set");
    fs::write(workspace.join("notes/changed.md"), b"second, longer").expect("written");
    fs::remove_file(workspace.join("gone.md")).expect("removed");
    let listed = [roots[0].clone()];

    let second = mirror_roots(
        &destination,
        || Ok(()),
        home,
        &listed,
        &UnwrittenGitFolders,
        &stop,
    )
    .expect("the second run copies");

    assert_eq!(
        second,
        MirrorReport {
            copied_files: 2,
            copied_bytes: 18,
            removed_entries: 2,
            skipped_folders: Vec::new(),
        }
    );
    assert_eq!(
        fs::read(mirror.join("workspace/notes/kept.md")).expect("read"),
        b"KEPT"
    );
    let changed_copy = mirror.join("workspace/notes/changed.md");
    assert_eq!(fs::read(&changed_copy).expect("read"), b"second, longer");
    assert_eq!(
        modified(&changed_copy),
        modified(&workspace.join("notes/changed.md"))
    );
    assert!(!mirror.join("workspace/gone.md").exists());
    assert!(!mirror.join("settings").exists());
    assert_eq!(
        mirror_roots(
            &destination,
            || Ok(()),
            home,
            &listed,
            &UnwrittenGitFolders,
            &stop
        )
        .expect("the third run reads"),
        MirrorReport::default()
    );
}

#[test]
fn a_run_leaves_unrelated_folders_and_link_targets_untouched() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path();
    let stop = CancellationToken::new();
    let run = |folder: &Path| {
        let destination = prepare_mirror_folder(folder).map_err(|source| MirrorError::Io {
            path: folder.to_owned(),
            source,
        })?;
        mirror_roots(
            &destination,
            || Ok(()),
            home,
            &[],
            &UnwrittenGitFolders,
            &stop,
        )
    };
    let mirror = home.join("mirror");
    fs::create_dir(&mirror).expect("the person's folder is made");
    let note = mirror.join("note.md");
    fs::write(&note, b"original").expect("written");
    assert!(run(&mirror).is_err());
    assert_eq!(fs::read(&note).expect("the note remains"), b"original");

    let owned = home.join("owned");
    run(&owned).expect("a new mirror can be used");
    let link = home.join("linked");
    sidekicks_platforms::make_folder_link(&owned, &link).expect("the folder is linked");
    assert!(run(&link).is_err());

    sidekicks_platforms::make_folder_link(&mirror, &owned.join("project"))
        .expect("the project is linked in the mirror");
    assert!(run(&owned).is_err());
    assert_eq!(fs::read(note).expect("the note remains"), b"original");
}

// A backup's root list cannot direct the restore outside the home or the mirror.
#[test]
fn a_listed_root_outside_the_home_or_mirror_is_refused() {
    for listed in [
        json!({ "name": "notes", "source": "../outside" }),
        json!({ "name": "notes", "source": "/etc/hosts" }),
        json!({ "name": "notes", "source": "notes/../../outside" }),
        json!({ "name": "notes", "source": "" }),
        json!({ "name": "../notes", "source": "notes" }),
        json!({ "name": "..", "source": "notes" }),
        json!({ "name": super::MIRROR_OWNER, "source": "notes" }),
        json!({ "name": super::MIRROR_ROOTS_FILE_NAME, "source": "notes" }),
    ] {
        assert!(
            serde_json::from_value::<MirrorRoot>(listed.clone()).is_err(),
            "{listed}"
        );
    }
    let root: MirrorRoot =
        serde_json::from_value(json!({ "name": "notes", "source": ".agent/notes.md" }))
            .expect("a plain root reads");
    assert_eq!(
        root.place(Path::new("/home/other")),
        Path::new("/home/other/.agent/notes.md")
    );
}

// A copy the disk refuses partway leaves neither the file beside the copy nor the copy, so a
// full disk is not kept full until the next run. Killed by a failed copy that keeps its file.
#[test]
fn a_copy_that_fails_partway_leaves_no_file_beside_the_copy() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let source = scratch.path().join("source.md");
    fs::write(&source, b"the source's bytes").expect("written");
    let copy = scratch.path().join("copy.md");
    let copy_half_then_fail = |from: &Path, to: &Path| -> io::Result<u64> {
        let bytes = fs::read(from)?;
        fs::write(to, &bytes[..bytes.len() / 2])?;
        Err(io::Error::from(io::ErrorKind::StorageFull))
    };

    let failure = copy_file(
        &source,
        &copy,
        modified(&source),
        copy_half_then_fail,
        || Ok(()),
    )
    .expect_err("the copy fails");

    assert_eq!(failure.kind(), io::ErrorKind::StorageFull);
    assert!(!in_progress_path(&copy).exists());
    assert!(!copy.exists());
}

// A root copied from a folder outside the home folder is copied under its name, listed by its
// place alone, and restored there as plain files. The mirror drops a missing file only
// while its source folder is present.
#[test]
fn a_root_copied_from_another_folder_is_restored_to_its_own_place() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path().join("home");
    let place = home.join("data/restored-clones/s/v");
    let volume_folder = scratch.path().join("volume/s");
    fs::create_dir_all(&volume_folder).expect("the volume folder is made");
    fs::write(volume_folder.join("first"), b"first clone").expect("written");
    fs::write(volume_folder.join("second"), b"second clone").expect("written");
    let mirror = scratch.path().join("backups/mirror");
    let destination = prepare_mirror_folder(&mirror).expect("a private mirror");
    let roots = [
        MirrorRoot::under_home("restored-clones-s-v".to_owned(), &home, &place)
            .expect("a root")
            .copied_from(
                MirrorDirectory::clones(
                    volume_folder.parent().expect("a volume"),
                    &volume_folder,
                    &HeldFolder::open(&volume_folder).expect("held"),
                )
                .expect("the clone folder"),
            ),
    ];
    let stop = CancellationToken::new();

    let first = mirror_roots(
        &destination,
        || Ok(()),
        &home,
        &roots,
        &UnwrittenGitFolders,
        &stop,
    )
    .expect("the first run copies");

    assert_eq!(first.copied_files, 2);
    let copy = mirror.join("restored-clones-s-v");
    assert_eq!(fs::read(copy.join("first")).expect("read"), b"first clone");
    assert_eq!(
        fs::read(copy.join("second")).expect("read"),
        b"second clone"
    );
    assert_eq!(
        serde_json::to_value(&roots).expect("the list serializes"),
        json!([{ "name": "restored-clones-s-v", "source": "data/restored-clones/s/v" }])
    );
    fs::create_dir_all(place.parent().expect("a staging parent")).expect("the parent is made");
    let precision = probe_time_precision(&home).expect("the home's precision is probed");
    let restored = MirrorDirectory::clones(&mirror, &copy, &HeldFolder::open(&copy).expect("held"))
        .expect("the archived clones");
    bring_level(
        &copy,
        &MirrorCopySource::Selected(restored),
        &place,
        precision,
        &stop,
    )
    .expect("the restore writes the place");
    assert_eq!(fs::read(place.join("first")).expect("read"), b"first clone");
    assert_eq!(
        fs::read(place.join("second")).expect("read"),
        b"second clone"
    );
    assert!(
        fs::symlink_metadata(place.join("second"))
            .expect("the restored copy reads")
            .is_file()
    );

    fs::remove_file(volume_folder.join("second")).expect("removed");
    let second = mirror_roots(
        &destination,
        || Ok(()),
        &home,
        &roots,
        &UnwrittenGitFolders,
        &stop,
    )
    .expect("the second run copies");

    assert_eq!(second.removed_entries, 1);
    assert!(copy.join("first").exists());
    assert!(!copy.join("second").exists());

    fs::remove_dir_all(&volume_folder).expect("the volume folder is gone");
    let kept = mirror_roots(
        &destination,
        || Ok(()),
        &home,
        &[roots[0].clone().kept_as_is()],
        &UnwrittenGitFolders,
        &stop,
    )
    .expect("a root marked as kept is skipped");
    let away = mirror_roots(
        &destination,
        || Ok(()),
        &home,
        &roots,
        &UnwrittenGitFolders,
        &stop,
    )
    .expect("a root whose source is away is skipped");

    assert_eq!(kept, MirrorReport::default());
    assert_eq!(away.skipped_folders, [volume_folder]);
    assert_eq!(away.removed_entries, 0);
    assert_eq!(
        fs::read(copy.join("first")).expect("the copy is kept"),
        b"first clone"
    );
}

// A backup's copy cut short beside a ref is a name git never reads, so the mirror's repository
// lists only its ref; a restore copies no such leftover into a place and removes the one a restore
// cut short left there. Killed by the in-progress name without its leading `.` (git lists the
// leftover as a ref), by the leftover copied (the place holds the copy's), and by the place's
// leftover kept.
#[test]
fn a_restores_leftovers_are_never_read_as_refs_and_its_next_pass_removes_them() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let copy = scratch.path().join("copy");
    fs::create_dir_all(&copy).expect("the copy's folder is made");
    git_in(&copy, &["init", "--quiet"]);
    fs::write(copy.join("notes.md"), b"notes").expect("written");
    git_in(&copy, &["add", "notes.md"]);
    git_in(&copy, &["commit", "--quiet", "-m", "first"]);
    let copied_main = copy.join(".git/refs/heads/main");
    let commit = fs::read(&copied_main).expect("main is a loose ref");
    fs::write(in_progress_path(&copied_main), &commit).expect("the backup's leftover is written");
    let place = scratch.path().join("place");
    let topic = place.join(".git/refs/heads/topic");
    fs::create_dir_all(topic.parent().expect("a ref has a folder")).expect("made");
    let restore_leftover = in_progress_path(&topic);
    fs::write(&restore_leftover, &commit).expect("the restore's leftover is written");
    let refs = ["for-each-ref", "--format=%(refname)"];

    let copied_refs = git_in(&copy, &refs);
    let precision = probe_time_precision(scratch.path()).expect("the precision is probed");
    bring_level(
        &copy,
        &MirrorCopySource::Place,
        &place,
        precision,
        &CancellationToken::new(),
    )
    .expect("the restore writes the place");

    assert_eq!(copied_refs, "refs/heads/main\n");
    let placed_main = place.join(".git/refs/heads/main");
    assert_eq!(fs::read(&placed_main).expect("main is restored"), commit);
    assert!(!in_progress_path(&placed_main).exists());
    assert!(!restore_leftover.exists());
    assert_eq!(git_in(&place, &refs), "refs/heads/main\n");
}

// A drive taken away while a git folder on it is copied, once the leveling's first check passed,
// keeps the git folder's copy and names the folder skipped. Killed by the removal's own check of
// the folder dropped (the git folder's copy is removed).
#[test]
fn a_folder_taken_away_during_the_copy_keeps_its_copy() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path().join("home");
    let place = home.join("data/restored-clones/s/v");
    let volume_folder = scratch.path().join("volume/s");
    make_repository(&volume_folder.join("clone"));
    let mirror = scratch.path().join("backups/mirror");
    let destination = prepare_mirror_folder(&mirror).expect("a private mirror");
    let roots = [
        MirrorRoot::under_home("restored-clones-s-v".to_owned(), &home, &place)
            .expect("a root")
            .copied_from(
                MirrorDirectory::select(scratch.path(), &volume_folder)
                    .expect("the volume reads")
                    .expect("the volume is present"),
            ),
    ];
    let stop = CancellationToken::new();
    mirror_roots(
        &destination,
        || Ok(()),
        &home,
        &roots,
        &UnwrittenGitFolders,
        &stop,
    )
    .expect("the first run copies");
    let taken_away = volume_folder.clone();
    let unplugged = OnFirstHold {
        on_hold: Box::new(move || {
            fs::remove_dir_all(&taken_away).expect("the volume folder is taken away");
        }),
        is_held: false,
        is_run: AtomicBool::new(false),
    };

    let away = mirror_roots(&destination, || Ok(()), &home, &roots, &unplugged, &stop)
        .expect("the run reads");

    assert_eq!(away.skipped_folders, [volume_folder]);
    assert_eq!(away.removed_entries, 0);
    let copied = mirror.join("restored-clones-s-v/clone");
    assert_eq!(git_in(&copied, &["log", "--format=%s"]), "first\n");
}

// A held git folder whose ref is deleted, and its objects pruned, between the ref's read and the
// hold copies the refs again, so the copy names only objects it holds. Killed by the refs not read
// again once the hold is taken (the copy keeps `topic` over a commit it lacks).
#[test]
fn a_held_folders_refs_moved_before_its_hold_are_read_again() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path().join("home");
    let place = home.join("data/repository");
    make_repository(&place);
    git_in(&place, &["switch", "--quiet", "-c", "topic"]);
    fs::write(place.join("topic.md"), b"topic").expect("written");
    git_in(&place, &["add", "topic.md"]);
    git_in(&place, &["commit", "--quiet", "-m", "topic"]);
    git_in(&place, &["switch", "--quiet", "main"]);
    let mirror = scratch.path().join("backups/mirror");
    let destination = prepare_mirror_folder(&mirror).expect("a private mirror");
    let roots = [MirrorRoot::under_home("repository".to_owned(), &home, &place).expect("a root")];
    let pruned: PathBuf = place;
    let moved = OnFirstHold {
        on_hold: Box::new(move || {
            git_in(&pruned, &["branch", "--quiet", "-D", "topic"]);
            git_in(&pruned, &["reflog", "expire", "--expire=now", "--all"]);
            git_in(&pruned, &["gc", "--quiet", "--prune=now"]);
        }),
        is_held: true,
        is_run: AtomicBool::new(false),
    };

    mirror_roots(
        &destination,
        || Ok(()),
        &home,
        &roots,
        &moved,
        &CancellationToken::new(),
    )
    .expect("the run copies");

    let copied = mirror.join("repository");
    assert_eq!(
        git_in(&copied, &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main\n"
    );
    git_in(&copied, &["fsck", "--connectivity-only", "--no-dangling"]);
}

// A live repository whose packs git expires between their listing and their copy, as
// `multi-pack-index expire` removes the packs a newer one covers with no pack written, is copied
// whole: the round runs again over the packs that are left. Killed by a pack that vanished with
// none new listed read as the folder deleted (the repository's copy is removed).
#[test]
fn a_repository_whose_packs_expire_during_its_copy_is_copied_whole() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path().join("home");
    let place = home.join("data/repository");
    make_repository(&place);
    git_in(&place, &["repack", "-q"]);
    fs::write(place.join("second.md"), b"second").expect("written");
    git_in(&place, &["add", "second.md"]);
    git_in(&place, &["commit", "--quiet", "-m", "second"]);
    git_in(&place, &["repack", "-q"]);
    let mirror = scratch.path().join("backups/mirror");
    let destination = prepare_mirror_folder(&mirror).expect("a private mirror");
    let roots = [MirrorRoot::under_home("repository".to_owned(), &home, &place).expect("a root")];
    let stop = CancellationToken::new();
    let pack_folder = place.join(".git/objects/pack");
    let expired: Vec<PathBuf> = fs::read_dir(&pack_folder)
        .expect("the pack folder reads")
        .map(|entry| entry.expect("an entry reads").path())
        .collect();
    assert!(
        expired
            .iter()
            .filter(|path| path.extension() == Some("pack".as_ref()))
            .count()
            >= 2
    );
    // One pack holding everything, as `repack -a` without `-d` leaves it beside the older packs.
    git_in(&place, &["repack", "-a", "-q"]);
    let mut is_expired = false;
    ON_OBJECT_LISTING.set(Some(Box::new(move || {
        if !std::mem::replace(&mut is_expired, true) {
            for path in &expired {
                fs::remove_file(path).expect("an older pack's file is removed");
            }
        }
    })));

    let report = mirror_roots(
        &destination,
        || Ok(()),
        &home,
        &roots,
        &UnwrittenGitFolders,
        &stop,
    );
    ON_OBJECT_LISTING.set(None);

    assert_eq!(
        report.expect("the run reads").skipped_folders,
        Vec::<PathBuf>::new()
    );
    let copied = mirror.join("repository");
    assert_eq!(git_in(&copied, &["log", "--format=%s"]), "second\nfirst\n");
    git_in(&copied, &["fsck", "--connectivity-only", "--no-dangling"]);
}

fn modified(path: &Path) -> std::time::SystemTime {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .expect("the test reads a modification time")
}

// Runs git from the path with `arguments` in `folder`, under the test's identity and the files ref
// format, since the store holds no git runner. Every inherited `GIT_` variable is dropped, as the
// runner drops those that point git at another repository, so a call never reaches the caller's.
// Answers what git printed.
fn git_in(folder: &Path, arguments: &[&str]) -> String {
    let mut command = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            command.env_remove(name);
        }
    }
    let output = command
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "init.defaultRefFormat=files",
        ])
        .arg("-C")
        .arg(folder)
        .args(arguments)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git prints text")
}

impl LiveGitFolders for OnFirstHold {
    fn hold(
        &self,
        _git_folder: &Path,
        _stop: &CancellationToken,
    ) -> Result<Option<Box<dyn Send + '_>>, MirrorError> {
        if !self.is_run.swap(true, Ordering::SeqCst) {
            (self.on_hold)();
        }
        Ok(self.is_held.then(|| Box::new(()) as Box<dyn Send>))
    }

    fn check_copied_indexes(
        &self,
        _git_folder: &Path,
        _copy_objects: &Path,
        _indexes: &[CopiedIndex],
        _stop: &CancellationToken,
    ) -> Result<CopiedIndexCheck, MirrorError> {
        Ok(CopiedIndexCheck::Whole)
    }
}

// A repository at `folder` with one commit on `main`.
fn make_repository(folder: &Path) {
    fs::create_dir_all(folder).expect("the repository's folder is made");
    git_in(folder, &["init", "--quiet"]);
    fs::write(folder.join("notes.md"), b"notes").expect("written");
    git_in(folder, &["add", "notes.md"]);
    git_in(folder, &["commit", "--quiet", "-m", "first"]);
}

// Runs the test's step set for the point after a git folder's copy listed `pack` and `info`.
pub(super) fn pass_object_listing() {
    ON_OBJECT_LISTING.with_borrow_mut(|step| {
        if let Some(step) = step {
            step();
        }
    });
}
