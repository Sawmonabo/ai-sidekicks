//! One nonrecursive watch covers the lookup folders, links and resolved command. An event only
//! asks for another lookup. The target identity decides whether the provider changed.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Config, Event, EventKind, PathOp, RecommendedWatcher, Watcher};
use sidekicks_platforms::{PathRules, find_executables, real_path};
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
    chain: HashSet<PathBuf>,
    names: HashSet<String>,
}

impl Chain {
    fn add_folder(&mut self, folder: &Path, chain: bool) {
        if let Ok(folder) = real_path(folder) {
            self.folders.insert(folder.clone());
            if chain {
                self.chain.insert(folder);
            }
        }
    }

    fn add_program(&mut self, path: &Path) {
        let mut next = path.to_path_buf();
        let mut visited = HashSet::new();
        while visited.insert(next.clone()) && visited.len() <= 64 {
            let mut follow = None;
            for entry in next.ancestors() {
                if let Some(folder) = entry.parent()
                    && let Ok(target) = std::fs::read_link(entry)
                {
                    self.add_folder(folder, true);
                    follow = Some(
                        folder
                            .join(target)
                            .join(next.strip_prefix(entry).expect("ancestor of command")),
                    );
                    break;
                }
            }
            let Some(link) = follow else { break };
            next = link;
        }
        if let Ok(target) = real_path(path)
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
                        .is_some_and(|parent| self.chain.contains(parent))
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
        target: Option<PathBuf>,
    ) -> io::Result<Self> {
        let home = home.to_owned();
        let environment = environment.to_vec();
        tokio::task::spawn_blocking(move || {
            let mut chain = Chain::default();
            if let Some(path) = typed {
                let path = Path::new(&path);
                if let Some(parent) = path.parent() {
                    chain.add_folder(parent, true);
                }
                chain.add_program(path);
            } else if let Some(lookup) = descriptor.command_lookup(PathRules::NATIVE) {
                let folders = list_command_folders(descriptor, &home, &environment);
                let rules = PathRules::NATIVE;
                let search = rules
                    .environment_value(&environment, "PATH")
                    .unwrap_or_default()
                    .split(rules.search_path_separator())
                    .filter(|entry| !entry.is_empty())
                    .map(PathBuf::from);
                for folder in search.chain(folders.into_iter().flat_map(expand_folder)) {
                    chain.add_folder(&folder, false);
                    for &name in lookup.names {
                        chain.names.insert(name.to_owned());
                        let command = folder.join(name);
                        if let Some(path) = command.to_str() {
                            for program in find_executables(path, &environment, Path::new(""), &[])
                            {
                                chain.add_program(&program);
                            }
                        }
                    }
                }
            }
            if let Some(target) = target
                && let Some(folder) = target.parent()
            {
                chain.add_folder(folder, true);
            }
            let paths = chain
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
                        tracing::warn!(%error,"the provider command watch lost events");
                    }
                },
                Config::default().with_follow_symlinks(false),
            )
            .map_err(io::Error::other)?;
            watcher.update_paths(paths).map_err(io::Error::other)?;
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
