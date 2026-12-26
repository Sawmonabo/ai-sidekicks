//! Install project plugins only on the daemon's account homes. Each connected service remembers
//! the revisions it loaded, and a fresh connection restores its extra roots before any listing.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use serde_json::json;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::process_path;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_pack::SkillPack;

use super::CodexService;
use crate::DESCRIPTOR;
use crate::app_server_protocol::{PLUGIN_INSTALL_METHOD, SKILLS_EXTRA_ROOTS_SET_METHOD};
use crate::service::home::CodexHomeKind;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// The pack revisions installed for this connection, serialized across the home's sessions.
#[derive(Default)]
pub(super) struct InstalledSkills {
    connection: Weak<CodexAppServerConnection>,
    revisions: HashMap<String, String>,
    has_personal_root: bool,
}

impl CodexService {
    /// Only a managed account can host project plugins and home-specific extra roots.
    pub(super) fn uses_skill_packs(&self) -> bool {
        matches!(
            self.home.kind,
            CodexHomeKind::Account(_) | CodexHomeKind::ApiKeyAccount(_) | CodexHomeKind::Switching
        )
    }

    /// Installs the session's current pack as a unit, before any thread start or skill listing.
    pub(crate) async fn load_skill_pack(
        &self,
        session_id: SessionId,
    ) -> Result<Arc<SkillPack>, CodexError> {
        if !self.uses_skill_packs() {
            return Ok(Arc::default());
        }
        let mut installed = self.installed_skills.lock().await;
        let source = self
            .dependencies
            .session_packs
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        let pack = source
            .skills(session_id, DESCRIPTOR.provider_id())
            .await
            .map_err(CodexError::Driver)?;
        let connection = self.connection()?;
        if !installed.connection.ptr_eq(&Arc::downgrade(&connection)) {
            crate::plugins::accounts::refresh(self).await?;
            installed.revisions.clear();
            installed.connection = Arc::downgrade(&connection);
            installed.has_personal_root = false;
        }
        if !installed.has_personal_root {
            let personal = self.dependencies.personal_home.join("skills");
            if tokio::fs::try_exists(&personal)
                .await
                .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?
            {
                let root = if self.dependencies.guest.is_some() {
                    process_path(&personal)
                } else {
                    personal.to_string_lossy().into_owned()
                };
                connection
                    .request(
                        SKILLS_EXTRA_ROOTS_SET_METHOD,
                        &json!({"extraRoots": [root]}),
                    )
                    .await?;
                installed.has_personal_root = true;
            }
        }
        if installed.revisions.get(&pack.name) != Some(&pack.plugin_revision) {
            for plugin in pack.plugins.keys() {
                connection
                    .request(
                        PLUGIN_INSTALL_METHOD,
                        &json!({
                            "marketplacePath":pack.marketplace, "pluginName":plugin
                        }),
                    )
                    .await?;
            }
            if installed
                .revisions
                .insert(pack.name.clone(), pack.plugin_revision.clone())
                .is_none()
            {
                source.plugins_installed();
            }
        }
        Ok(pack)
    }
}

impl CodexService {
    /// Refreshes the terminal's plugins between project pack updates.
    pub(crate) async fn refresh_plugins(&self) -> Result<(), CodexError> {
        let _installed = self.installed_skills.lock().await;
        crate::plugins::accounts::refresh(self).await
    }
}
