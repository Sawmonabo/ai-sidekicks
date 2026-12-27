//! Follow the terminal installation on a live distribution, including custom provider homes.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::wsl::request_if_running;
use sidekicks_provider::driver::plugin::{PluginInventory, ProviderPlugins};
use sidekicks_provider::installation::command_override;
use sidekicks_provider::wsl::{GuestHome, Request};

use super::PluginRoot;
use crate::skill::SkillLibrary;
use crate::wsl;

/// Revisions and paths live only as long as the guest's registry watch.
#[derive(Default, Clone)]
pub(crate) struct Installations {
    revisions: HashMap<ProviderId, u64>,
    roots: Vec<PluginRoot>,
}

pub(crate) type Sources = Vec<(ProviderId, Arc<GuestHome>)>;

impl SkillLibrary {
    /// Resolves the terminal's folders without preparing any sign-in or starting a distribution.
    pub(crate) async fn guest_plugins(
        &self,
        place: &WslPlace,
    ) -> Result<(Sources, Vec<PathBuf>), HandlerError> {
        let settings = self
            .settings
            .read_machine_settings()
            .await
            .map_err(HandlerError::Internal)?;
        let mut sources = Vec::new();
        let mut paths = Vec::new();
        for (id, driver) in self.providers().drivers() {
            let Some(plugins) = driver.plugins() else {
                continue;
            };
            let request = Request::Prepare {
                place: place.clone(),
                provider: id.clone(),
                account: None,
            };
            let home: Option<GuestHome> = request_if_running(&self.spawner, place, &request)
                .await
                .map_err(internal)?;
            let Some(mut home) = home else {
                return Err(internal("The distribution stopped."));
            };
            home.require_running();
            home.command = command_override(
                &settings.provider_command_paths,
                id,
                Some(&Place::Wsl(place.clone())),
            )
            .map(|command| command.as_str().to_owned());
            for path in plugins.watch_paths(Some(&home)) {
                paths.push(guest_path(&path, place)?);
            }
            sources.push((id.clone(), Arc::new(home)));
        }
        Ok((sources, paths))
    }

    /// Failure of one provider leaves its last complete answer intact.
    pub(crate) async fn read_installations(
        &self,
        sources: Sources,
        installed: &mut Installations,
    ) -> bool {
        let mut changed = false;
        for (id, home) in sources {
            let result = async {
                let driver = self.providers().lookup(&id)?;
                let provider = super::plugins(&driver)?;
                installed.refresh(provider, &id, Arc::clone(&home)).await
            }
            .await;
            match result {
                Ok(modified) => changed |= modified,
                Err(error) => {
                    tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        provider = id.as_str(),
                        distro = home.place.distro.as_str(),
                        "Cannot refresh installed plugins"
                    );
                }
            }
        }
        changed
    }
}

impl Installations {
    /// All enabled plugins on this disk, in the provider's Linux spelling.
    pub(crate) fn roots(&self) -> Vec<PluginRoot> {
        self.roots.clone()
    }

    async fn refresh(
        &mut self,
        provider: &dyn ProviderPlugins,
        id: &ProviderId,
        home: Arc<GuestHome>,
    ) -> Result<bool, HandlerError> {
        if let Some(refresh) = provider.watched_settings(Some(Arc::clone(&home))) {
            refresh.await;
        }
        let revision = provider.revision(Some(Arc::clone(&home))).await?;
        if revision == self.revisions.get(id).copied() {
            return Ok(false);
        }
        let mut roots = Vec::new();
        if let Some(revision) = revision {
            roots = provider
                .installed(PluginInventory::Watched(Some(Arc::clone(&home))))
                .await?
                .roots;
            for root in &mut roots {
                for path in std::iter::once(&mut root.folder)
                    .chain(&mut root.skills)
                    .chain(&mut root.agents)
                {
                    *path = guest_path(path, &home.place)?;
                }
            }
            self.revisions.insert(id.clone(), revision);
        } else {
            self.revisions.remove(id);
        }
        self.roots.retain(|root| &root.provider != id);
        self.roots.extend(roots);
        Ok(true)
    }
}

fn guest_path(path: &std::path::Path, place: &WslPlace) -> Result<PathBuf, HandlerError> {
    wsl::picked(&path.to_string_lossy(), Some(place))
        .ok_or_else(|| internal("The provider returned a plugin from another place."))
}

fn internal(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> HandlerError {
    HandlerError::Internal(error.into())
}
