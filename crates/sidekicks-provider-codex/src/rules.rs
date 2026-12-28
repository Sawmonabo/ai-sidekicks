//! Codex's standing rules, kept in the `.rules` files of the `rules/` folder of each config layer
//! Codex reports enabled for a working folder, the system's, the Codex home's and each trusted
//! project `.codex` folder's from the project root down, which Codex reads in conversations started
//! after a change. The daemon writes one file of its own in a project's `.codex/rules/`, holding a
//! command's `prefix_rule` and a host's `network_rule`, and lists it in the repository's own
//! exclude list so it stays on this machine. Revoking a command grant on a card edits only this
//! project file. The settings page handles independent rules in other files.
//! Settings locates calls by source span. Codex alone checks that a file loads.
//! A prefix that could allow destructive Git stays with the daemon, which checks
//! each command when Codex asks.

use std::fmt;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::approval::RememberedRuleSense;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::wire::text::{TextError, is_ecmascript_whitespace};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::port::repository_reader::RepositoryReader;
use sidekicks_std::file::atomic_write::AtomicWriteError;
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_workspace::git::exclude::{ExcludeError, add_repository_exclude};

use crate::delivery::asks::CodexProjectRules;
use crate::rules::check::RuleChecker;
use crate::rules::evaluator::rule_calls;
use crate::rules::file_holds::{CodexRuleFileHold, hold_codex_rule_files};
use crate::rules::language::{compose_rule_lines, normalize_rule_subject};
use crate::rules::loading::{
    CodexRuleFolder, RuleFileOrigin, RuleFileText, read_if_present, read_rule_file_texts,
};
use crate::session::errors::CodexError;

pub(crate) mod check;
mod evaluator;
pub(crate) mod file_holds;
mod language;
mod listing;
mod loading;
mod login;
mod project;
mod protected_paths;
mod removal;
pub(crate) mod settings;

pub(crate) use loading::{list_rule_files, read_codex_rule_folders};
pub(crate) use login::RuleLogin;
pub use settings::serve_rule_files;

/// The folder a project keeps its Codex settings in.
pub(crate) const CODEX_PROJECT_SETTINGS_FOLDER: &str = ".codex";
/// The folder of rule files in each Codex settings layer.
pub(crate) const CODEX_RULES_FOLDER: &str = "rules";
const CODEX_RULE_FILE_EXTENSION: &str = "rules";

// The daemon's own rule file in that folder, and its exclude line, read from the worktree's root.
const CODEX_PROJECT_RULE_FILE_NAME: &str = "sidekicks.rules";
const CODEX_PROJECT_RULE_EXCLUDE_PATTERN: &str = "/.codex/rules/sidekicks.rules";

// A rule file the daemon makes is the person's to read, as Codex leaves such files; one already
// there keeps its own mode.
const CODEX_RULE_FILE_MODE: u32 = 0o644;

// Held on a rule file the daemon edits across its read and write, so two edits never drop each
// other's.
static RULE_FILE_LOCK: LazyLock<KeyedLock<PathBuf>> = LazyLock::new(KeyedLock::new);

/// Why a Codex rule could not be written, removed, listed or read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CodexRulesError {
    /// Codex keeps no project rule on this kind of ask.
    #[error("Codex keeps no project rule on a {0} ask")]
    UnkeptKind(&'static str),
    /// A command rule names no word, which Codex refuses.
    #[error("a command rule names no word")]
    EmptyPattern(#[source] Option<shlex::QuoteError>),
    /// The project's `.codex` folder is the Codex home, whose rule files are the person's own and
    /// which Codex never reads as a project's.
    #[error("the project's .codex folder is the Codex home, which holds the person's own rules")]
    ProjectIsCodexHome,
    /// The project folder's repository could not be read, so where its rule file is kept out of
    /// commits is not known.
    #[error("the project folder's repository could not be read")]
    RepositoryUnreadable(#[source] DomainError),
    /// A rule file or its folder could not be read.
    #[error("reading {} failed", path.display())]
    Read {
        /// The file or folder.
        path: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
    /// The rule file's folder could not be made.
    #[error("making the folder of {} failed", path.display())]
    CreateFolder {
        /// The rule file.
        path: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
    /// A rule file could not be written.
    #[error("writing a rule file failed")]
    Write(#[source] AtomicWriteError),
    /// The rule file could not be listed in the repository's exclude list.
    #[error("keeping the project's rule file out of commits failed")]
    Exclude(#[source] ExcludeError),
    /// The installed provider refused the project grant after the write.
    #[error("Codex refused {}", path.display())]
    Unloadable {
        /// The file as the person knows it.
        path: PathBuf,
        /// The provider's diagnosis.
        reason: String,
        /// A failed restore means the rejected rule may remain.
        #[source]
        rollback: Option<Box<CodexRulesError>>,
    },
    /// A blocking file read or edit ended without a result.
    #[error("the rule file operation stopped")]
    WorkerStopped(#[source] tokio::task::JoinError),
    /// A rule file could not be deleted once its last rule went.
    #[error("deleting the emptied rule file {} failed", path.display())]
    Delete {
        /// The rule file.
        path: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
    /// A revoked rule is in no rule file Codex reads.
    #[error("the rule is in none of the rule files Codex reads")]
    RuleNotFound,
    /// A revoked rule is kept in a rule file the daemon never edits, so it still applies.
    #[error("the rule is kept in {}, which the daemon does not edit", path.display())]
    RuleInUneditedFile {
        /// The file that keeps it.
        path: PathBuf,
    },
    /// Taking a rule out of its file would leave a file Codex refuses, which drops every rule
    /// file's rules, or one that still makes the rule, so the file is left as it was.
    #[error("taking the rule out of {} is refused: {reason}", path.display())]
    RevokeRefused {
        /// The rule file.
        path: PathBuf,
        /// Why, in Codex's own words where Codex would refuse the file.
        reason: String,
        /// A changed project file may no longer contain valid text.
        #[source]
        failure: Option<std::str::Utf8Error>,
    },
    /// Codex's own read of its settings failed or answered what the driver cannot read; a refusal
    /// carries Codex's own words, such as a permission profile it does not resolve.
    #[error(transparent)]
    ConfigRead(#[from] CodexError),
    /// A protected path is set in a layer of Codex's settings of a kind that names no file and is
    /// no administrator's, so the list cannot say where it came from.
    #[error("a Codex protected path is set in its {kind} settings, which the list cannot name")]
    UnnamedSource {
        /// The layer's kind, in Codex's word.
        kind: String,
    },
    /// A rule's text, a protected path or a file's path does not fit the settings list's bounds.
    #[error("a rule or path read from {read_from} does not fit the settings list")]
    Unlistable {
        /// Where it was read from.
        read_from: ListingSource,
        /// The bound it broke.
        #[source]
        failure: TextError,
    },
}

/// Where a listed rule or protected path was read from.
#[derive(Clone, Debug)]
pub(crate) enum ListingSource {
    /// A file.
    File(PathBuf),
    /// The settings of this kind, in Codex's word, that an administrator gives Codex in no file.
    ManagedSettings(String),
}

impl fmt::Display for ListingSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => write!(formatter, "{}", path.display()),
            Self::ManagedSettings(kind) => write!(formatter, "Codex's {kind} settings"),
        }
    }
}

/// Where Codex reads the rules of one project's sessions.
pub(crate) struct CodexRuleSources<'a> {
    /// The folders whose `rules/` Codex reads, low to high, as [`read_codex_rule_folders`] reads
    /// them from Codex for the working folder.
    pub(crate) rule_folders: &'a [CodexRuleFolder],
    /// The home used to resolve the installed program.
    pub(crate) home_folder: &'a Path,
    /// The project's folder, the sessions' working folder, whose `.codex/rules/` holds the
    /// daemon's own rule file.
    pub(crate) project_folder: &'a Path,
}

/// The project rule files the daemon edits: a rule an answer made written into a project, and a
/// revoked one taken back out of every rule file Codex loads for the project's sessions.
pub(crate) struct CodexProjectRuleFiles {
    /// Checks files on the installation that owns them.
    pub(crate) checker: RuleChecker,
    /// The person's home folder.
    pub(crate) home_folder: PathBuf,
    /// The daemon's reads of the repository a project folder belongs to.
    pub(crate) repositories: Arc<PortRegistration<Arc<dyn RepositoryReader>>>,
}

/// What [`write_codex_project_rule`] changed in the project's own rule file, which
/// [`take_back_codex_project_rule`] puts back.
pub(crate) enum CodexProjectRuleWrite {
    /// The rule takes no line, so the file was left as it was.
    Unchanged,
    /// Receipt for the exact project entry changed, kept through rollback.
    Written(Arc<project::Grant>),
}

impl CodexProjectRuleFiles {
    /// Takes a revoked `rule` out of each rule file in `rule_folders` that makes it, the folders
    /// Codex reported for `project_folder`'s sessions on `codex_home`, the session's; a rule no
    /// file makes is already out of force. Fails as [`remove_codex_project_rule`] does otherwise.
    pub(crate) async fn revoke(
        &self,
        rule_folders: &[CodexRuleFolder],
        codex_home: &Path,
        project_folder: &Path,
        rule: &ProviderAskRule,
    ) -> Result<(), CodexRulesError> {
        let sources = CodexRuleSources {
            rule_folders,
            home_folder: &self.home_folder,
            project_folder,
        };
        match remove_codex_project_rule(codex_home, &sources, rule, &self.checker).await {
            Err(CodexRulesError::RuleNotFound) => Ok(()),
            removed => removed,
        }
    }
}

/// Keep the hold through the native check and any necessary rollback.
/// Codex sees only a private copy of the exact output of this write.
async fn write_codex_project_rule(
    checker: &RuleChecker,
    home: &Path,
    codex_home: &Path,
    project_folder: &Path,
    common_git_folder: Option<&Path>,
    rule: &ProviderAskRule,
    hold: &CodexRuleFileHold,
) -> Result<CodexProjectRuleWrite, CodexRulesError> {
    debug_assert_eq!(hold.file(), project_rule_file(project_folder));
    let written = compose_rule_lines(rule)?;
    if written.is_empty() {
        return Ok(CodexProjectRuleWrite::Unchanged);
    }
    let opposite = compose_rule_lines(&ProviderAskRule {
        sense: opposite_sense(rule.sense),
        ..rule.clone()
    })?;
    if is_codex_home_project(project_folder, codex_home).await {
        return Err(CodexRulesError::ProjectIsCodexHome);
    }
    if let Some(login) = &hold.login {
        login.check()?;
        if is_codex_home_project(project_folder, &login.selected).await {
            return Err(CodexRulesError::ProjectIsCodexHome);
        }
    }
    let selected = project::Destination::select(hold).await?;
    let text_before = selected.text()?;
    if text_before.is_none()
        && let Some(common_git_folder) = common_git_folder
    {
        add_repository_exclude(common_git_folder, CODEX_PROJECT_RULE_EXCLUDE_PATTERN)
            .await
            .map_err(CodexRulesError::Exclude)?;
    }
    let mut lines: Vec<&str> = rule_lines(text_before.unwrap_or_default())
        .filter(|line| {
            !opposite
                .iter()
                .chain(&written)
                .any(|rule_line| rule_line == line)
        })
        .collect();
    lines.extend(written.iter().map(String::as_str));
    let mut text = lines.join("\n");
    text.push('\n');
    selected.write(hold, text, checker, home).await
}

/// Puts the project's own rule file, the file `hold` holds since the write, back as it was before
/// [`write_codex_project_rule`] made `change`, where a write into another of the project's folders
/// failed: the text it held written back, or the file deleted where the write made it, so a rule
/// the write replaced stands again. No other rule file is read or touched. Fails as the file cannot
/// be written or deleted.
pub(crate) async fn take_back_codex_project_rule(
    change: &CodexProjectRuleWrite,
    hold: &CodexRuleFileHold,
) -> Result<(), CodexRulesError> {
    match change {
        CodexProjectRuleWrite::Unchanged => Ok(()),
        CodexProjectRuleWrite::Written(grant) => grant.restore(hold).await,
    }
}

/// Remove only literal grants. A command grant belongs to the daemon's own file,
/// while a host grant can appear in several layers. Check every edit before
/// applying any and never modify the system's rules.
async fn remove_codex_project_rule(
    codex_home: &Path,
    sources: &CodexRuleSources<'_>,
    rule: &ProviderAskRule,
    checker: &RuleChecker,
) -> Result<(), CodexRulesError> {
    compose_rule_lines(rule)?;
    if is_codex_home_project(sources.project_folder, codex_home).await {
        return Err(CodexRulesError::ProjectIsCodexHome);
    }
    for layer in sources.rule_folders {
        if let Some(source) = &layer.personal
            && is_codex_home_project(sources.project_folder, &source.home).await
        {
            return Err(CodexRulesError::ProjectIsCodexHome);
        }
    }
    let wanted = normalize_rule_subject(rule)?;
    let mut retried = false;
    loop {
        let making = read_files_making_rule(sources, &wanted).await?;
        if making.is_empty() {
            return Err(CodexRulesError::RuleNotFound);
        }
        if let Some((system_file, _)) = making
            .iter()
            .find(|(file, _)| file.origin == RuleFileOrigin::System)
        {
            return Err(CodexRulesError::RuleInUneditedFile {
                path: system_file.path.clone(),
            });
        }
        // Every file is held in one order, so two revokes never wait on each other.
        let paths = making
            .iter()
            .map(|(file, _)| (file.path.clone(), file.selected.clone()))
            .collect::<Vec<_>>();
        let holds = hold_codex_rule_files(paths).await?;
        // Each file is read again under the holds; where one changed since, the files are read
        // and their calls located again.
        let mut is_unchanged = true;
        for (file, _) in &making {
            if read_if_present(&file.path, file.selected.as_deref(), file.origin)
                .await?
                .as_deref()
                != Some(file.text.as_str())
            {
                if retried {
                    return Err(CodexRulesError::RevokeRefused {
                        path: file.path.clone(),
                        reason: "The rule file changed.".to_owned(),
                        failure: None,
                    });
                }
                retried = true;
                is_unchanged = false;
                break;
            }
        }
        if !is_unchanged {
            continue;
        }
        let edits = making
            .into_iter()
            .map(|(file, spans)| removal::RuleFileEdit {
                hold: holds.hold(&file.path),
                selected: file.selected,
                text: file.text,
                spans,
            })
            .collect();
        return removal::remove_rule_calls(sources, checker, edits).await;
    }
}

impl CodexProjectRules for CodexProjectRuleFiles {
    fn write<'call>(
        &'call self,
        codex_home: &'call Path,
        project_folder: &'call Path,
        rule: &'call ProviderAskRule,
        hold: &'call CodexRuleFileHold,
    ) -> BoxFuture<'call, Result<CodexProjectRuleWrite, CodexRulesError>> {
        async move {
            let repository = match self.repositories.port() {
                Some(repositories) => repositories
                    .read_repository(project_folder)
                    .await
                    .map_err(CodexRulesError::RepositoryUnreadable)?,
                None => None,
            };
            let common_git_folder = repository.map(|reading| reading.common_git_folder);
            write_codex_project_rule(
                &self.checker,
                &self.home_folder,
                codex_home,
                project_folder,
                common_git_folder.as_deref(),
                rule,
                hold,
            )
            .await
        }
        .boxed()
    }

    fn take_back<'call>(
        &'call self,
        change: &'call CodexProjectRuleWrite,
        hold: &'call CodexRuleFileHold,
    ) -> BoxFuture<'call, Result<(), CodexRulesError>> {
        take_back_codex_project_rule(change, hold).boxed()
    }
}

// Find only calls whose source identifies the approval's literal grant.
async fn read_files_making_rule(
    sources: &CodexRuleSources<'_>,
    wanted: &ProviderAskRule,
) -> Result<Vec<(RuleFileText, Vec<Range<usize>>)>, CodexRulesError> {
    let mut files = read_rule_file_texts(sources).await?;
    if wanted.action == ToolCallActionKind::Command {
        let own = project_rule_file(sources.project_folder);
        files.retain(|file| file.origin == RuleFileOrigin::Project && file.path == own);
    }
    let mut making = Vec::new();
    for file in files {
        let calls = rule_calls(&file.source()).await?;
        let Some(calls) = calls else {
            return Err(CodexRulesError::RevokeRefused {
                path: file.path,
                reason: "The rule's location could not be determined.".to_owned(),
                failure: None,
            });
        };
        let mut spans = Vec::new();
        for call in calls {
            if call.grant.as_ref() == Some(wanted) {
                spans.push(call.span);
            }
        }
        if !spans.is_empty() {
            making.push((file, spans));
        }
    }
    Ok(making)
}

/// Whether `project_folder`'s `.codex` folder is `codex_home`, as written or once resolved, which
/// Codex never reads as a project's.
pub(crate) async fn is_codex_home_project(project_folder: &Path, codex_home: &Path) -> bool {
    let project_settings = project_folder.join(CODEX_PROJECT_SETTINGS_FOLDER);
    if project_settings == codex_home {
        return true;
    }
    // A path that does not resolve is compared as written, as Codex's loader compares it.
    let resolve = |path: PathBuf| async move { resolve_real_location(&path).await.unwrap_or(path) };
    resolve(project_settings).await == resolve(codex_home.to_path_buf()).await
}

// A rule file as its lock knows it, one key for every spelling of the file.
async fn resolve_lock_key(file_path: &Path) -> Result<PathBuf, CodexRulesError> {
    resolve_real_location(file_path)
        .await
        .map_err(|failure| CodexRulesError::Read {
            path: file_path.to_path_buf(),
            failure,
        })
}

fn project_rules_folder(project_folder: &Path) -> PathBuf {
    project_folder
        .join(CODEX_PROJECT_SETTINGS_FOLDER)
        .join(CODEX_RULES_FOLDER)
}

fn project_rule_file(project_folder: &Path) -> PathBuf {
    project_rules_folder(project_folder).join(CODEX_PROJECT_RULE_FILE_NAME)
}

fn opposite_sense(sense: RememberedRuleSense) -> RememberedRuleSense {
    match sense {
        RememberedRuleSense::Allow => RememberedRuleSense::Block,
        RememberedRuleSense::Block => RememberedRuleSense::Allow,
    }
}

// The file's lines that hold anything, a line break's carriage return dropped.
fn rule_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|line| !line.chars().all(is_ecmascript_whitespace))
}

#[cfg(test)]
mod tests;
