//! The holds of the rule-file edit lock: a rule file the daemon edits is written only under a hold
//! this module takes from the lock, and the hold carries the file it is for.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_provider::project_rule_folders::RuleFileHolds;
use sidekicks_std::keyed_lock::KeyHold;

use super::{CodexRulesError, RULE_FILE_LOCK, project_rule_file, resolve_lock_key};

/// One rule file as its caller named it, with its edit lock held; only this module makes one. The
/// lock passes when every hold on the file, the set of holds it came from included, drops.
#[derive(Clone)]
pub(crate) struct CodexRuleFileHold {
    pub(super) login: Option<super::RuleLogin>,
    file: PathBuf,
    _hold: Arc<KeyHold<'static, PathBuf>>,
}

impl CodexRuleFileHold {
    /// Keep admission tied to the login that issued this project grant.
    pub(crate) fn for_login(mut self, login: &super::RuleLogin) -> Self {
        self.login = Some(login.clone());
        self
    }

    /// The held rule file, as its caller named it.
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }
}

/// The edit locks on several rule files at once, which only [`hold_codex_rule_files`] and
/// [`hold_codex_project_rule_files`] make; each file's hold is handed out from it.
pub(crate) struct CodexRuleFileHolds {
    holds: RuleFileHolds,
}

impl CodexRuleFileHolds {
    /// The hold on `file`, which must be one of the files held, named as the holds were taken.
    pub(crate) fn hold(&self, file: &Path) -> CodexRuleFileHold {
        CodexRuleFileHold {
            file: file.to_path_buf(),
            login: None,
            _hold: self.holds.hold(file),
        }
    }

    /// The hold on the daemon's own rule file in `project_folder`, which must be one of the
    /// folders [`hold_codex_project_rule_files`] held.
    pub(crate) fn hold_project_rule_file(&self, project_folder: &Path) -> CodexRuleFileHold {
        self.hold(&project_rule_file(project_folder))
    }
}

/// Hold every real location once, in order. Keep the original spelling for
/// reporting and use the selected personal root without resolving a link again.
pub(super) async fn hold_codex_rule_files(
    files: impl IntoIterator<Item = (PathBuf, Option<PathBuf>)>,
) -> Result<CodexRuleFileHolds, CodexRulesError> {
    let mut keyed_files = Vec::new();
    for (file, selected) in files {
        let key = match selected {
            Some(key) => key,
            None => resolve_lock_key(&file).await?,
        };
        keyed_files.push((file, key));
    }
    Ok(CodexRuleFileHolds {
        holds: RuleFileHolds::acquire(&RULE_FILE_LOCK, keyed_files).await,
    })
}

/// Holds the edit lock of the project's own rule file in each of `project_folders`, every file in
/// one order, for a write into all of them and any take-back. Fails with `Read` where a file's
/// location cannot be resolved.
pub(crate) async fn hold_codex_project_rule_files(
    project_folders: &[PathBuf],
) -> Result<CodexRuleFileHolds, CodexRulesError> {
    let files = project_folders
        .iter()
        .map(|project| (project_rule_file(project), None))
        .collect::<Vec<_>>();
    hold_codex_rule_files(files).await
}
