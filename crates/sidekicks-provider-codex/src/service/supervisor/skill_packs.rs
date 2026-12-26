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
    // None means a redial or retained service still needs its roots replaced.
    has_personal_root: Option<bool>,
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
        let personal = self.launch_personal_home();
        self.check_personal_connection(&connection)?;
        if !installed.connection.ptr_eq(&Arc::downgrade(&connection)) {
            crate::plugins::accounts::refresh(self, &connection, &personal).await?;
            installed.revisions.clear();
            // A redial may reach the previous process, whose extra roots survived the
            // disconnect. A retained service may also remember an earlier registration.
            let retained = self.lock_live().retained;
            let empty = installed.connection.ptr_eq(&Weak::new())
                || installed.has_personal_root == Some(false);
            installed.has_personal_root = (empty && !retained).then_some(false);
            installed.connection = Arc::downgrade(&connection);
        }
        let skills = personal.join("skills");
        let exists = tokio::fs::try_exists(&skills)
            .await
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        if installed.has_personal_root != Some(exists) {
            let roots = if !exists {
                Vec::new()
            } else if self.dependencies.guest.is_some() {
                vec![process_path(&skills)]
            } else {
                vec![skills.to_string_lossy().into_owned()]
            };
            self.check_personal_connection(&connection)?;
            installed.has_personal_root = None;
            connection
                .request(SKILLS_EXTRA_ROOTS_SET_METHOD, &json!({"extraRoots": roots}))
                .await?;
            installed.has_personal_root = Some(exists);
        }
        if installed.revisions.get(&pack.name) != Some(&pack.plugin_revision) {
            for plugin in pack.plugins.keys() {
                self.check_personal_connection(&connection)?;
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
        self.check_personal_connection(&connection)?;
        Ok(pack)
    }

    /// Refreshes the terminal's plugins between project pack updates.
    pub(crate) async fn refresh_plugins(&self) -> Result<(), CodexError> {
        let _installed = self.installed_skills.lock().await;
        let connection = self.connection()?;
        let personal = self.launch_personal_home();
        self.check_personal_connection(&connection)?;
        crate::plugins::accounts::refresh(self, &connection, &personal).await?;
        self.check_personal_connection(&connection)
    }

    /// A reconnect or restart during a file read must not redirect a settings write.
    pub(crate) fn check_personal_connection(
        &self,
        connection: &CodexAppServerConnection,
    ) -> Result<(), CodexError> {
        if connection.is_closed() || !std::ptr::eq(self.connection()?.as_ref(), connection) {
            return Err(CodexError::Transport {
                detail: "Codex connection changed".to_owned(),
                cause: None,
            });
        }
        self.check_personal_home()
    }
}
