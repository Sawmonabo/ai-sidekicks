//! The rule files Codex loads for a working folder, read and evaluated as Codex loads them: the
//! folders come from the config layers Codex itself reports enabled for that folder, low to high,
//! so Codex's layer order and its trust decide which project folders count, and each folder's
//! `rules/*.rules` is listed in name order and evaluated in turn.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::IgnoredAny;
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::mutex_lock::lock;

use super::evaluator::{EvaluatedRuleFile, RuleFileEvaluator};
use super::project::Directory;
use super::{CODEX_RULE_FILE_EXTENSION, CODEX_RULES_FOLDER, CodexRuleSources, CodexRulesError};
use crate::config_read::{
    CodexConfigLayerSource, CodexConfigRead, read_codex_config, unreadable_config_reply,
};
use crate::plugins::accounts::files::{
    CONTENT_LIMIT, FileHomes, OriginalRules, copied_rules, generation,
};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

// How much longer than the time limit a read waits on the evaluating thread, for one long call
// that never reaches starlark's cancel check, before the read answers without it.
const RULE_EVALUATION_WAIT_MARGIN: Duration = Duration::from_secs(1);

/// One folder whose `rules/` Codex reads rule files from, as one enabled config layer names it.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexRuleFolder {
    /// The layer's folder: a system or user layer's file's folder, a project layer's `.codex`.
    pub(super) folder: PathBuf,
    /// Which kind of layer names it.
    pub(super) origin: RuleFileOrigin,
    /// The login's original rules, only for a managed user layer.
    pub(super) personal: Option<OriginalRules>,
    /// Login behind this response, rebound in the guest for local work.
    pub(super) login: Option<super::RuleLogin>,
}

/// Which of Codex's config layers a rule folder is in: the system's, which Codex reads for every
/// home, a Codex home's, or a project's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum RuleFileOrigin {
    /// The system layer's.
    System,
    /// The user layer's, the Codex home.
    Home,
    /// A person's shared rule evaluated in the position of a managed copy.
    Personal,
    /// A project layer's `.codex` folder.
    Project,
}

/// One rule file's text as read, and the folder it is in.
pub(super) struct RuleFileText {
    /// The rule file.
    pub(super) path: PathBuf,
    /// Resolved original entry for direct and copied personal rules.
    pub(super) selected: Option<PathBuf>,
    /// Apply the one-time migration during evaluation only.
    pub(super) legacy: bool,
    /// Its original text.
    pub(super) text: String,
    /// The layer whose folder holds it.
    pub(super) origin: RuleFileOrigin,
}

/// The folders Codex reads rule files in for sessions working in `cwd`, or in no folder, on
/// `connection`'s service, low to high, as `codex_rule_folders` reads them from Codex's
/// `config/read` reply. Retain the payer through the edit. Fails on a changed login,
/// connection or unreadable configuration.
pub(crate) async fn read_codex_rule_folders(
    service: &Arc<CodexService>,
    connection: &CodexAppServerConnection,
    cwd: Option<&Path>,
) -> Result<(Vec<CodexRuleFolder>, Option<CodexTurnLease>), CodexError> {
    let (login, payer) = super::RuleLogin::begin_read(service, connection)?;
    let read = read_codex_config::<IgnoredAny>(connection, cwd, true).await?;
    login.confirm_read(service, connection)?;
    let layers = codex_rule_folders(&read, FileHomes::selected(service).as_ref(), &login)?;
    Ok((layers, payer))
}

/// The rule folders a `config/read` reply's layers name, low to high: one per enabled layer, a
/// system or user layer's file's folder and a project layer's `.codex` folder, from the project
/// root down to the working folder; a layer Codex disabled, an untrusted project's among them, a
/// file with no folder and a kind that names no folder give none. Fails as an unreadable reply
/// where it lists no layers, or a system, user or project layer names no file or folder.
pub(super) fn codex_rule_folders<Config>(
    read: &CodexConfigRead<Config>,
    homes: Option<&FileHomes>,
    login: &super::RuleLogin,
) -> Result<Vec<CodexRuleFolder>, CodexError> {
    let layers = read.layers.as_deref().ok_or_else(unreadable_config_reply)?;
    let mut folders = Vec::new();
    // Codex reports the layers highest first and loads their rule files lowest first.
    for layer in layers.iter().rev() {
        if layer.disabled_reason.is_some() {
            continue;
        }
        let source = &layer.name;
        let origin = match source.kind.as_str() {
            CodexConfigLayerSource::SYSTEM_KIND => RuleFileOrigin::System,
            CodexConfigLayerSource::USER_KIND => RuleFileOrigin::Home,
            CodexConfigLayerSource::PROJECT_KIND => RuleFileOrigin::Project,
            _ => continue,
        };
        let folder = if origin == RuleFileOrigin::Project {
            source.dot_codex_folder.as_deref().map(PathBuf::from)
        } else {
            let file = source.file.as_deref().ok_or_else(unreadable_config_reply)?;
            // A file at the root of its file system has no folder, and Codex reads none for it.
            let Some(folder) = Path::new(file).parent() else {
                continue;
            };
            Some(folder.to_path_buf())
        };
        let folder = folder.ok_or_else(unreadable_config_reply)?;
        if origin == RuleFileOrigin::Project
            && homes.is_some_and(|homes| folder == homes.personal || folder == homes.account)
        {
            continue;
        }
        if origin == RuleFileOrigin::Home && homes.is_none() && login.missing() {
            // A temporary stand-in has no personal rules to open or revoke.
            continue;
        }
        let personal = if origin == RuleFileOrigin::Home
            && let Some(homes) = homes
        {
            if folder != homes.account {
                return Err(unreadable_config_reply());
            }
            Some(homes.original_rules())
        } else {
            None
        };
        folders.push(CodexRuleFolder {
            folder,
            origin,
            personal,
            login: Some(login.clone()),
        });
    }
    Ok(folders)
}

/// The text of every rule file Codex loads for the sources' sessions, in the order it loads them:
/// each folder's `rules/*.rules` in name order, the folders low to high. Fails with `Read` where a
/// folder or a file cannot be read.
pub(super) async fn read_rule_file_texts(
    sources: &CodexRuleSources<'_>,
) -> Result<Vec<RuleFileText>, CodexRulesError> {
    let mut files = Vec::new();
    for rule_folder in sources.rule_folders {
        let directory = rule_folder.folder.join(CODEX_RULES_FOLDER);
        rule_folder.check_login()?;
        let origin = rule_folder.origin;
        let disk = if rule_folder.personal.is_some() {
            Some(
                generation::disk_access(generation::DISK.read(rule_folder.folder.clone()))
                    .await
                    .map_err(|failure| CodexRulesError::Read {
                        path: directory.clone(),
                        failure,
                    })?,
            )
        } else {
            None
        };
        let login = rule_folder.login.clone();
        let mut layer = read_within_ceiling(&rule_folder.folder, move |home| {
            let direct = origin == RuleFileOrigin::Home && disk.is_none();
            if let Some(login) = &login {
                if direct {
                    login.verify_original(home)?;
                } else {
                    login.verify_root()?;
                }
            }
            // Read account names, copy proofs and file contents under the same
            // hold, including on the distribution responsible for publication.
            let folder = home.join(CODEX_RULES_FOLDER);
            let Some(dir) =
                Directory::open(&folder, origin == RuleFileOrigin::Project).none_if_missing()?
            else {
                return Ok(Vec::new());
            };
            let copied = disk
                .as_ref()
                .map(|_| copied_rules(home))
                .transpose()?
                .unwrap_or_default();
            let mut entries = Vec::new();
            for path in list_rule_files(&folder, usize::MAX)? {
                if !copied.contains(&path) {
                    let text = read_rule_file(&dir, &path)?.ok_or(io::ErrorKind::NotFound)?;
                    let name = PathBuf::from(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
                    let (path, selected) = match login.as_ref().filter(|_| direct) {
                        Some(login) => (
                            login.selected.join(CODEX_RULES_FOLDER).join(&name),
                            Some(path),
                        ),
                        None => (path, None),
                    };
                    entries.push((
                        name,
                        RuleFileText {
                            path,
                            text,
                            origin,
                            legacy: false,
                            selected,
                        },
                    ));
                }
            }
            dir.verify(&folder)?;
            if let Some(login) = &login {
                login.verify_root()?;
            }
            Ok(entries)
        })
        .await
        .map_err(|failure| CodexRulesError::Read {
            path: directory,
            failure,
        })?;
        if let Some(personal) = &rule_folder.personal {
            let entries = personal
                .read()
                .await
                .map_err(|failure| CodexRulesError::Read {
                    path: personal.home.join(CODEX_RULES_FOLDER),
                    failure,
                })?;
            for entry in entries {
                layer.push((
                    entry.name,
                    RuleFileText {
                        path: entry.path,
                        selected: Some(entry.selected),
                        legacy: entry.legacy,
                        text: entry.text,
                        origin: RuleFileOrigin::Personal,
                    },
                ));
            }
            layer.sort_by(|left, right| left.0.cmp(&right.0));
        }
        files.extend(layer.into_iter().map(|(_, file)| file));
    }
    Ok(files)
}

/// Each file evaluated in turn by one evaluator, as Codex's loader carries one across them, away
/// from the async workers, up to the first file Codex refuses, after which Codex loads none. The
/// evaluation stops at the sources' time limit; a call that runs on past it without reaching
/// starlark's check is left to its thread, and the file it is in fails as `Unloadable`, one that
/// did not finish. Fails with `EvaluationStopped` where the evaluating task ended unanswered.
pub(super) async fn evaluate_rule_files(
    files: Vec<RuleFileText>,
    sources: &CodexRuleSources<'_>,
) -> Result<Vec<(RuleFileText, Result<EvaluatedRuleFile, String>)>, CodexRulesError> {
    let Some(first_file) = files.first() else {
        return Ok(Vec::new());
    };
    let running_file = Arc::new(Mutex::new(first_file.path.clone()));
    let evaluator_running_file = Arc::clone(&running_file);
    let evaluator_path_rules = sources.path_rules;
    let working_folder = sources.project_folder.to_string_lossy().into_owned();
    let home_folder = sources.home_folder.to_string_lossy().into_owned();
    let time_limit = sources.evaluation_time_limit;
    let mut evaluation = tokio::task::spawn_blocking(move || {
        let evaluator = RuleFileEvaluator::new(evaluator_path_rules, working_folder, home_folder);
        let deadline = Instant::now() + time_limit;
        let mut evaluated = Vec::with_capacity(files.len());
        for file in files {
            file.path.clone_into(&mut lock(&evaluator_running_file));
            let masked = file
                .legacy
                .then(|| crate::plugins::accounts::files::legacy::masked(&file.text));
            let outcome = evaluator.evaluate(
                &file.path.to_string_lossy(),
                masked.as_deref().unwrap_or(&file.text),
                deadline,
            );
            let is_refused = outcome.is_err();
            evaluated.push((file, outcome));
            if is_refused {
                break;
            }
        }
        evaluated
    });
    let waited = wait_within(
        Pin::new(&mut evaluation),
        time_limit + RULE_EVALUATION_WAIT_MARGIN,
        None,
    )
    .await;
    let Some(finished) = waited else {
        let path = lock(&running_file).clone();
        return Err(CodexRulesError::Unloadable {
            path,
            reason: "did not finish".to_owned(),
        });
    };
    finished.map_err(CodexRulesError::EvaluationStopped)
}

/// Codex reads regular files in name order, skipping links. Run on a disk worker.
pub(crate) fn list_rule_files(folder: &Path, limit: usize) -> std::io::Result<Vec<PathBuf>> {
    let Some(entries) = std::fs::read_dir(folder).none_if_missing()? else {
        return Ok(Vec::new());
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|ext| ext == CODEX_RULE_FILE_EXTENSION)
            && entry.file_type()?.is_file()
        {
            if files.len() == limit {
                return Err(std::io::ErrorKind::FileTooLarge.into());
            }
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn read_rule_file(dir: &Directory, path: &Path) -> io::Result<Option<String>> {
    FileSnapshot::read_isolated(&dir.parent, path, CONTENT_LIMIT)?
        .map(|file| String::from_utf8(file.bytes).map_err(|_| io::ErrorKind::InvalidData.into()))
        .transpose()
}

/// Re-read a locked entry under the same layer restrictions as the listing.
pub(super) async fn read_if_present(
    file: &Path,
    selected: Option<&Path>,
    origin: RuleFileOrigin,
) -> Result<Option<String>, CodexRulesError> {
    read_within_ceiling(selected.unwrap_or(file), move |path| {
        let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let Some(dir) =
            Directory::open(folder, origin == RuleFileOrigin::Project).none_if_missing()?
        else {
            return Ok(None);
        };
        read_rule_file(&dir, path)
    })
    .await
    .map_err(|failure| CodexRulesError::Read {
        path: file.to_owned(),
        failure,
    })
}
