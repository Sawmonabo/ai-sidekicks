//! Reading and editing Claude Code's settings files. A read the daemon only consults takes a file
//! that is absent, not the daemon's to read, a folder, or not a settings object as setting nothing,
//! as Claude Code itself starts past each and reads the files below it. The
//! managed settings, which Claude Code ranks above every other file, are read the one way Claude
//! Code merges them, and one key is read across every file in Claude Code's own precedence. An
//! edit holds the file's lock across its read and write, changes the file in place with every
//! other byte kept, and refuses a file that is not a strict JSON object, never overwriting it.

use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstObject, CstRootNode};
use serde::de::IgnoredAny;
use serde_json::{Map, Value};
use sidekicks_platforms::{PathRules, is_path_gone, real_path};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::project_rule_folders::RuleFileHolds;
use sidekicks_std::file::atomic_write::{AtomicWriteError, rewrite_file_in_place};
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::stored_column::StoredJsonFault;

use crate::session::person_files::ClaudePersonFiles;
use crate::session::rules::{
    CLAUDE_SHARED_SETTINGS_FILE, ClaudeProjectFolder, list_claude_local_settings_files,
    settings_path,
};

// Held on a settings file the daemon edits across its read and write, so two edits never drop each
// other's.
static SETTINGS_FILE_LOCK: LazyLock<KeyedLock<PathBuf>> = LazyLock::new(KeyedLock::new);

// The administrator's base settings file in the managed folder.
const MANAGED_SETTINGS_FILE: &str = "managed-settings.json";
// The folder of drop-ins that apply over the base file, in the managed folder.
const MANAGED_SETTINGS_DROP_IN_FOLDER: &str = "managed-settings.d";

/// Why one of Claude Code's settings files could not be read, edited or written. No variant quotes
/// the file's text, which can hold tokens.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeSettingsFileError {
    /// The file is not a strict JSON object of the shape the edit needs, so it is left as it is.
    #[error(
        "{} is not a settings object the daemon can edit, so it was left as it is",
        path.display()
    )]
    Refused {
        /// The settings file.
        path: PathBuf,
        /// A parser failure stripped of file contents, absent for a shape mismatch.
        #[source]
        failure: Option<io::Error>,
    },
    /// The file could not be read.
    #[error("reading {} failed", path.display())]
    Read {
        /// The settings file.
        path: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
    /// The file's folder could not be made.
    #[error("making the folder of {} failed", path.display())]
    CreateFolder {
        /// The settings file.
        path: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
    /// The file could not be deleted.
    #[error("deleting the settings file {} failed", path.display())]
    Delete {
        /// The settings file.
        path: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
    /// The file could not be written.
    #[error("writing the settings file {} failed", path.display())]
    Write {
        /// The settings file.
        path: PathBuf,
        /// The crash-safe write's failure, boxed so the error stays small.
        #[source]
        failure: Box<AtomicWriteError>,
    },
}

/// A Claude Code settings or config file, or a folder, the daemon could not read, with the system's
/// failure. A read the daemon only consults takes a file that is absent, refused it access or is a
/// folder as setting nothing and raises none for it; a project root's key carries any failure
/// here, a refused access included.
#[derive(Debug, thiserror::Error)]
#[error("reading the Claude Code settings at {} failed", .path.display())]
pub(crate) struct ClaudeSettingsReadError {
    /// The file or folder.
    pub(crate) path: PathBuf,
    /// The system's failure.
    #[source]
    pub(crate) failure: io::Error,
}

/// Which tier of Claude Code's settings set a key: Claude Code takes some values only from a file
/// the person or an administrator controls, never from the project's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeSettingsSource {
    /// An administrator's managed file.
    Managed,
    /// The project's local or shared file.
    Project,
    /// The person's own file.
    Person,
}

/// Where a session's Claude Code settings are read from: the administrator's managed folder, the
/// session's working folder with what places its local file, and the person's own settings file,
/// which the config folder of the home the process runs on holds a copy of.
pub(crate) struct ClaudeSettingsSources<'a> {
    /// The folder Claude Code reads an administrator's settings from; `None` where it names none.
    pub(crate) managed_settings_folder: Option<&'a Path>,
    /// The session's working folder, with what Claude Code reads to place its local settings.
    pub(crate) project_folder: ClaudeProjectFolder<'a>,
    /// The person's own home folder, which places the project's local file.
    pub(crate) home_folder: &'a Path,
    /// The person's own user settings file, the source of the copy in the process's config folder.
    pub(crate) person_settings_file: &'a Path,
    /// The config folder of the home the process runs on, where Claude Code reads its copies of
    /// the person's files.
    pub(crate) config_folder: &'a Path,
    /// How the place the session runs in spells paths.
    pub(crate) path_rules: PathRules,
}

impl ClaudeSettingsSources<'_> {
    /// The person's own files as the process's config folder stands in for them.
    pub(crate) fn person_files(&self) -> ClaudePersonFiles<'_> {
        ClaudePersonFiles {
            config_folder: self.config_folder,
            person_settings_file: self.person_settings_file,
        }
    }
}

/// The managed file whose value of one key is in force, and that value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeManagedSetting<Setting> {
    /// The file.
    pub(crate) file: PathBuf,
    /// Its value of the key.
    pub(crate) value: Setting,
}

/// What the managed settings say of one key: the file in force, `None` where no readable file
/// sets it, and every file or folder that could not be read, which may have set it too.
#[derive(Debug)]
pub(crate) struct ClaudeManagedSettingRead<Setting> {
    /// The file in force.
    pub(crate) deciding: Option<ClaudeManagedSetting<Setting>>,
    /// What could not be read.
    pub(crate) failures: Vec<ClaudeSettingsReadError>,
}

/// The settings files of one tier that hold a settings object, each read once, in the order Claude
/// Code applies them, and every file or folder that could not be read.
#[derive(Debug, Default)]
pub(crate) struct ClaudeSettingsFiles {
    /// Each file that holds a settings object, with that object.
    pub(crate) files: Vec<(PathBuf, Map<String, Value>)>,
    /// What could not be read.
    pub(crate) failures: Vec<ClaudeSettingsReadError>,
}

/// Whether a file-system failure means the daemon cannot read the path, rather than a fault: the
/// path is absent, runs through a file, or is not the daemon's to read.
pub(crate) fn is_unreadable_path(error: &io::Error) -> bool {
    is_path_gone(error) || error.kind() == ErrorKind::PermissionDenied
}

/// Personal settings may have other names. A file the service copies between homes must
/// have just one so a hard link into private storage cannot supply the copy.
#[derive(Clone, Copy)]
pub(crate) enum SetupFile {
    /// Read a file in place.
    Personal,
    /// Read a file that crosses the managed account boundary.
    Isolated,
}

/// Open a resolved config file without following another link or blocking on a pipe.
pub(crate) fn read_setup_file(path: &Path, kind: SetupFile) -> io::Result<Vec<u8>> {
    read_setup_file_with_facts(path, kind).map(|read| read.bytes)
}

/// Read the identity and content from one open handle, within Claude Code's
/// document bound. A cross-profile read may only use a file with a single name.
pub(crate) fn read_setup_file_with_facts(path: &Path, kind: SetupFile) -> io::Result<FileSnapshot> {
    let limit = crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;
    FileSnapshot::read(path, limit, |facts| {
        if matches!(kind, SetupFile::Isolated) && facts.link_count != 1 {
            return Err(io::Error::other(
                "Claude Code's setup file has another name",
            ));
        }
        Ok(())
    })
}

/// Follow the person's own links before the regular-file open, within the file-read deadline.
pub(crate) async fn read_settings_bytes(path: &Path) -> io::Result<Vec<u8>> {
    read_within_ceiling(path, read_personal_settings).await
}

fn read_personal_settings(path: &Path) -> io::Result<Vec<u8>> {
    read_setup_file(&real_path(path)?, SetupFile::Personal)
}

/// One settings file as read: `None` when the daemon cannot read it or a folder stands at its
/// path, else its text parsed as strict JSON, the parse failure where it is not; each caller
/// decides what a file that is not a settings object means. Returns any other read failure.
pub(crate) async fn read_claude_settings_json(
    file_path: &Path,
) -> io::Result<Option<serde_json::Result<Value>>> {
    match read_settings_bytes(file_path).await {
        Ok(bytes) => Ok(Some(serde_json::from_str(&decode_inbound_json(&bytes)))),
        // Claude Code starts past a folder at a settings file's path and applies the files below.
        Err(error) if is_unreadable_path(&error) || error.kind() == ErrorKind::IsADirectory => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

// Parser messages can quote private settings. Keep only the fault category and location.
fn invalid_settings_json(error: serde_json::Error) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, StoredJsonFault::from(error))
}

/// Require a readable settings object before authorizing an update. A missing
/// file sets nothing, but access errors and malformed JSON leave policy unknown.
pub(crate) async fn read_update_settings(file: &Path) -> io::Result<Option<Map<String, Value>>> {
    let bytes = match read_within_ceiling(file, |path| {
        UpdateSource::require_native_path(path)?;
        read_personal_settings(path)
    })
    .await
    {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
        .map(Some)
        .map_err(invalid_settings_json)
}

/// One settings file as its JSON object, or `None` when the daemon cannot read it, a folder stands
/// at its path or it holds no settings object. Returns any other read failure.
pub(crate) async fn read_claude_settings_file(
    file_path: &Path,
) -> io::Result<Option<Map<String, Value>>> {
    // A file that is not JSON sets nothing, as one holding some other JSON value does.
    if let Some(Ok(Value::Object(settings))) = read_claude_settings_json(file_path).await? {
        return Ok(Some(settings));
    }
    Ok(None)
}

/// The value at `key_path` in one settings object, each key one level deeper, or `None` where
/// the object does not reach it.
pub(crate) fn find_claude_setting<'settings>(
    settings: &'settings Map<String, Value>,
    key_path: &[&str],
) -> Option<&'settings Value> {
    let (first, rest) = key_path.split_first()?;
    rest.iter()
        .try_fold(settings.get(*first)?, |value, key| value.get(*key))
}

/// Fails with the first of `failures` as a settings file's read failure, for a caller that cannot
/// go on past a managed file it could not read; `Ok` where there is none.
pub(crate) fn refuse_unread_settings(
    failures: Vec<ClaudeSettingsReadError>,
) -> Result<(), ClaudeSettingsFileError> {
    match failures.into_iter().next() {
        Some(unread) => Err(ClaudeSettingsFileError::Read {
            path: unread.path,
            failure: unread.failure,
        }),
        None => Ok(()),
    }
}

impl ClaudeSettingsFiles {
    /// The value at `key_path` in force as Claude Code merges the files, key by key: the last
    /// file whose value `select` takes decides, with that file; `None` where no file sets it.
    pub(crate) fn find<Setting>(
        &self,
        key_path: &[&str],
        select: impl Fn(&Value) -> Option<Setting>,
    ) -> Option<ClaudeManagedSetting<Setting>> {
        self.files.iter().rev().find_map(|(file, settings)| {
            let value = find_claude_setting(settings, key_path).and_then(&select)?;
            Some(ClaudeManagedSetting {
                file: file.clone(),
                value,
            })
        })
    }
}

/// Reads each of `files` once, in order. A file the daemon cannot read, a folder at a file's path,
/// or a file holding no settings object, sets nothing; any other read failure is kept beside the
/// files read.
pub(crate) async fn read_claude_settings_files(files: Vec<PathBuf>) -> ClaudeSettingsFiles {
    read_files(files, read_claude_settings_file, Vec::new()).await
}

async fn read_files(
    files: Vec<PathBuf>,
    read_file: impl AsyncFn(&Path) -> io::Result<Option<Map<String, Value>>>,
    failures: Vec<ClaudeSettingsReadError>,
) -> ClaudeSettingsFiles {
    let mut read = ClaudeSettingsFiles {
        failures,
        ..Default::default()
    };
    for file in files {
        match read_file(&file).await {
            Ok(Some(settings)) => read.files.push((file, settings)),
            Ok(None) => {}
            Err(failure) => read.failures.push(ClaudeSettingsReadError {
                path: file,
                failure,
            }),
        }
    }
    read
}

/// Reads the managed settings in `managed_settings_folder` once: `managed-settings.json`, then each
/// `managed-settings.d/*.json` in name order, JavaScript's, by UTF-16 code units, as
/// [`read_claude_settings_files`] reads them. A drop-in folder that cannot be listed is kept
/// among the failures, ahead of the files'.
pub(crate) async fn read_claude_managed_settings(
    managed_settings_folder: &Path,
) -> ClaudeSettingsFiles {
    let mut failures = Vec::new();
    let files = list_managed_settings_files(managed_settings_folder, &mut failures).await;
    read_files(files, read_claude_settings_file, failures).await
}

/// Reads one key from the managed settings in `managed_settings_folder` as Claude Code merges
/// them, the last file whose value `select` takes deciding, as [`read_claude_managed_settings`]
/// reads the files. Any read failure is returned beside the answer.
pub(crate) async fn read_claude_managed_setting<Setting>(
    managed_settings_folder: &Path,
    key_path: &[&str],
    select: impl Fn(&Value) -> Option<Setting>,
) -> ClaudeManagedSettingRead<Setting> {
    let managed = read_claude_managed_settings(managed_settings_folder).await;
    ClaudeManagedSettingRead {
        deciding: managed.find(key_path, select),
        failures: managed.failures,
    }
}

/// The managed files in `managed_settings_folder` in the order Claude Code applies them: the base
/// file, then the drop-ins named `*.json` in JavaScript's name order. A drop-in folder the daemon
/// cannot list adds none, and its failure is pushed onto `failures`.
pub(crate) async fn list_managed_settings_files(
    managed_settings_folder: &Path,
    failures: &mut Vec<ClaudeSettingsReadError>,
) -> Vec<PathBuf> {
    managed_files(managed_settings_folder, failures, is_unreadable_path).await
}

/// Read even normally optional managed settings strictly for authorization.
pub(crate) async fn managed_update_settings(folder: &Path) -> ClaudeSettingsFiles {
    let path = folder.join(MANAGED_SETTINGS_DROP_IN_FOLDER);
    if let Err(failure) = read_within_ceiling(&path, UpdateSource::require_native_path).await {
        return ClaudeSettingsFiles {
            failures: vec![ClaudeSettingsReadError { path, failure }],
            ..Default::default()
        };
    }
    let mut failures = Vec::new();
    let paths = managed_files(folder, &mut failures, |failure| {
        failure.kind() == ErrorKind::NotFound
    })
    .await;
    read_files(paths, read_update_settings, failures).await
}

#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "Claude Code reads a drop-in only when its name ends in `.json`, in this spelling"
)]
async fn managed_files(
    managed_settings_folder: &Path,
    failures: &mut Vec<ClaudeSettingsReadError>,
    absent: impl Fn(&io::Error) -> bool,
) -> Vec<PathBuf> {
    let drop_in_folder = managed_settings_folder.join(MANAGED_SETTINGS_DROP_IN_FOLDER);
    let mut names: Vec<OsString> = Vec::new();
    match tokio::fs::read_dir(&drop_in_folder).await {
        Ok(mut entries) => loop {
            match entries.next_entry().await {
                Ok(Some(entry)) => {
                    let name = entry.file_name();
                    if name.to_str().is_some_and(|name| name.ends_with(".json")) {
                        names.push(name);
                    }
                }
                Ok(None) => break,
                Err(failure) => {
                    failures.push(ClaudeSettingsReadError {
                        path: drop_in_folder.clone(),
                        failure,
                    });
                    break;
                }
            }
        },
        Err(failure) if absent(&failure) => {}
        Err(failure) => failures.push(ClaudeSettingsReadError {
            path: drop_in_folder.clone(),
            failure,
        }),
    }
    // JavaScript sorts text by UTF-16 code units, which orders a character past U+FFFF before one
    // in U+E000 to U+FFFF, where Rust's byte order puts it after.
    names.sort_by(|left, right| {
        let (left, right) = (left.to_string_lossy(), right.to_string_lossy());
        left.encode_utf16().cmp(right.encode_utf16())
    });
    std::iter::once(managed_settings_folder.join(MANAGED_SETTINGS_FILE))
        .chain(names.into_iter().map(|name| drop_in_folder.join(name)))
        .collect()
}

/// The first value `select` takes at `key_path` and the tier that set it, in Claude Code's own
/// precedence: the managed settings, then the project's local files, its shared file, then the
/// person's own; `None` where no file sets it. Fails with every settings file that could not be
/// read, since it may have set the key.
pub(crate) async fn read_claude_setting<Setting>(
    sources: &ClaudeSettingsSources<'_>,
    key_path: &[&str],
    select: impl Fn(&Value) -> Option<Setting>,
) -> Result<Option<(ClaudeSettingsSource, Setting)>, SettleFailures<ClaudeSettingsReadError>> {
    if let Some(managed_settings_folder) = sources.managed_settings_folder {
        let managed = read_claude_managed_setting(managed_settings_folder, key_path, &select).await;
        settle_all(
            managed
                .failures
                .into_iter()
                .map(Err)
                .collect::<Vec<Result<(), _>>>(),
            "reading Claude Code's managed settings",
        )?;
        if let Some(setting) = managed.deciding {
            return Ok(Some((ClaudeSettingsSource::Managed, setting.value)));
        }
    }
    let mut files: Vec<_> = list_claude_local_settings_files(
        &sources.project_folder,
        sources.home_folder,
        sources.path_rules,
    )
    .into_iter()
    .map(|file| (ClaudeSettingsSource::Project, file))
    .collect();
    files.push((
        ClaudeSettingsSource::Project,
        settings_path(
            sources.project_folder.working_folder,
            CLAUDE_SHARED_SETTINGS_FILE,
        ),
    ));
    files.push((
        ClaudeSettingsSource::Person,
        sources.person_settings_file.to_path_buf(),
    ));
    for (source, file) in files {
        let settings = read_claude_settings_file(&file).await.map_err(|failure| {
            SettleFailures::One(ClaudeSettingsReadError {
                path: file.clone(),
                failure,
            })
        })?;
        let value = settings
            .as_ref()
            .and_then(|settings| find_claude_setting(settings, key_path))
            .and_then(&select);
        if let Some(value) = value {
            return Ok(Some((source, value)));
        }
    }
    Ok(None)
}

/// One settings file as its caller named it, with its edit lock held, which only
/// [`hold_settings_file`] and [`ClaudeSettingsFileHolds::hold`] make; the lock passes when every
/// hold on the file, the [`ClaudeSettingsFileHolds`] it came from included, drops.
pub(crate) struct ClaudeSettingsFileHold {
    file: PathBuf,
    _hold: Arc<KeyHold<'static, PathBuf>>,
}

/// Waits for the edit lock on `file`, keyed by its real location so every spelling of the file
/// takes one lock, and returns the hold the edit's read and write take. Fails with `Read` when the
/// location cannot be resolved.
pub(crate) async fn hold_settings_file(
    file: &Path,
) -> Result<ClaudeSettingsFileHold, ClaudeSettingsFileError> {
    let key = settings_lock_key(file).await?;
    Ok(ClaudeSettingsFileHold {
        file: file.to_path_buf(),
        _hold: Arc::new(SETTINGS_FILE_LOCK.acquire(key).await),
    })
}

impl ClaudeSettingsFileHold {
    /// The held settings file, as its caller named it.
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }
}

/// The edit locks on several settings files at once, which only [`hold_settings_files`] makes;
/// each file's hold is handed out by [`ClaudeSettingsFileHolds::hold`].
pub(crate) struct ClaudeSettingsFileHolds {
    holds: RuleFileHolds,
}

/// Waits for the edit lock on each of `files`, every file in one order as [`hold_settings_file`]
/// keys it, for a write into all of them and any take-back. Fails with `Read` where a file's
/// location cannot be resolved.
pub(crate) async fn hold_settings_files(
    files: &[PathBuf],
) -> Result<ClaudeSettingsFileHolds, ClaudeSettingsFileError> {
    let mut keyed_files = Vec::with_capacity(files.len());
    for file in files {
        keyed_files.push((file.clone(), settings_lock_key(file).await?));
    }
    Ok(ClaudeSettingsFileHolds {
        holds: RuleFileHolds::acquire(&SETTINGS_FILE_LOCK, keyed_files).await,
    })
}

impl ClaudeSettingsFileHolds {
    /// The hold on `file`, which must be one of the files held, named as the holds were taken.
    pub(crate) fn hold(&self, file: &Path) -> ClaudeSettingsFileHold {
        ClaudeSettingsFileHold {
            file: file.to_path_buf(),
            _hold: self.holds.hold(file),
        }
    }
}

// A settings file as its edit lock knows it, one key for every spelling of the file.
async fn settings_lock_key(file: &Path) -> Result<PathBuf, ClaudeSettingsFileError> {
    resolve_real_location(file)
        .await
        .map_err(|failure| ClaudeSettingsFileError::Read {
            path: file.to_path_buf(),
            failure,
        })
}

/// The text of the settings file `hold` holds, or `None` where there is no file. Fails with
/// `Read`.
pub(crate) async fn read_settings_file(
    hold: &ClaudeSettingsFileHold,
) -> Result<Option<String>, ClaudeSettingsFileError> {
    let file = hold.file();
    read_settings_bytes(file)
        .await
        .and_then(|bytes| {
            String::from_utf8(bytes)
                .map_err(|error| io::Error::new(ErrorKind::InvalidData, error.utf8_error()))
        })
        .none_if_missing()
        .map_err(|failure| ClaudeSettingsFileError::Read {
            path: file.to_path_buf(),
            failure,
        })
}

/// Replaces the settings file `hold` holds with `text` crash-safely, through any link to it and
/// keeping its mode; a new file is made with `mode` less the umask and its folder made where
/// missing. Fails with `CreateFolder` or `Write`.
pub(crate) async fn write_settings_file(
    hold: &ClaudeSettingsFileHold,
    text: String,
    mode: u32,
) -> Result<(), ClaudeSettingsFileError> {
    let file = hold.file();
    if let Some(folder) = file.parent() {
        tokio::fs::create_dir_all(folder).await.map_err(|failure| {
            ClaudeSettingsFileError::CreateFolder {
                path: file.to_path_buf(),
                failure,
            }
        })?;
    }
    rewrite_file_in_place(file, text, mode)
        .await
        .map_err(|failure| ClaudeSettingsFileError::Write {
            path: file.to_path_buf(),
            failure: Box::new(failure),
        })
}

/// Deletes the settings file `hold` holds; a file already gone needs nothing. Fails with `Delete`.
pub(crate) async fn delete_settings_file(
    hold: &ClaudeSettingsFileHold,
) -> Result<(), ClaudeSettingsFileError> {
    let file = hold.file();
    tokio::fs::remove_file(file)
        .await
        .none_if_missing()
        .map(|_was_there| ())
        .map_err(|failure| ClaudeSettingsFileError::Delete {
            path: file.to_path_buf(),
            failure,
        })
}

/// Parses `text`, the contents of `file`, as strict JSON, hands `edit` its root object and returns
/// the edited text with every other byte kept, or `None` when `edit` reports no change. Refuses a
/// file that is not strict JSON, is blank, or whose root is not an object, as `edit` refuses.
pub(crate) fn edit_settings_object(
    file: &Path,
    text: &str,
    edit: impl FnOnce(&CstObject) -> Result<bool, ClaudeSettingsFileError>,
) -> Result<Option<String>, ClaudeSettingsFileError> {
    let refused = |failure| ClaudeSettingsFileError::Refused {
        path: file.to_path_buf(),
        failure,
    };
    // The CST parser lets comments through whatever its options say, so serde reads the file as
    // strict JSON first: Claude Code reads it with a strict parser and drops a file that fails.
    serde_json::from_str::<IgnoredAny>(text)
        .map_err(|error| refused(Some(invalid_settings_json(error))))?;
    let root = CstRootNode::parse(text, &ParseOptions::default()).map_err(|error| {
        // The CST parser can include the invalid escape itself in its error.
        let location = format!(
            "settings syntax fault at line {}, column {}",
            error.line_display(),
            error.column_display()
        );
        refused(Some(io::Error::new(ErrorKind::InvalidData, location)))
    })?;
    let settings = root.object_value().ok_or_else(|| refused(None))?;
    Ok(edit(&settings)?.then(|| root.to_string()))
}
