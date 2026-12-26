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

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{
    HeldFolder, LeftoverSweep, PathRules, RegularFileChange, ReplacementMode, check_mount_path,
    create_file_atomically, entry_identity, has_file_mode, is_link_refusal, make_file_link,
    make_folder_link, open_file_identity, real_path, remove_link,
};
use sidekicks_provider::account::credential_home::home_account;
use sidekicks_provider::driver::DriverServices;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

use self::watch::SetupCopies;
use crate::mcp::config::trust::sync_claude_project_trust;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::session::settings_file::{SetupFile, read_setup_file, read_setup_file_with_facts};

pub(crate) mod distribution;
mod watch;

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

/// Copy personal settings into managed homes and watch each source while an account uses it.
pub(crate) struct ClaudeOwnSetup {
    login: Option<sidekicks_platforms::LoginEnvironment>,
    pool: Arc<DatabaseReadPool>,
    copies: Arc<SetupCopies>,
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
        self.copies.handed_over.lock().await
    }

    /// Reads the person's config folder at each start. Isolated processes pass no login and
    /// never copy the person's settings.
    pub(crate) fn new(
        login: Option<sidekicks_platforms::LoginEnvironment>,
        services: &DriverServices,
    ) -> Self {
        Self {
            login,
            pool: Arc::clone(&services.pool),
            copies: SetupCopies::new(services.data_folder.clone(), None),
        }
    }

    /// Stops updating this account on sign-out or removal.
    /// An ongoing settings copy finishes under the same lock first.
    pub(crate) async fn forget_account(&self, account: &ProviderAccountId) {
        self.copies.forget(account).await;
    }

    /// Applies the attached folders under the same lock at startup, on project changes and
    /// before a launch, so a delayed update cannot restore a revoked grant.
    pub(crate) async fn sync_project_trust(
        &self,
        account_folder: &Path,
        environment: &[(String, String)],
    ) -> Result<(), ClaudeOwnSetupError> {
        let _hold = self.copies.handed_over.lock().await;
        sync_claude_project_trust(&self.pool, &self.copies.data, account_folder, environment)
            .await
            .map_err(failure_at(account_folder))
    }

    /// Hand over to an account's own home on registration, startup or a plugin change.
    pub(crate) async fn hand_over(&self, folder: &Path) -> Result<(), ClaudeOwnSetupError> {
        let owner = home_account(folder).map_err(failure_at(folder))?;
        if let Some(login) = self.login.clone() {
            self.copies.hand_over(login, folder, Some(owner)).await?;
        }
        Ok(())
    }

    /// Refresh the exact configuration folder used by this launch. A session may use another
    /// account's folder after switching. A one-shot read adds no persistent watch of its own.
    pub(crate) async fn hand_over_for(
        &self,
        folder: &Path,
        user: Option<ProviderAccountId>,
    ) -> Result<(), ClaudeOwnSetupError> {
        let Some(login) = self.login.clone() else {
            return Ok(());
        };
        if self.copies.hand_over(login, folder, user).await? {
            Ok(())
        } else {
            Err(failure_at(folder)(io::ErrorKind::NotFound.into()))
        }
    }
}

/// Hands the setup in `own_folder` to `account_folder`, each entry compared and only what differs
/// replaced; `false`, with nothing done, where the account folder is not there. Blocks. Fails at
/// the first entry that cannot be read, made or replaced.
fn hand_over_claude_own_setup(
    own_folder: &Path,
    account_folder: &Path,
    previous: &Path,
    settings: Option<&[u8]>,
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
    place_settings_copy(settings, &place(CLAUDE_USER_SETTINGS_FILE))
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
            let text = read_setup_file(place, SetupFile::Isolated)?;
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
    let root = place.parent().ok_or(io::ErrorKind::InvalidInput)?;
    check_mount_path(&real_path(root)?, &real_path(place)?)?;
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

// Resolve the file separately from its logical name. Plugin paths stay relative to the
// user's profile even when the file is a link to a dotfiles folder.
fn read_copy(source: &Path, settings: &Path) -> io::Result<Option<Vec<u8>>> {
    match read_setup_file(settings, SetupFile::Isolated) {
        Ok(bytes) => crate::plugins::accounts::pin(source, bytes).map(Some),
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(failure) => Err(failure),
    }
}

// The account copy must be a private regular file. A link cannot prove ownership
// of the copy, so leave it and its target untouched.
fn place_settings_copy(settings: Option<&[u8]>, place: &Path) -> io::Result<()> {
    let root = place.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = Path::new(place.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let parent = HeldFolder::open(root)?;
    let check_parent = || {
        parent.require_named_entry(root)?;
        let actual = real_path(root)?;
        check_mount_path(&actual, &actual)?;
        parent.require_named_entry(root)
    };
    check_parent()?;
    let read = || read_setup_file_with_facts(place, SetupFile::Isolated);
    let before = read().none_if_missing()?;
    let expected = before
        .as_ref()
        .map(|held| open_file_identity(held.file()))
        .transpose()?;
    let is_current = || -> io::Result<bool> {
        check_parent()?;
        if let Some(held) = &before
            && !held.still_matches(&read()?)?
        {
            return Ok(false);
        }
        parent.require_named_entry(root)?;
        Ok(entry_identity(place)
            .none_if_missing()?
            .map(|entry| entry.identity)
            == expected)
    };
    let changed = || io::Error::other("the account settings changed during handover");
    let applied = if let Some(bytes) = settings {
        if let Some(held) = &before
            && held.bytes == bytes
            && held.permissions.readonly()
            && has_file_mode(place, SETTINGS_COPY_MODE)?
        {
            return is_current()?.then_some(()).ok_or_else(changed);
        }
        parent.write_regular_file_while(
            root,
            name,
            ReplacementMode::Exact(SETTINGS_COPY_MODE),
            |file| file.write_all(bytes),
            || {
                Ok(if !is_current()? {
                    RegularFileChange::Skip
                } else if before.is_some() {
                    RegularFileChange::Replace
                } else {
                    RegularFileChange::Create
                })
            },
        )?
    } else if let Some(held) = &before {
        parent.remove_regular_file_while(root, name, held.file(), is_current)?
    } else {
        return is_current()?.then_some(()).ok_or_else(changed);
    };
    if !applied {
        return Err(changed());
    }
    parent.flush(root)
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use sidekicks_platforms::make_folder_link;
    use sidekicks_provider::account::memory_import::test_fixture::{snapshot, write};

    use super::{hand_over_claude_own_setup, read_copy};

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

        let file = own.join("settings.json");
        let first = read_copy(&file, &file).expect("the original settings read");
        let is_standing = hand_over_claude_own_setup(&own, &account, &own, first.as_deref())
            .expect("the first hand-over runs");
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

        let second = read_copy(&file, &file).expect("the changed settings read");
        hand_over_claude_own_setup(&own, &account, &own, second.as_deref())
            .expect("the second hand-over runs");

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
