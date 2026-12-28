//! Keep all original bytes outside the selected calls, check the edited
//! snapshots with Codex, then publish to the same held entries.

use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_platforms::ConditionalWrite;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use tokio_util::sync::CancellationToken;

use super::check::{RuleChecker, Verdict};
use super::file_holds::CodexRuleFileHold;
use super::loading::{RuleFileOrigin, read_rule_file_texts};
use super::project::Directory;
use super::{CodexRuleSources, CodexRulesError, rule_lines};

/// One rule file's edit: the hold on the file, which names it, its text as read under that hold,
/// and the places of the calls taken out of it.
pub(super) struct RuleFileEdit {
    /// The hold on the rule file, kept until every file of the removal is written.
    pub(super) hold: CodexRuleFileHold,
    /// The resolved original, for the personal layer.
    pub(super) selected: Option<PathBuf>,
    /// Its text as read under its hold.
    pub(super) text: String,
    /// The places of the calls taken out.
    pub(super) spans: Vec<Range<usize>>,
}

/// Hold every original through the final conditional writes. A provider
/// rejection of any edited snapshot leaves all files untouched.
pub(super) async fn remove_rule_calls(
    sources: &CodexRuleSources<'_>,
    checker: &RuleChecker,
    edits: Vec<RuleFileEdit>,
) -> Result<(), CodexRulesError> {
    let mut selected = Vec::new();
    for edit in edits {
        let path = edit.hold.file();
        let limit = edit.text.len();
        let project = sources.rule_folders.iter().any(|layer| {
            layer.origin == RuleFileOrigin::Project
                && path.parent().and_then(std::path::Path::parent) == Some(layer.folder.as_path())
        });
        let (parent, file) =
            read_within_ceiling(edit.selected.as_deref().unwrap_or(path), move |path| {
                let parent =
                    Directory::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?, project)?;
                let file = FileSnapshot::read_isolated(&parent.parent, path, limit)?
                    .ok_or(io::ErrorKind::NotFound)?;
                Ok((parent, file))
            })
            .await
            .map_err(|failure| CodexRulesError::Read {
                path: path.to_path_buf(),
                failure,
            })?;
        if file.bytes != edit.text.as_bytes() {
            return Err(changed(&edit.hold));
        }
        selected.push(SelectedEdit {
            hold: edit.hold,
            selected: edit.selected,
            directory: parent,
            file,
            kept: take_out_calls(edit.text, edit.spans),
        });
    }
    check_edited_files(sources, checker, &selected).await?;
    let login = sources
        .rule_folders
        .iter()
        .find_map(|layer| layer.login.clone());
    let cancelled = CancellationToken::new();
    let _withdraw = cancelled.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        // Keep every hold until publication has finished.
        for edit in &selected {
            edit.apply(&cancelled, login.as_ref())?;
        }
        Ok(())
    })
    .await
    .map_err(CodexRulesError::WorkerStopped)?
}

struct SelectedEdit {
    selected: Option<PathBuf>,
    hold: CodexRuleFileHold,
    directory: Directory,
    file: FileSnapshot,
    kept: String,
}

fn changed(hold: &CodexRuleFileHold) -> CodexRulesError {
    CodexRulesError::RevokeRefused {
        path: hold.file().to_path_buf(),
        reason: "The rule file changed.".to_owned(),
        failure: None,
    }
}

impl SelectedEdit {
    // Reopen the login's original spelling only to check that it still
    // selects this root. All reads and changes below it use the held entry.
    fn original_selected(&self) -> bool {
        let Some(selected) = &self.selected else {
            return true;
        };
        let home = |path: &Path| path.parent()?.parent().map(Path::to_owned);
        home(self.hold.file())
            .zip(home(selected))
            .is_some_and(|(logical, root)| {
                UpdateSource::profile_location(&logical).is_ok_and(|actual| actual == root)
            })
    }

    fn apply(
        &self,
        cancelled: &CancellationToken,
        login: Option<&super::RuleLogin>,
    ) -> Result<(), CodexRulesError> {
        let path = self.selected.as_deref().unwrap_or_else(|| self.hold.file());
        let directory = path.parent().ok_or_else(|| changed(&self.hold))?;
        let admitted = || {
            self.original_selected()
                && self.directory.verify(directory).is_ok()
                && login.is_none_or(|login| login.verify().is_ok() && login.verify_root().is_ok())
                && !cancelled.is_cancelled()
        };
        let parent = &self.directory.parent;
        let current = || self.file.matches_isolated(parent, path);
        let applied = if rule_lines(&self.kept).next().is_none() {
            let name = path.file_name().ok_or_else(|| changed(&self.hold))?;
            parent
                .remove_regular_file_while(directory, name.as_ref(), self.file.file(), || {
                    Ok(current()? && admitted())
                })
                .map_err(|failure| CodexRulesError::Delete {
                    path: path.to_path_buf(),
                    failure,
                })?
        } else {
            write_and_flush_while(
                path,
                self.kept.as_bytes(),
                parent,
                ConditionalWrite::ReplacePreservingAccess(self.file.file()),
                current,
                admitted,
            )
            .map_err(CodexRulesError::Write)?
            .is_some()
        };
        applied.then_some(()).ok_or_else(|| changed(&self.hold))
    }
}

// `text` with the calls at `spans` taken out, each with its whole lines where nothing else is on
// them.
fn take_out_calls(mut text: String, mut spans: Vec<Range<usize>>) -> String {
    spans.sort_by_key(|span| std::cmp::Reverse(span.start));
    for span in spans {
        let extent = call_extent(&text, span);
        text.replace_range(extent, "");
    }
    text
}

// Re-read the layers to confirm the same file and migration source. Only
// edited files need a provider process.
async fn check_edited_files(
    sources: &CodexRuleSources<'_>,
    checker: &RuleChecker,
    edited: &[SelectedEdit],
) -> Result<(), CodexRulesError> {
    let mut files = read_rule_file_texts(sources).await?;
    for edit in edited {
        let file = files
            .iter_mut()
            .find(|file| {
                edit.hold.file() == file.path
                    && edit.selected == file.selected
                    && file.text.as_bytes() == edit.file.bytes
            })
            .ok_or_else(|| changed(&edit.hold))?;
        edit.kept.clone_into(&mut file.text);
        if let Verdict::Refused(reason) = checker
            .check(sources.home_folder, &file.path, &file.source())
            .await
        {
            return Err(CodexRulesError::RevokeRefused {
                path: file.path.clone(),
                reason,
                failure: None,
            });
        }
    }
    Ok(())
}

// The bytes a call's removal takes out of `text`: its whole lines where nothing else is on them,
// else the call alone.
fn call_extent(text: &str, span: Range<usize>) -> Range<usize> {
    let line_start = text[..span.start].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[span.end..]
        .find('\n')
        .map_or(text.len(), |index| span.end + index + 1);
    let is_alone = text[line_start..span.start]
        .chars()
        .all(is_ecmascript_whitespace)
        && text[span.end..line_end]
            .chars()
            .all(is_ecmascript_whitespace);
    if is_alone { line_start..line_end } else { span }
}
