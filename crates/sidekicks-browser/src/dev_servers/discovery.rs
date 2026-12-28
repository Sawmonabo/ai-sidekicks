//! Only this user's project listeners are probed. The guest keeps process arguments and
//! working directories local and returns the same small reading as a native scan.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::{StreamExt as _, stream};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::preview::dev_server::PreviewDevServer;
use sidekicks_contracts::terminal::TerminalId;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_contracts::wire::text::NonEmptyText;
pub(super) use sidekicks_platforms::wsl::loopback::Endpoint;
use sidekicks_platforms::wsl::loopback::{ListenerAddresses, NetworkingMode};
use sidekicks_platforms::wsl::{Operation, WslStream};
use sidekicks_platforms::{
    ParentProcess, PathRules, Spawner, pin_process_for_inspection, read_listening_sockets,
    read_parent_process, read_process_arguments, read_process_working_folder,
};

use super::shared::Listener;

/// One scan of a distribution, including ports requested independently of a project.
#[derive(Serialize, Deserialize)]
pub struct ReadListeners {
    pub(super) scopes: Vec<Scope>,
    /// Observations include shared ports. Only a page opening needs a network route.
    pub(super) observing: Option<HashSet<Port>>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Scan {
    pub(super) groups: Vec<Vec<Candidate>>,
    pub(super) listeners: Vec<Listener>,
    pub(super) networking: Option<NetworkingMode>,
}

impl Operation for ReadListeners {
    const SERVICE: &'static str = "dev-servers";
}

/// The project and session process roots to match against a single listener reading.
#[derive(Serialize, Deserialize)]
pub(super) struct Scope {
    pub(super) folders: Vec<PathBuf>,
    pub(super) terminals: Vec<TerminalId>,
    pub(super) roots: Vec<u32>,
    pub(super) requested: Vec<Port>,
    pub(super) known: Vec<Candidate>,
}

/// A discovered server, or a requested port whose listener the browser is following.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Candidate {
    pub(super) endpoint: Endpoint,
    pub(super) server: Option<PreviewDevServer>,
    http: Option<bool>,
}

impl Candidate {
    /// Keep failed probes in the cache without exposing an unverified guest service.
    pub(super) fn reachable(&self) -> bool {
        self.endpoint.address.ip().is_loopback() || self.server.is_some()
    }

    /// Check a guest result before keeping it for discovery or for restoration.
    pub(super) fn valid(&self) -> bool {
        self.endpoint.is_valid()
            && match &self.server {
                Some(server) => {
                    self.http == Some(true) && server.port.get() == self.endpoint.address.port()
                }
                None => {
                    self.http == Some(false)
                        || (self.http.is_none() && self.endpoint.address.ip().is_loopback())
                }
            }
    }
}

/// Answers a distribution request using that distribution's process tree and network namespace.
pub async fn serve(
    spawner: &Spawner,
    arguments: serde_json::Value,
    mut stream: WslStream,
    shell_process_ids: fn(&[TerminalId]) -> Vec<u32>,
) -> io::Result<()> {
    let mut query: ReadListeners = serde_json::from_value(arguments)?;
    for scope in &mut query.scopes {
        scope.roots.extend(shell_process_ids(&scope.terminals));
    }
    let opening = query.observing.is_none();
    let mut scan = query.read(true).await?;
    if opening
        && scan
            .groups
            .iter()
            .flatten()
            .any(|candidate| candidate.endpoint.address.ip().is_loopback())
    {
        scan.networking = NetworkingMode::guest(spawner).await;
    }
    stream.reply(&scan).await
}

type Probes = HashMap<Endpoint, Option<bool>>;

impl ReadListeners {
    /// Only observations can request shared listeners outside a project.
    pub(super) fn observes(&self, port: Port) -> bool {
        self.observing
            .as_ref()
            .is_some_and(|ports| ports.contains(&port))
    }

    /// Reads one local process table and probes each new project listener once.
    pub(super) async fn read(self, guest: bool) -> io::Result<Scan> {
        let (mut scan, mut probes) = tokio::task::spawn_blocking(move || {
            let addresses = if guest {
                ListenerAddresses::guest()?
            } else {
                ListenerAddresses::default()
            };
            self.inspect(&addresses)
        })
        .await??;
        if probes.values().any(Option::is_none) {
            // A local response of any status proves HTTP. No cookies, proxies, follow-up
            // requests or page contents are needed, even for a redirect to another service.
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_millis(600))
                .pool_max_idle_per_host(0)
                .build()
                .map_err(io::Error::other)?;
            let pending: Vec<_> = probes
                .iter()
                .filter_map(|(&endpoint, answer)| answer.is_none().then_some(endpoint))
                .collect();
            let mut answers = stream::iter(pending)
                .map(|endpoint| {
                    let request = client.head(format!("http://{}/", endpoint.address));
                    async move { (endpoint, request.send().await.is_ok()) }
                })
                .buffer_unordered(8);
            while let Some((endpoint, answered)) = answers.next().await {
                probes.insert(endpoint, Some(answered));
            }
        }
        for candidate in scan.groups.iter_mut().flatten() {
            if candidate.server.is_some() {
                candidate.http = probes[&candidate.endpoint];
                if candidate.http != Some(true) {
                    candidate.server = None;
                }
            }
        }
        Ok(scan)
    }

    fn inspect(&self, addresses: &ListenerAddresses) -> io::Result<(Scan, Probes)> {
        let mut groups = vec![Vec::new(); self.scopes.len()];
        let mut probes: HashMap<_, _> = self
            .scopes
            .iter()
            .flat_map(|scope| &scope.known)
            .filter_map(|known| Some((known.endpoint, Some(known.http?))))
            .collect();
        let mut processes = HashMap::new();
        let sockets = read_listening_sockets()?;
        let mut listeners = Vec::new();
        let named: HashSet<_> = sockets
            .iter()
            .filter_map(|socket| {
                let port = Port::new(socket.address.port())?;
                self.observes(port).then_some(socket.process_id)
            })
            .collect();
        for socket in sockets {
            let Some(address) = addresses.resolve(socket.address) else {
                continue;
            };
            let Some(port) = Port::new(address.port()) else {
                continue;
            };
            if socket.process_id == std::process::id()
                || (self.scopes.is_empty() && !named.contains(&socket.process_id))
            {
                continue;
            }
            let owner = processes.entry(socket.process_id).or_insert_with(|| {
                match Owner::read(
                    socket.process_id,
                    &self.scopes,
                    named.contains(&socket.process_id),
                ) {
                    Ok(owner) => owner,
                    Err(error) => {
                        tracing::debug!(
                            error = &error as &dyn std::error::Error,
                            "Couldn't inspect a listening process"
                        );
                        None
                    }
                }
            });
            if self.observes(port)
                && Endpoint::shared_address(address)
                && owner.as_ref().is_none_or(|owner| !owner.relay)
            {
                listeners.push(Listener {
                    address,
                    identity: owner
                        .as_ref()
                        .map(|owner| (socket.process_id, owner.started)),
                    framework: owner
                        .as_ref()
                        .and_then(|owner| owner.framework)
                        .and_then(|name| NonEmptyText::new(name.to_owned())),
                });
            }
            let Some(owner) = owner else {
                continue;
            };
            let endpoint = Endpoint {
                address,
                process: socket.process_id,
                started: owner.started,
            };
            for ((scope, group), &membership) in
                self.scopes.iter().zip(&mut groups).zip(&owner.membership)
            {
                if membership.is_none()
                    && (!address.ip().is_loopback() || !scope.requested.contains(&port))
                {
                    continue;
                }
                let server = membership.map(|started_here| {
                    probes.entry(endpoint).or_default();
                    let name = owner.framework.and_then(|_| {
                        owner
                            .folder
                            .as_ref()?
                            .file_name()?
                            .to_str()
                            .and_then(|name| NonEmptyText::new(name.to_owned()))
                    });
                    PreviewDevServer {
                        port,
                        started_here,
                        name,
                        framework: owner
                            .framework
                            .and_then(|name| NonEmptyText::new(name.to_owned())),
                    }
                });
                group.push(Candidate {
                    endpoint,
                    server,
                    http: None,
                });
            }
        }
        for group in &mut groups {
            group.sort_unstable_by_key(|row| {
                let endpoint = row.endpoint;
                (
                    endpoint.address.port(),
                    endpoint.address.is_ipv4(),
                    !endpoint.address.ip().is_loopback(),
                    endpoint.address.ip(),
                    endpoint.process,
                )
            });
            group.dedup_by_key(|row| row.endpoint);
        }
        Ok((
            Scan {
                groups,
                listeners,
                networking: None,
            },
            probes,
        ))
    }
}

struct Owner {
    relay: bool,
    started: u64,
    folder: Option<PathBuf>,
    framework: Option<&'static str>,
    // Each session gets a started-here mark, or nothing when this isn't its project.
    membership: Vec<Option<bool>>,
}

impl Owner {
    fn read(id: u32, scopes: &[Scope], named: bool) -> io::Result<Option<Self>> {
        let Some(process) = pin_process_for_inspection(id)? else {
            return Ok(None);
        };
        let Some(record) = process.record()? else {
            return Ok(None);
        };
        let relay = named && sidekicks_platforms::wsl::loopback::is_relay(&process)?;
        let (folder, membership) = if scopes.is_empty() {
            (None, Vec::new())
        } else {
            Self::membership(&process, scopes)?
        };
        let framework = if named || membership.iter().any(Option::is_some) {
            read_process_arguments(&process)
                .unwrap_or_else(|error| {
                    tracing::debug!(
                        error = &error as &dyn std::error::Error,
                        "Couldn't name the listening program"
                    );
                    None
                })
                .iter()
                .flatten()
                .find_map(|argument| framework(argument))
        } else {
            None
        };
        if process.record()?.as_ref() != Some(&record) {
            return Ok(None);
        }
        Ok(Some(Self {
            relay,
            started: record.start(),
            folder,
            framework,
            membership,
        }))
    }
    fn membership(
        process: &sidekicks_platforms::PinnedProcess,
        scopes: &[Scope],
    ) -> io::Result<(Option<PathBuf>, Vec<Option<bool>>)> {
        let id = process.id();
        let mut ancestors = vec![id];
        let mut current = process.clone();
        while let ParentProcess::Pinned(parent) = read_parent_process(&current)? {
            if parent.id() == std::process::id() || ancestors.contains(&parent.id()) {
                break;
            }
            ancestors.push(parent.id());
            current = parent;
        }
        let folder = match read_process_working_folder(id) {
            Ok(path) => Some(path),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                ) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        let components = folder
            .as_deref()
            .map(|path| PathRules::NATIVE.comparable_components(path));
        let membership: Vec<_> = scopes
            .iter()
            .map(|scope| {
                let started_here = ancestors.iter().any(|id| scope.roots.contains(id));
                let belongs = started_here
                    || components.as_ref().is_some_and(|components| {
                        scope.folders.iter().any(|folder| {
                            folder.is_absolute()
                                && components
                                    .starts_with(&PathRules::NATIVE.comparable_components(folder))
                        })
                    });
                belongs.then_some(started_here)
            })
            .collect();
        Ok((folder, membership))
    }
}

fn framework(argument: &str) -> Option<&'static str> {
    let command = Path::new(argument).file_stem()?.to_str()?;
    Some(match command {
        "vite" => "Vite",
        "next" | "next-server" => "Next.js",
        "nuxt" | "nuxi" => "Nuxt",
        "astro" => "Astro",
        "webpack" | "webpack-dev-server" => "webpack",
        "remix" => "Remix",
        "svelte-kit" | "sveltekit" => "SvelteKit",
        "react-scripts" => "Create React App",
        "ng" => "Angular",
        "gatsby" => "Gatsby",
        "flask" => "Flask",
        "uvicorn" => "Uvicorn",
        "rails" => "Rails",
        "manage" => "Django",
        _ if command.starts_with("next-server (v") => "Next.js",
        _ => return None,
    })
}
