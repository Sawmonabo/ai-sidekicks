//! The rule files Codex loads for a working folder, read and evaluated as Codex loads them: the
//! folders come from the config layers Codex itself reports enabled for that folder, low to high,
//! so Codex's layer order and its trust decide which project folders count, and each folder's
//! `rules/*.rules` is listed in name order and evaluated in turn.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::IgnoredAny;
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::mutex_lock::lock;

use super::evaluator::{EvaluatedRuleFile, RuleFileEvaluator};
use super::{CODEX_RULE_FILE_EXTENSION, CODEX_RULES_FOLDER, CodexRuleSources, CodexRulesError};
use crate::config_read::{
    CodexConfigLayerSource, CodexConfigRead, read_codex_config, unreadable_config_reply,
};
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

// How much longer than the time limit a read waits on the evaluating thread, for one long call
// that never reaches starlark's cancel check, before the read answers without it.
const RULE_EVALUATION_WAIT_MARGIN: Duration = Duration::from_secs(1);

/// One folder whose `rules/` Codex reads rule files from, as one enabled config layer names it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexRuleFolder {
    /// The layer's folder: a system or user layer's file's folder, a project layer's `.codex`.
    pub(super) folder: PathBuf,
    /// Which kind of layer names it.
    pub(super) origin: RuleFileOrigin,
}

/// Which of Codex's config layers a rule folder is in: the system's, which Codex reads for every
/// home, a Codex home's, or a project's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum RuleFileOrigin {
    /// The system layer's.
    System,
    /// The user layer's, the Codex home.
    Home,
    /// A project layer's `.codex` folder.
    Project,
}

/// One rule file's text as read, and the folder it is in.
pub(super) struct RuleFileText {
    /// The rule file.
    pub(super) path: PathBuf,
    /// Its text.
    pub(super) text: String,
    /// The layer whose folder holds it.
    pub(super) origin: RuleFileOrigin,
}

/// The folders Codex reads rule files in for sessions working in `cwd`, or in no folder, on
/// `connection`'s service, low to high, as `codex_rule_folders` reads them from Codex's
/// `config/read` reply. Fails as the read fails and as that reading fails.
pub(crate) async fn read_codex_rule_folders(
    connection: &CodexAppServerConnection,
    cwd: Option<&Path>,
) -> Result<Vec<CodexRuleFolder>, CodexError> {
    let read = read_codex_config::<IgnoredAny>(connection, cwd, true).await?;
    codex_rule_folders(&read)
}

/// The rule folders a `config/read` reply's layers name, low to high: one per enabled layer, a
/// system or user layer's file's folder and a project layer's `.codex` folder, from the project
/// root down to the working folder; a layer Codex disabled, an untrusted project's among them, a
/// file with no folder and a kind that names no folder give none. Fails as an unreadable reply
/// where it lists no layers, or a system, user or project layer names no file or folder.
pub(super) fn codex_rule_folders<Config>(
    read: &CodexConfigRead<Config>,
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
        folders.push(CodexRuleFolder { folder, origin });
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
        for path in list_rule_files(&rule_folder.folder.join(CODEX_RULES_FOLDER)).await? {
            let text = read_rule_file(&path).await?;
            files.push(RuleFileText {
                path,
                text,
                origin: rule_folder.origin,
            });
        }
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
            let outcome = evaluator.evaluate(&file.path.to_string_lossy(), &file.text, deadline);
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

// The `.rules` files of one folder in name order, as Codex lists them; none where it is missing.
async fn list_rule_files(folder: &Path) -> Result<Vec<PathBuf>, CodexRulesError> {
    let read_failure = |failure| CodexRulesError::Read {
        path: folder.to_path_buf(),
        failure,
    };
    let Some(mut entries) = tokio::fs::read_dir(folder)
        .await
        .none_if_missing()
        .map_err(read_failure)?
    else {
        return Ok(Vec::new());
    };
    let mut files = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(read_failure)? {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == CODEX_RULE_FILE_EXTENSION)
            && entry.file_type().await.map_err(read_failure)?.is_file()
        {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

async fn read_rule_file(file: &Path) -> Result<String, CodexRulesError> {
    tokio::fs::read_to_string(file)
        .await
        .map_err(|failure| CodexRulesError::Read {
            path: file.to_path_buf(),
            failure,
        })
}
