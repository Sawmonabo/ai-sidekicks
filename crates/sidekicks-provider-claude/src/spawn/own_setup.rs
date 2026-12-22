//! The person's own Claude Code setup handed to an account's config folder, where Claude Code reads
//! it itself as its user level, as in their terminal: their `CLAUDE.md` linked (where the system
//! refuses a file link, a file holding one import line of it), each of their `rules`, `commands`
//! and `output-styles` folders linked, a real `skills` folder holding a link to each entry of
//! theirs but `synced` and `.trash`, and a read-only copy of their `settings.json`, its bytes as
//! they are except for the installed marketplace revisions. Each account receives the setup
//! when the daemon starts and before a process starts there. A watch refreshes those folders
//! on changes until sign-out or removal. Only what the hand-over makes is
//! removed or replaced: a link at one of those names leading into their folder, a one-line import
//! of a file there, and the settings copy. Any other file, link or folder at such a name, as a
//! session or an installer makes one, is left as it stands, and their own folder is never written.

use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Weak};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{
    LeftoverSweep, PathRules, create_file_atomically, is_link_refusal, make_file_link,
    make_folder_link, remove_link,
};
use sidekicks_provider::account::credential_home::home_path;
use sidekicks_provider::driver::DriverServices;
use sidekicks_std::file::atomic_write::write_and_flush_if_changed;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_workspace::file_watch::{
    FileWatch, FileWatchError, FileWatchNotice, WalkFilter, WatchedRoot,
};
use tokio_util::task::AbortOnDropHandle;

use crate::mcp::config::trust::sync_claude_project_trust;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::spawn::environment::claude_config_folder;

// The person's instructions, linked, or imported where the system refuses a file link.
const INSTRUCTIONS_FILE: &str = "CLAUDE.md";

// The person's folders each linked whole.
const LINKED_FOLDERS: [&str; 3] = ["rules", "commands", "output-styles"];

// The person's skills, each entry linked on its own inside a real folder, since Claude Code's own
// sync writes into that folder.
const SKILLS_FOLDER: &str = "skills";

// The entries of the skills folder that Claude Code's own sync and removals keep, never linked.
const UNLINKED_SKILL_ENTRIES: [&str; 2] = ["synced", ".trash"];

// The settings copy's mode: read by its owner alone and written by no one, so the person's
// settings change only in their own file.
const SETTINGS_COPY_MODE: u32 = 0o400;

// The mode of the file holding the import line.
const IMPORT_LINE_MODE: u32 = 0o600;

/// The person's own setup, handed to account folders: where their config folder is, and every
/// account folder handed over to since the daemon's start, with the one watch that hands each over
/// again when the person's files change.
pub(crate) struct ClaudeOwnSetup {
    login: Option<sidekicks_platforms::LoginEnvironment>,
    data_folder: PathBuf,
    pool: Arc<DatabaseReadPool>,
    // Held across each hand-over and refresh, so two never write one account folder at once.
    handed_over: tokio::sync::Mutex<HandedOverFolders>,
}

/// Why the person's own setup could not be handed to an account folder.
#[derive(Debug, thiserror::Error)]
#[error(
    "Claude Code's account setup could not be applied at {}",
    .place.display()
)]
pub(crate) struct ClaudeOwnSetupError {
    /// The entry of the account folder that failed, or the folder itself.
    place: PathBuf,
    /// The file system's failure.
    #[source]
    failure: io::Error,
}

// The account folders handed over to, and the watch over the person's config folder while one
// runs.
#[derive(Default)]
struct HandedOverFolders {
    // Each account changes source at its next launch. A running account keeps its own links.
    account_folders: BTreeMap<PathBuf, PathBuf>,
    watch: Option<(PathBuf, AbortOnDropHandle<()>)>,
}

// What stands at one name of an account folder, never followed through a link: a link the
// hand-over made, with where it leads, or any other entry.
enum Standing {
    Nothing,
    OwnLink(PathBuf),
    OtherLink,
    File,
    Folder,
}

impl ClaudeOwnSetup {
    /// Keeps a settings copy from exposing an install while its options are being saved.
    pub(crate) async fn hold_changes(&self) -> impl Send + use<'_> {
        self.handed_over.lock().await
    }

    /// Reads the person's config folder at each start. Isolated processes pass no login and
    /// never copy the person's settings.
    pub(crate) fn new(
        login: Option<sidekicks_platforms::LoginEnvironment>,
        services: &DriverServices,
    ) -> Self {
        Self {
            login,
            data_folder: services.data_folder.clone(),
            pool: Arc::clone(&services.pool),
            handed_over: tokio::sync::Mutex::default(),
        }
    }

    /// Stops updating this account before a reset empties it or removal leaves it behind.
    /// An ongoing settings copy finishes under the same lock first.
    pub(crate) async fn forget_account(&self, account: &ProviderAccountId) {
        let mut folders = self.handed_over.lock().await;
        folders
            .account_folders
            .remove(&home_path(&self.data_folder, account));
        if folders.account_folders.is_empty() {
            folders.watch = None;
        }
    }

    /// Applies the attached folders under the same lock at startup, on project changes and
    /// before a launch, so a delayed update cannot restore a revoked grant.
    pub(crate) async fn sync_project_trust(
        &self,
        account_folder: &Path,
        environment: &[(String, String)],
    ) -> Result<(), ClaudeOwnSetupError> {
        let _hold = self.handed_over.lock().await;
        sync_claude_project_trust(&self.pool, &self.data_folder, account_folder, environment)
            .await
            .map_err(failure_at(account_folder))
    }

    /// Hands the setup to `account_folder` before a process starts on it, each entry compared and
    /// only what differs replaced, and keeps handing it over as the person's files change, the
    /// watch started first where none runs and their config folder exists. An account folder not
    /// there, or a person with no home known, is handed nothing. Fails as an entry cannot be read,
    /// made or replaced.
    pub(crate) async fn hand_over(
        self: &Arc<Self>,
        account_folder: &Path,
    ) -> Result<(), ClaudeOwnSetupError> {
        let Some(login) = self.login.clone() else {
            return Ok(());
        };
        // On a task of its own, so a caller that stops waiting never frees the lock while the
        // hand-over still writes.
        let own_setup = Arc::clone(self);
        let place = account_folder.to_path_buf();
        tokio::spawn(async move { own_setup.hand_over_holding_lock(&login, &place).await })
            .await
            .map_err(|failure| failure_at(account_folder)(io::Error::other(failure)))?
    }

    // `hand_over` under the one lock every hand-over and refresh takes, so no two ever write one
    // account folder at once.
    async fn hand_over_holding_lock(
        self: &Arc<Self>,
        login: &sidekicks_platforms::LoginEnvironment,
        account_folder: &Path,
    ) -> Result<(), ClaudeOwnSetupError> {
        let mut handed_over = self.handed_over.lock().await;
        let Some(own_folder) = claude_config_folder(&login.snapshot(), PathRules::NATIVE) else {
            return Ok(());
        };
        // Started before the hand-over, so a change made while it runs is told.
        self.keep_watch(&own_folder, &mut handed_over).await;
        let previous = handed_over
            .account_folders
            .get(account_folder)
            .unwrap_or(&own_folder);
        if hand_over_on_blocking_thread(&own_folder, account_folder, previous).await? {
            handed_over
                .account_folders
                .insert(account_folder.to_path_buf(), own_folder);
        } else {
            handed_over.account_folders.remove(account_folder);
        }
        Ok(())
    }

    // Starts the watch over the person's config folder where none runs, a failed one included; a
    // folder not made yet is watched from the first start after it is.
    async fn keep_watch(self: &Arc<Self>, own_folder: &Path, handed_over: &mut HandedOverFolders) {
        if handed_over
            .watch
            .as_ref()
            .is_some_and(|(root, watch)| root == own_folder && !watch.is_finished())
        {
            return;
        }
        handed_over.watch = None;
        let root = WatchedRoot {
            path: own_folder.to_path_buf(),
            filter: own_setup_filter(),
        };
        match <FileWatch>::start(vec![root]).await {
            Ok((watch, _feed)) => {
                let task = tokio::spawn(refresh_on_changes(
                    Arc::downgrade(self),
                    own_folder.to_path_buf(),
                    watch,
                ));
                handed_over.watch = Some((own_folder.to_path_buf(), AbortOnDropHandle::new(task)));
            }
            Err(FileWatchError::RootUnresolved { source, .. })
                if source.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the person's own Claude Code setup is not watched, so a change of theirs reaches \
                 an account at its next start"
            ),
        }
    }

    // Hands the setup over again to every account folder handed over to, after a change of the
    // person's files; a failure is logged with its cause, the folder's next start handing it over,
    // and a folder gone is dropped.
    async fn refresh(&self, own_folder: &Path) {
        let mut handed_over = self.handed_over.lock().await;
        let account_folders: Vec<PathBuf> = handed_over
            .account_folders
            .iter()
            .filter(|(_, root)| root.as_path() == own_folder)
            .map(|(account, _)| account.clone())
            .collect();
        for account_folder in account_folders {
            match hand_over_on_blocking_thread(own_folder, &account_folder, own_folder).await {
                Ok(true) => {}
                Ok(false) => {
                    handed_over.account_folders.remove(&account_folder);
                }
                Err(error) => tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the person's own Claude Code setup could not be handed over again after a \
                     change of theirs; the folder's next start hands it over"
                ),
            }
        }
    }
}

// `hand_over_claude_own_setup` on a blocking thread.
async fn hand_over_on_blocking_thread(
    own_folder: &Path,
    account_folder: &Path,
    previous: &Path,
) -> Result<bool, ClaudeOwnSetupError> {
    let (own_folder, place) = (own_folder.to_path_buf(), account_folder.to_path_buf());
    let previous = previous.to_path_buf();
    run_on_blocking_thread(move || Ok(hand_over_claude_own_setup(&own_folder, &place, &previous)))
        .await
        .map_err(io::Error::from)
        .map_err(failure_at(account_folder))?
}

/// Hands the setup in `own_folder` to `account_folder`, each entry compared and only what differs
/// replaced; `false`, with nothing done, where the account folder is not there. Blocks. Fails at
/// the first entry that cannot be read, made or replaced.
fn hand_over_claude_own_setup(
    own_folder: &Path,
    account_folder: &Path,
    previous: &Path,
) -> Result<bool, ClaudeOwnSetupError> {
    match fs::symlink_metadata(account_folder) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(failure_at(account_folder)(
                io::ErrorKind::NotADirectory.into(),
            ));
        }
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(failure) => return Err(failure_at(account_folder)(failure)),
    }
    let place = |name: &str| account_folder.join(name);
    let instructions = own_folder.join(INSTRUCTIONS_FILE);
    place_instructions(
        previous,
        instructions.is_file().then_some(&*instructions),
        &place(INSTRUCTIONS_FILE),
    )
    .map_err(failure_at(&place(INSTRUCTIONS_FILE)))?;
    for name in LINKED_FOLDERS {
        let folder = own_folder.join(name);
        place_link(previous, folder.is_dir().then_some(&*folder), &place(name))
            .map_err(failure_at(&place(name)))?;
    }
    place_skills(
        previous,
        &own_folder.join(SKILLS_FOLDER),
        &place(SKILLS_FOLDER),
    )
    .map_err(failure_at(&place(SKILLS_FOLDER)))?;
    place_settings_copy(
        &own_folder.join(CLAUDE_USER_SETTINGS_FILE),
        &place(CLAUDE_USER_SETTINGS_FILE),
    )
    .map_err(failure_at(&place(CLAUDE_USER_SETTINGS_FILE)))?;
    Ok(true)
}

// Makes `place` a link to the person's `CLAUDE.md` at `source`, where given, and where the system
// refuses a file link, a file holding the one line that imports it. A link or import line of ours
// that leads elsewhere is replaced, and removed where no source is given; any other file, link or
// folder at `place` stays.
fn place_instructions(own_folder: &Path, source: Option<&Path>, place: &Path) -> io::Result<()> {
    match read_standing(own_folder, place)? {
        Standing::Folder | Standing::OtherLink => return Ok(()),
        Standing::File => {
            let text = fs::read(place)?;
            if !is_own_import_line(own_folder, &text) {
                return Ok(());
            }
            if source.is_some_and(|source| text == compose_import_line(source)) {
                return Ok(());
            }
            fs::remove_file(place)?;
        }
        Standing::OwnLink(target) => {
            if source.is_some_and(|source| target == source) {
                return Ok(());
            }
            remove_link(place)?;
        }
        Standing::Nothing => {}
    }
    let Some(source) = source else {
        return Ok(());
    };
    match make_file_link(source, place) {
        Err(refusal) if is_link_refusal(&refusal) => create_file_atomically(
            place,
            &compose_import_line(source),
            IMPORT_LINE_MODE,
            LeftoverSweep::Unswept,
        )
        .map_err(io::Error::other),
        made => made,
    }
}

// Makes `place` a real folder holding a link to each entry of the person's skills folder at
// `source` but those Claude Code's sync keeps, where it holds any: a link of ours there to an
// entry no longer theirs is removed, and any other entry, as a session or an installer makes one,
// stays. A link of ours over the whole folder is replaced by the real folder; any other file or
// link at `place` stays.
fn place_skills(own_folder: &Path, source: &Path, place: &Path) -> io::Result<()> {
    let own_entries = read_skill_entries(source)?;
    match read_standing(own_folder, place)? {
        Standing::File | Standing::OtherLink => return Ok(()),
        Standing::OwnLink(_) => {
            remove_link(place)?;
            if own_entries.is_empty() {
                return Ok(());
            }
            fs::create_dir(place)?;
        }
        Standing::Nothing => {
            if own_entries.is_empty() {
                return Ok(());
            }
            fs::create_dir(place)?;
        }
        Standing::Folder => {}
    }
    for entry in fs::read_dir(place)? {
        let entry_place = entry?.path();
        let is_theirs = entry_place
            .file_name()
            .is_some_and(|name| own_entries.iter().any(|(own, _)| own == name));
        if !is_theirs
            && matches!(
                read_standing(own_folder, &entry_place)?,
                Standing::OwnLink(_)
            )
        {
            remove_link(&entry_place)?;
        }
    }
    for (name, source) in own_entries {
        match place_link(own_folder, Some(&source), &place.join(name)) {
            // A skill that is a file has no link where the system refuses one, as no file is one.
            Err(refusal) if is_link_refusal(&refusal) => tracing::debug!(
                skill = %source.display(),
                "an entry of the person's skills folder is not linked, since the system refuses \
                 a file link"
            ),
            placed => placed?,
        }
    }
    Ok(())
}

// Each entry of the person's skills folder at `source` but those Claude Code's own sync keeps,
// by name with its path; none where no folder is there.
fn read_skill_entries(source: &Path) -> io::Result<Vec<(OsString, PathBuf)>> {
    let entries = match fs::read_dir(source) {
        Ok(entries) => entries,
        Err(missing)
            if matches!(
                missing.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(failure) => return Err(failure),
    };
    let mut own_entries = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if !UNLINKED_SKILL_ENTRIES
            .iter()
            .any(|unlinked| name == *unlinked)
        {
            own_entries.push((name, entry.path()));
        }
    }
    Ok(own_entries)
}

// Makes `place` a link to `source`, where given, a folder link to a folder and a file link to
// anything else, replacing a link of ours that leads elsewhere, and removes a link of ours where
// no source is given; any other file, link or folder at `place` stays, and the person's entry is
// then not handed over there.
fn place_link(own_folder: &Path, source: Option<&Path>, place: &Path) -> io::Result<()> {
    match read_standing(own_folder, place)? {
        Standing::File | Standing::Folder | Standing::OtherLink => return Ok(()),
        Standing::OwnLink(target) => {
            if source.is_some_and(|source| target == source) {
                return Ok(());
            }
            remove_link(place)?;
        }
        Standing::Nothing => {}
    }
    let Some(source) = source else {
        return Ok(());
    };
    if source.is_dir() {
        make_folder_link(source, place)
    } else {
        make_file_link(source, place)
    }
}

// Makes `place` a read-only copy of the person's settings file at `source`, its bytes as they are,
// replaced whole and at once only where they differ, and removes the copy where they have none; a
// folder at `place` stays.
fn place_settings_copy(source: &Path, place: &Path) -> io::Result<()> {
    let own_bytes = match fs::read(source) {
        Ok(bytes) => Some(crate::plugins::accounts::pin(source, bytes)?),
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => None,
        Err(failure) => return Err(failure),
    };
    let metadata = match fs::symlink_metadata(place) {
        Ok(metadata) => Some(metadata),
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => None,
        Err(failure) => return Err(failure),
    };
    if metadata.as_ref().is_some_and(fs::Metadata::is_dir) {
        return Ok(());
    }
    let Some(own_bytes) = own_bytes else {
        return match metadata {
            Some(metadata) if metadata.file_type().is_symlink() => remove_link(place),
            Some(_) => fs::remove_file(place),
            None => Ok(()),
        };
    };
    write_and_flush_if_changed(place, &own_bytes, SETTINGS_COPY_MODE).map_err(io::Error::other)?;
    // Windows keeps no mode, so the copy is made read-only by its one attribute.
    let mut permissions = fs::symlink_metadata(place)?.permissions();
    if !permissions.readonly() {
        permissions.set_readonly(true);
        fs::set_permissions(place, permissions)?;
    }
    Ok(())
}

// What stands at `place`, never followed through a link: a link is ours where it leads into the
// person's config folder at `own_folder`, as only the hand-over makes one there.
fn read_standing(own_folder: &Path, place: &Path) -> io::Result<Standing> {
    match fs::symlink_metadata(place) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = fs::read_link(place)?;
            Ok(if target.starts_with(own_folder) {
                Standing::OwnLink(target)
            } else {
                Standing::OtherLink
            })
        }
        Ok(metadata) if metadata.is_dir() => Ok(Standing::Folder),
        Ok(_) => Ok(Standing::File),
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(Standing::Nothing),
        Err(failure) => Err(failure),
    }
}

// The one line that imports the file at `source`, its absolute path in forward slashes, which
// Claude Code reads on every system.
fn compose_import_line(source: &Path) -> Vec<u8> {
    let path = source
        .to_string_lossy()
        .replace(PathRules::NATIVE.separator(), "/");
    format!("@{path}\n").into_bytes()
}

// Whether `text` is one line importing a file in the person's config folder at `own_folder`, as
// the hand-over writes one.
fn is_own_import_line(own_folder: &Path, text: &[u8]) -> bool {
    let line = text.strip_suffix(b"\n").unwrap_or(text);
    line.strip_prefix(b"@")
        .and_then(|path| std::str::from_utf8(path).ok())
        .is_some_and(|path| !path.contains('\n') && Path::new(path).starts_with(own_folder))
}

// A failure at `place`.
fn failure_at(place: &Path) -> impl FnOnce(io::Error) -> ClaudeOwnSetupError {
    let place = place.to_path_buf();
    move |failure| ClaudeOwnSetupError { place, failure }
}

// What the watch keeps of the person's config folder: the folder itself, each entry the hand-over
// reads and each entry of the skills folder, so none of its many other folders takes a watch.
fn own_setup_filter() -> WalkFilter {
    WalkFilter::new(|relative_path: &Path| {
        let mut components = relative_path.components().map(Component::as_os_str);
        match (components.next(), components.next(), components.next()) {
            (None, _, _) => true,
            (Some(name), None, _) => [INSTRUCTIONS_FILE, CLAUDE_USER_SETTINGS_FILE, SKILLS_FOLDER]
                .iter()
                .chain(&LINKED_FOLDERS)
                .any(|handed_over| name == *handed_over),
            (Some(folder), Some(_), None) => folder == SKILLS_FOLDER,
            (Some(_), Some(_), Some(_)) => false,
        }
    })
}

// Hands the setup over again at each change the watch tells, until its owner is gone or the watch
// fails, which the next start sees and starts again.
async fn refresh_on_changes(
    own_setup: Weak<ClaudeOwnSetup>,
    own_folder: PathBuf,
    mut watch: FileWatch,
) {
    while let Some(notice) = watch.next_notice().await {
        match notice {
            FileWatchNotice::Changed(_) => {
                let Some(own_setup) = own_setup.upgrade() else {
                    return;
                };
                own_setup.refresh(&own_folder).await;
            }
            // The watch logs each folder the system's ceiling kept it from watching.
            FileWatchNotice::Incomplete => {}
            FileWatchNotice::Failed(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the watch of the person's own Claude Code setup failed; the next start \
                     watches it again"
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use sidekicks_platforms::make_folder_link;
    use sidekicks_provider::account::memory_import::test_fixture::{snapshot, write};

    use super::hand_over_claude_own_setup;

    // Every entry under `folder` but those under `left_out`.
    fn snapshot_without(folder: &Path, left_out: &str) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut entries = snapshot(folder);
        entries.retain(|path, _| !path.starts_with(left_out));
        entries
    }

    #[test]
    fn hand_over_follows_the_persons_changes_and_keeps_their_files_and_real_entries() {
        let root = tempfile::tempdir().expect("a temporary folder is made");
        let own = root.path().join("own");
        let account = root.path().join("account");
        write(&own.join("CLAUDE.md"), b"Answer in short lines.\n");
        write(&own.join("rules/tests.md"), b"Run the suite first.\n");
        write(&own.join("commands/ship.md"), b"Ship it.\n");
        write(&own.join("output-styles/terse.md"), b"Terse.\n");
        write(&own.join("skills/review/SKILL.md"), b"Review.\n");
        write(&own.join("skills/synced/kept.md"), b"Synced.\n");
        write(&own.join("skills/.trash/gone.md"), b"Trashed.\n");
        write(&own.join("agents/helper.md"), b"An agent.\n");
        write(&own.join("settings.json"), b"{ \"hooks\" : {} }\n");
        fs::create_dir(&account).expect("the account folder is made");

        let is_standing =
            hand_over_claude_own_setup(&own, &account, &own).expect("the first hand-over runs");
        assert!(is_standing);

        // The person removes a folder, adds a skill and edits their settings; a session makes a
        // real folder and a real skill at names the hand-over uses, and an installer links a skill
        // of its own.
        fs::remove_dir_all(own.join("commands")).expect("the commands folder is removed");
        write(&own.join("skills/plan/SKILL.md"), b"Plan.\n");
        let settings = b"{\"permissions\": {\"deny\": [\"Bash(rm:*)\"]}}";
        write(&own.join("settings.json"), settings);
        fs::remove_file(account.join("output-styles")).expect("the style link is removed");
        write(
            &account.join("output-styles/session.md"),
            b"A session's style.\n",
        );
        write(
            &account.join("skills/plan/SKILL.md"),
            b"A session's plan.\n",
        );
        let installed = root.path().join("installed");
        write(&installed.join("SKILL.md"), b"Installed.\n");
        make_folder_link(&installed, &account.join("skills/installed"))
            .expect("the installer's link is made");
        let own_before = snapshot(&own);
        let outside_before = snapshot_without(root.path(), "account");

        hand_over_claude_own_setup(&own, &account, &own).expect("the second hand-over runs");

        assert_eq!(snapshot(&own), own_before);
        assert_eq!(snapshot_without(root.path(), "account"), outside_before);
        for (name, source) in [
            ("CLAUDE.md", own.join("CLAUDE.md")),
            ("rules", own.join("rules")),
            ("skills/review", own.join("skills/review")),
            ("skills/installed", installed),
        ] {
            assert_eq!(
                fs::read_link(account.join(name)).expect("a link stands"),
                source,
                "{name}"
            );
        }
        for missing in ["commands", "agents", "skills/synced", "skills/.trash"] {
            assert!(
                fs::symlink_metadata(account.join(missing)).is_err(),
                "{missing}"
            );
        }
        assert_eq!(
            fs::read(account.join("output-styles/session.md")).expect("the real style stays"),
            b"A session's style.\n"
        );
        assert_eq!(
            fs::read(account.join("skills/plan/SKILL.md")).expect("the real skill stays"),
            b"A session's plan.\n"
        );
        assert!(
            !fs::symlink_metadata(account.join("skills"))
                .expect("skills stands")
                .is_symlink()
        );
        let copy = account.join("settings.json");
        assert_eq!(fs::read(&copy).expect("the copy reads"), settings);
        let copy_metadata = fs::symlink_metadata(&copy).expect("the copy stands");
        assert!(copy_metadata.is_file() && copy_metadata.permissions().readonly());
    }
}
