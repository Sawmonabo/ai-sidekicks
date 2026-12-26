//! Package locks are part of a saved version. A lock belongs to the language and exact program
//! bytes of one node. An unresolved package is recorded with the tool's message, so saving the
//! same document again can retry just that node.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::WorkflowNode;
use sidekicks_contracts::workflow::definition::refusals::WorkflowDefinitionFinding;
use sidekicks_contracts::workflow::definition::versions::WorkflowCodePackageWarning;
use sidekicks_contracts::workflow::run::control::WorkflowCodePackagesNotLockedDetails;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_std::error_description::describe_error;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio_util::sync::CancellationToken;

use super::CodePackages;
use crate::definitions::errors::DefinitionRefusal;
use crate::engine::ports::{PortError, ScriptRuntime};
use crate::kinds::code::Program;

const SCAN_IMPORTS: &str = r"
import {isBuiltin} from 'node:module';
const file = Bun.argv.at(-1);
const loader = file.endsWith('.ts') ? 'ts' : 'js';
const imports = new Bun.Transpiler({loader}).scanImports(await Bun.file(file).text());
const packages = imports.map(({path}) => path).filter(path =>
  !isBuiltin(path) && !path.startsWith('bun:') && path !== 'bun' &&
  !path.startsWith('.') && !path.startsWith('/') && !path.startsWith('#')
);
process.stdout.write(JSON.stringify(packages));
";

/// Each full-tier step's locked packages or the tool's refusal, keyed by the node id.
#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct CodeLocks(BTreeMap<String, PackageLock>);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "state", deny_unknown_fields)]
enum PackageLock {
    Locked {
        fingerprint: String,
        packages: LockedPackages,
    },
    Unresolved {
        detail: NonEmptyText,
    },
}

/// Data needed to reproduce the install without resolving any dependency again.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "tool", deny_unknown_fields)]
pub(crate) enum LockedPackages {
    /// Bun's text lock. The manifest is derived from the source again at install, so importing a
    /// lock cannot supply a different package list or preload.
    Bun {
        /// Empty for a program with no packages.
        lock: String,
    },
    /// A Python script's adjacent uv lock.
    Uv {
        /// The text uv locked for this script.
        lock: String,
    },
}

/// The package manifest and the mapping Bun applies only at import positions.
pub(super) struct BunImports {
    /// Dependencies for the private package manifest.
    pub(super) dependencies: BTreeMap<String, String>,
    /// Versioned import strings and their unversioned equivalents.
    pub(super) imports: BTreeMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
#[error("the step imports {0} at different versions")]
struct ConflictingVersions(String);

impl CodeLocks {
    /// Warnings for the saved version, in document order, without its dependency graphs.
    pub(crate) fn warnings(&self, nodes: &[WorkflowNode]) -> Vec<WorkflowCodePackageWarning> {
        nodes
            .iter()
            .filter_map(|node| {
                let detail = self.for_step(node.id.as_str(), Program::of(node)?).err()?;
                Some(WorkflowCodePackageWarning {
                    node_id: node.id.clone(),
                    detail: NonEmptyText::new(detail.to_owned())
                        .expect("a failed lock carries its reason"),
                })
            })
            .collect()
    }

    /// Refuses a start if the saved version has any unresolved Code node.
    pub(crate) fn check(&self, nodes: &[WorkflowNode]) -> Result<(), DomainError> {
        let warnings = self.warnings(nodes);
        let mut details = Vec::with_capacity(warnings.len());
        let mut node_ids = Vec::with_capacity(warnings.len());
        for warning in warnings {
            details.push(format!(
                "{} · {}",
                warning.node_id.as_str(),
                warning.detail.as_str()
            ));
            node_ids.push(warning.node_id);
        }
        if let Some(node_ids) = BoundedVec::new(node_ids) {
            return Err(DomainError::new(
                format!("Packages not locked. {}", details.join("\n")),
                RefusalCode::WorkflowCodePackagesNotLocked,
            )
            .with_detail(WorkflowCodePackagesNotLockedDetails { node_ids }));
        }
        Ok(())
    }

    /// Returns the matching program's lock, or why it cannot run.
    pub(crate) fn for_step(
        &self,
        node: &str,
        program: Program<'_>,
    ) -> Result<&LockedPackages, &str> {
        match self.0.get(node) {
            Some(PackageLock::Locked {
                fingerprint,
                packages,
            }) if *fingerprint == program.fingerprint()
                && packages.runtime() == program.runtime =>
            {
                Ok(packages)
            }
            Some(PackageLock::Unresolved { detail }) => Err(detail.as_str()),
            Some(PackageLock::Locked { .. }) | None => Err("Save this step to lock its packages."),
        }
    }
}

impl CodePackages {
    /// Carries each unchanged node's lock. A package named at two versions refuses the whole
    /// save. Other failures stay with the version so the person can fix it and save again.
    pub(crate) async fn lock(
        &self,
        nodes: &[WorkflowNode],
        mut previous: CodeLocks,
        cancel: &mut Option<AppendCancellation>,
    ) -> Result<CodeLocks, DefinitionRefusal> {
        let mut locks = BTreeMap::new();
        let mut findings = Vec::new();
        for node in nodes {
            let Some(program) = Program::of(node) else {
                continue;
            };
            let id = node.id.as_str();
            if previous.for_step(id, program).is_ok() {
                locks.insert(
                    id.to_owned(),
                    previous.0.remove(id).expect("the lock just matched"),
                );
                continue;
            }
            // The first new resolution starts staging and may install a runtime.
            // Once admitted, finish this save. Reused locks leave admission to the writer.
            let _guard = self.cache_lock(program.runtime).lock().await;
            crate::agent_tools::admit(cancel.take().as_ref())
                .map_err(DefinitionRefusal::Expired)?;
            let entry = match self.lock_program(program).await {
                Ok(packages) => PackageLock::Locked {
                    fingerprint: program.fingerprint(),
                    packages,
                },
                Err(error) => {
                    if let Some(conflict) = error.downcast_ref::<ConflictingVersions>() {
                        findings.push(WorkflowDefinitionFinding::CodePackagesUnresolved {
                            node_ids: BoundedVec::new(vec![node.id.clone()])
                                .expect("a conflicting import names one node"),
                            detail: NonEmptyText::new(conflict.0.clone())
                                .expect("a package name has at least one character"),
                        });
                        continue;
                    }
                    PackageLock::Unresolved {
                        detail: NonEmptyText::new(describe_error(&*error))
                            .expect("a package error has a message"),
                    }
                }
            };
            locks.insert(id.to_owned(), entry);
        }
        if findings.is_empty() {
            Ok(CodeLocks(locks))
        } else {
            Err(DefinitionRefusal::Refused { findings })
        }
    }

    async fn lock_program(&self, program: Program<'_>) -> Result<LockedPackages, PortError> {
        let cancel = CancellationToken::new();
        let staging = tempfile::tempdir_in(self.data_folder.path())?;
        let folder = staging.path();
        program.write(folder).await?;
        let packages = match program.runtime {
            ScriptRuntime::Bun => self.lock_bun(program, folder, &cancel).await?,
            ScriptRuntime::Python => {
                self.command(program.runtime, folder, &["python", "install"], &cancel)
                    .await?;
                self.command(
                    program.runtime,
                    folder,
                    &["lock", "--script", "step.py", "--no-build"],
                    &cancel,
                )
                .await?;
                LockedPackages::Uv {
                    lock: tokio::fs::read_to_string(folder.join("step.py.lock")).await?,
                }
            }
        };
        tokio::task::spawn_blocking(move || staging.close()).await??;
        Ok(packages)
    }

    async fn lock_bun(
        &self,
        program: Program<'_>,
        folder: &Path,
        cancel: &CancellationToken,
    ) -> Result<LockedPackages, PortError> {
        let BunImports { dependencies, .. } = self.scan_bun(program, folder, cancel).await?;
        let lock = if dependencies.is_empty() {
            String::new()
        } else {
            write_manifest(folder, &dependencies).await?;
            self.command(
                ScriptRuntime::Bun,
                folder,
                &["install", "--lockfile-only", "--ignore-scripts"],
                cancel,
            )
            .await?;
            tokio::fs::read_to_string(folder.join("bun.lock")).await?
        };
        Ok(LockedPackages::Bun { lock })
    }

    /// Scans without running the program. Fails on invalid imports or conflicting versions.
    pub(super) async fn scan_bun(
        &self,
        program: Program<'_>,
        folder: &Path,
        cancel: &CancellationToken,
    ) -> Result<BunImports, PortError> {
        let output = self
            .command(
                ScriptRuntime::Bun,
                folder,
                &["--no-install", "--eval", SCAN_IMPORTS, &program.file_name()],
                cancel,
            )
            .await?;
        let mut dependencies = BTreeMap::new();
        let mut imports = BTreeMap::new();
        for path in serde_json::from_slice::<Vec<String>>(&output)? {
            let (package, version, tail) = package_specifier(&path)?;
            let requested = version.unwrap_or("latest");
            if let Some(existing) = dependencies.insert(package.to_owned(), requested.to_owned())
                && existing != requested
            {
                return Err(Box::new(ConflictingVersions(package.to_owned())));
            }
            if version.is_some() {
                let bare = format!("{package}{tail}");
                imports.insert(path, bare);
            }
        }
        Ok(BunImports {
            dependencies,
            imports,
        })
    }
}

impl Program<'_> {
    /// A lock travels only with the source and language it was saved for.
    pub(super) fn fingerprint(self) -> String {
        let mut hash = blake3::Hasher::new();
        hash.update(self.extension.as_bytes());
        hash.update(&[0]);
        hash.update(self.source.as_bytes());
        hash.finalize().to_hex().to_string()
    }

    /// The filename seen by the tool that locks, installs and launches this step.
    pub(super) fn file_name(self) -> String {
        format!("step.{}", self.extension)
    }

    /// Writes the literal source and any default package metadata. Fails on a write error.
    pub(super) async fn write(self, folder: &Path) -> std::io::Result<()> {
        let file = folder.join(self.file_name());
        match self.runtime {
            ScriptRuntime::Python if !self.source.lines().any(|line| line == "# /// script") => {
                let with_header =
                    format!("# /// script\n# dependencies = []\n# ///\n{}", self.source);
                return tokio::fs::write(file, with_header).await;
            }
            ScriptRuntime::Bun => tokio::fs::write(folder.join("bunfig.toml"), "").await?,
            ScriptRuntime::Python => {}
        }
        tokio::fs::write(file, self.source).await
    }
}

impl LockedPackages {
    fn runtime(&self) -> ScriptRuntime {
        match self {
            Self::Bun { .. } => ScriptRuntime::Bun,
            Self::Uv { .. } => ScriptRuntime::Python,
        }
    }
}

/// Writes a manifest with no scripts or trust overrides. Fails on a write error.
pub(super) async fn write_manifest(
    folder: &Path,
    dependencies: &BTreeMap<String, String>,
) -> std::io::Result<()> {
    let manifest = json!({ "private": true, "dependencies": dependencies });
    tokio::fs::write(folder.join("package.json"), manifest.to_string()).await
}

// Bun identifies each import. Split a registry package, optional version and optional subpath,
// keeping the leading @scope/ with the name.
fn package_specifier(path: &str) -> Result<(&str, Option<&str>, &str), PortError> {
    let name_offset = if path.starts_with('@') {
        path.find('/').ok_or("missing scoped package name")? + 1
    } else {
        0
    };
    let name = &path[name_offset..];
    let end = name
        .find('/')
        .map_or(path.len(), |index| index + name_offset);
    let (package, version) = match name[..end - name_offset].find('@') {
        Some(index) => (
            &path[..name_offset + index],
            Some(&path[name_offset + index + 1..end]),
        ),
        None => (&path[..end], None),
    };
    if package.is_empty() || package.contains([':', '\\']) || version == Some("") {
        return Err(format!("Expected a package name in the import {path}.").into());
    }
    Ok((package, version, &path[end..]))
}
