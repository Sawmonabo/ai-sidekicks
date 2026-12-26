//! Taking rule calls out of rule files: every byte of each file but the calls kept, the edited
//! texts evaluated together beside the files Codex reads with them, and nothing written unless
//! every edit passes; a file left with no rule is deleted. Both revokes, the settings page's and
//! an approval's, edit files this way.

use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_platforms::ConditionalWrite;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use tokio_util::sync::CancellationToken;

use super::evaluator::EvaluatedRuleFile;
use super::file_holds::CodexRuleFileHold;
use super::loading::{RuleFileOrigin, evaluate_rule_files, read_rule_file_texts};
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

/// Takes each edit's calls out of its text, evaluates every edited text together beside the files
/// `sources` reads, and only then writes each file, or deletes one left with no rule line. Refuses
/// with `RevokeRefused`, every file untouched, where an edited file would not load or
/// `still_makes_rule` finds the rule in it; fails with `Unloadable`, every file untouched, where
/// another file does not load, and with `Write` or `Delete` where a file cannot be changed.
pub(super) async fn remove_rule_calls(
    sources: &CodexRuleSources<'_>,
    edits: Vec<RuleFileEdit>,
    still_makes_rule: impl Fn(&EvaluatedRuleFile, &str) -> bool,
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
    check_edited_files(sources, &selected, still_makes_rule).await?;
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
    .map_err(CodexRulesError::EvaluationStopped)?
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

// Evaluates the files `sources` reads with each of `edited` in place of its file's text, as Codex
// would load them once they are written; refuses with `RevokeRefused` where an edited file does
// not load or `still_makes_rule` finds the rule in it, and fails with `Unloadable` where another
// file does not load.
async fn check_edited_files(
    sources: &CodexRuleSources<'_>,
    edited: &[SelectedEdit],
    still_makes_rule: impl Fn(&EvaluatedRuleFile, &str) -> bool,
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
    }
    for (file, evaluated) in evaluate_rule_files(files, sources).await? {
        let is_edited = edited.iter().any(|edit| edit.hold.file() == file.path);
        let evaluated = match evaluated {
            Ok(evaluated) => evaluated,
            Err(reason) if is_edited => {
                return Err(CodexRulesError::RevokeRefused {
                    path: file.path,
                    reason,
                });
            }
            Err(reason) => {
                return Err(CodexRulesError::Unloadable {
                    path: file.path,
                    reason,
                });
            }
        };
        if is_edited && still_makes_rule(&evaluated, &file.text) {
            return Err(CodexRulesError::RevokeRefused {
                path: file.path,
                reason: "the file still makes the rule".to_owned(),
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
