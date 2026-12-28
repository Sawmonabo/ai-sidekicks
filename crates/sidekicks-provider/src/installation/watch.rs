//! One nonrecursive watch covers lookup folders, links, scripts and executables. An event only
//! asks for another lookup. The target identity decides whether the provider changed.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Config, Event, EventKind, PathOp, RecommendedWatcher, Watcher};
use sidekicks_platforms::{
    PathRules, ProgramFolder, ProgramStart, is_native_command_path, real_path, visit_command_links,
};
use tokio::sync::mpsc;

use crate::command_search::{expand_folder, list_command_folders};
use crate::driver::ProviderDescriptor;

/// A bounded wakeup for a command's resolution chain.
pub struct CommandWatch {
    _watcher: RecommendedWatcher,
    events: mpsc::Receiver<io::Result<()>>,
}

#[derive(Default)]
struct Chain {
    folders: HashSet<PathBuf>,
    all_entries: HashSet<PathBuf>,
    names: HashSet<String>,
}

impl Chain {
    fn add_folder(&mut self, folder: &Path, watch_all: bool) -> bool {
        // Most PATH candidates are absent, especially with multiple extensions.
        // Their parent is already watched, so do not resolve it for every miss.
        if self.folders.contains(folder) {
            if watch_all {
                self.all_entries.insert(folder.to_owned());
            }
            return true;
        }
        if !is_native_command_path(folder) {
            return false;
        }
        let Ok(folder) = real_path(folder) else {
            return false;
        };
        if !is_native_command_path(&folder) {
            return false;
        }
        self.folders.insert(folder.clone());
        if watch_all {
            self.all_entries.insert(folder);
        }
        true
    }

    fn follow_links(&mut self, path: &Path) -> bool {
        visit_command_links(path, |entry| {
            if let Some(folder) = entry.parent() {
                let name = entry.file_name().and_then(|name| name.to_str());
                self.add_folder(folder, name.is_none());
                if let Some(name) = name {
                    self.names.insert(name.to_owned());
                }
            }
        })
    }

    fn add_program(&mut self, path: &Path) {
        if self.follow_links(path)
            && let Ok(target) = real_path(path)
            && let Some(folder) = target.parent()
        {
            self.add_folder(folder, true);
        }
    }

    fn relevant(&self, event: &Event) -> bool {
        event.need_rescan()
            || matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
            ) && event.paths.iter().any(|path| {
                if self.folders.contains(path)
                    || path
                        .parent()
                        .is_some_and(|parent| self.all_entries.contains(parent))
                {
                    return true;
                }
                let matches = |name: &std::ffi::OsStr| {
                    name.to_str().is_some_and(|name| {
                        self.names.contains(name)
                            || PathRules::NATIVE.has_case_insensitive_names()
                                && self
                                    .names
                                    .iter()
                                    .any(|candidate| candidate.eq_ignore_ascii_case(name))
                    })
                };
                path.file_name().is_some_and(matches)
                    || PathRules::NATIVE == PathRules::Windows
                        && path.file_stem().is_some_and(matches)
            })
    }
}

impl CommandWatch {
    /// Arms the whole chain in one batch, so macOS needs one event stream rebuild.
    pub async fn start(
        descriptor: &'static ProviderDescriptor,
        home: &Path,
        environment: &[(String, String)],
        typed: Option<String>,
        watch_paths: Vec<PathBuf>,
    ) -> io::Result<Self> {
        let home = home.to_owned();
        let environment = environment.to_vec();
        tokio::task::spawn_blocking(move || {
            let mut chain = Chain::default();
            let mut programs: HashSet<_> = watch_paths.into_iter().collect();
            let rules = PathRules::NATIVE;
            // Even a fixed launcher can start the first Node on PATH.
            let mut names = vec![ProgramStart::NODE_COMMAND];
            let folders = if let Some(path) = typed {
                programs.extend(rules.executable_candidates(
                    &path,
                    &environment,
                    Path::new(""),
                    &[],
                ));
                Vec::new()
            } else if let Some(lookup) = descriptor.command_lookup(rules) {
                names.extend_from_slice(lookup.names);
                list_command_folders(descriptor, &home, &environment)
            } else {
                Vec::new()
            };
            // Watch the version manager itself, including a missing ancestor.
            // Creating a new version need not touch any previously selected bin.
            for folder in &folders {
                if let ProgramFolder::EachVersion { versions, .. } = folder
                    && chain.follow_links(versions)
                {
                    chain.add_folder(versions, true);
                }
            }
            let search = rules
                .environment_value(&environment, "PATH")
                .unwrap_or_default()
                .split(rules.search_path_separator())
                .filter(|entry| !entry.is_empty())
                .map(PathBuf::from);
            for folder in search.chain(folders.into_iter().flat_map(expand_folder)) {
                if !chain.follow_links(&folder) || !chain.add_folder(&folder, false) {
                    continue;
                }
                for name in &names {
                    let command = folder.join(name);
                    if let Some(path) = command.to_str() {
                        for candidate in
                            rules.executable_candidates(path, &environment, Path::new(""), &[])
                        {
                            chain.add_program(&candidate);
                        }
                    }
                }
            }
            chain.names.extend(names.into_iter().map(str::to_owned));
            for program in programs {
                if let Some(folder) = program.parent() {
                    chain.add_folder(folder, true);
                }
                chain.add_program(&program);
            }
            let mut paths = chain
                .folders
                .iter()
                .map(PathOp::watch_non_recursive)
                .collect();
            let (writes, events) = mpsc::channel(1);
            let mut watcher = RecommendedWatcher::new(
                move |event: notify::Result<Event>| {
                    let signal = match event {
                        Ok(event) if chain.relevant(&event) => Ok(()),
                        Ok(_) => return,
                        Err(error) => Err(io::Error::other(error)),
                    };
                    // A wake already waiting covers every intervening change.
                    if let Err(mpsc::error::TrySendError::Full(Err(error))) =
                        writes.try_send(signal)
                    {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "the provider command watch lost events"
                        );
                    }
                },
                Config::default().with_follow_symlinks(false),
            )
            .map_err(io::Error::other)?;
            // notify keeps earlier registrations. Each failed root consumes one
            // operation, so only the unattempted suffix needs another batch.
            while let Err(error) = watcher.update_paths(paths) {
                if error.origin.is_none() {
                    return Err(io::Error::other(error));
                }
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "a provider command folder could not be watched"
                );
                paths = error.remaining;
                if paths.is_empty() {
                    break;
                }
            }
            Ok(Self {
                _watcher: watcher,
                events,
            })
        })
        .await?
    }

    /// Waits until one second after the last relevant change, or reports a lost watch.
    pub async fn changed(&mut self) -> io::Result<()> {
        let read = |event: Option<io::Result<()>>| {
            event.unwrap_or_else(|| Err(io::Error::other("The command watch closed.")))
        };
        read(self.events.recv().await)?;
        while let Ok(event) = tokio::time::timeout(Duration::from_secs(1), self.events.recv()).await
        {
            read(event)?;
        }
        Ok(())
    }
}
