//! The daemon's tool servers as a provider reaches them at an address on the listener: each
//! spawn's entry is added under a secret the daemon's key derives for its address, which its
//! configuration carries as an `Authorization` header, so the address itself holds no secret and
//! a later start of the daemon makes the same secret again.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::tool_server_route::{
    FrontedToolServer, OpenedToolServerRoute, ToolServerRoute, ToolServerRouteEntry,
    ToolServerSpawn,
};
use sidekicks_std::mutex_lock::lock;

use crate::tools::entries::{ToolServerEntries, ToolServerEntryGuard};
use crate::tools::group::AgentTool;
use crate::tools::secret_key::ToolServerSecretKey;
use crate::tools::server::ToolServerPath;

/// The header a spawn's secret travels in.
const AUTHORIZATION_HEADER: &str = "Authorization";

/// The bytes the schema bound adds over the largest offered session tool's compact schema, since a
/// provider counts the schema in its own form, which may run longer.
const SCHEMA_BOUND_MARGIN_BYTES: usize = 1_024;

/// The route to the tool servers on the listener at `127.0.0.1:<port>`, adding each spawn's entry
/// to the table every request is admitted against.
pub struct AgentToolServerRoute {
    /// Every live spawn's entry.
    entries: Arc<ToolServerEntries>,
    /// The listener's port on `127.0.0.1`.
    port: u16,
    /// The port an earlier start kept, which another program held, so the listener moved off it.
    moved_from: Option<u16>,
    /// Each session this start opened an entry of, kept only once the listener moved: a
    /// conversation of one of them calls this start's address, not the earlier one.
    opened_sessions: Mutex<HashSet<SessionId>>,
    /// The key every entry's secret is derived from.
    key: Arc<ToolServerSecretKey>,
    /// The bytes of the largest input schema the offered session tools list, plus the margin.
    schema_bound_bytes: usize,
}

impl AgentToolServerRoute {
    /// The route on the listener at `port`, moved off the port `moved_from` an earlier start kept
    /// where it is `Some`, admitting against `entries`, its secrets derived from `key`, its schema
    /// bound taken over `session_tools`, the session tools the daemon answers.
    pub fn new(
        entries: Arc<ToolServerEntries>,
        port: u16,
        moved_from: Option<u16>,
        key: Arc<ToolServerSecretKey>,
        session_tools: &[AgentTool],
    ) -> Self {
        let largest_schema_bytes = session_tools
            .iter()
            .chain(&super::tasks::TOOLS)
            .map(|tool| {
                (tool.listed_schema)()
                    .expect("each listed schema writes, as the daemon's listing test shows")
                    .to_string()
                    .len()
            })
            .chain(entries.browser.iter().flat_map(|group| {
                group.builtins().iter().map(|tool| {
                    serde_json::to_vec(&tool.input_schema)
                        .expect("a browser schema is a JSON object")
                        .len()
                })
            }))
            .max()
            .unwrap_or_default();
        Self {
            entries,
            port,
            moved_from,
            opened_sessions: Mutex::default(),
            key,
            schema_bound_bytes: largest_schema_bytes + SCHEMA_BOUND_MARGIN_BYTES,
        }
    }

    fn registration(
        &self,
        guard: &ToolServerEntryGuard,
    ) -> Option<(
        u16,
        Box<sidekicks_provider::port::tool_server_route::RegisterServers>,
    )> {
        let proxy = self.entries.proxy.clone()?;
        let key = Arc::clone(&self.key);
        let registration = guard.registration();
        Some((
            self.port,
            Box::new(move |servers, port| {
                let mut entries = Vec::with_capacity(servers.len());
                let mut admitted = Vec::with_capacity(servers.len());
                // Only an unchanged grant can answer a previous conversation's address.
                // Never put the private grant digest itself in a URL.
                let seed = key.derive_key("ai-sidekicks external server grant");
                for server in servers {
                    let Some(receipt) = server.adoption_receipt else {
                        return Vec::new();
                    };
                    let mut digest = blake3::Hasher::new_keyed(&seed);
                    digest.update(receipt.as_bytes());
                    let path = registration.path(&server, digest);
                    let token = key.secret_of(&path);
                    let entry = ToolServerRouteEntry {
                        server_name: server.provider_name.as_str().to_owned(),
                        url: format!("http://127.0.0.1:{port}{path}"),
                        http_headers: vec![(
                            AUTHORIZATION_HEADER.to_owned(),
                            (*token.header_value()).clone(),
                        )],
                        tool_input_schema_max_bytes: 0,
                    };
                    entries.push((path.server_name.clone(), entry));
                    admitted.push((server, path, token));
                }
                registration.replace(proxy.as_ref(), admitted, &[]);
                entries
                    .into_iter()
                    .filter_map(|(name, entry)| {
                        let connection = registration.connection(&name)?;
                        Some(FrontedToolServer { entry, connection })
                    })
                    .collect()
            }),
        ))
    }

    // Adds `spawn`'s entry on each of `server_names`. Answers each server's entry as the spawn's
    // configuration carries it and the guard that keeps the spawn admitted.
    fn open_entry(
        &self,
        spawn: ToolServerSpawn,
        server_names: &[&'static str],
    ) -> (Vec<ToolServerRouteEntry>, ToolServerEntryGuard) {
        if self.moved_from.is_some() {
            lock(&self.opened_sessions).insert(spawn.session_id);
        }
        // A provider that shortens large schemas must leave the agent descriptions intact.
        let listing_bytes = spawn.bridge.agents.as_ref().map_or(0, |listing| {
            serde_json::to_string(&**listing)
                .expect("agent descriptions are text")
                .len()
        });
        let schema_bound_bytes =
            spawn
                .bridge
                .workflow
                .as_ref()
                .map_or(self.schema_bound_bytes, |tool| {
                    let size = serde_json::to_vec(&tool.input_schema)
                        .expect("a JSON object writes")
                        .len();
                    self.schema_bound_bytes
                        .max(size + SCHEMA_BOUND_MARGIN_BYTES)
                });
        let mut entries = Vec::with_capacity(server_names.len());
        let mut servers = Vec::with_capacity(server_names.len());
        for server_name in server_names {
            let path = ToolServerPath {
                session_id: spawn.session_id,
                conversation: spawn.conversation,
                server_name: (*server_name).to_owned(),
            };
            let token = self.key.secret_of(&path);
            entries.push(ToolServerRouteEntry {
                server_name: (*server_name).to_owned(),
                url: format!("http://127.0.0.1:{}{path}", self.port),
                http_headers: vec![(
                    AUTHORIZATION_HEADER.to_owned(),
                    (*token.header_value()).clone(),
                )],
                tool_input_schema_max_bytes: schema_bound_bytes + listing_bytes,
            });
            servers.push((*server_name, token));
        }
        (entries, self.entries.insert(spawn, servers))
    }
}

impl ToolServerRoute for AgentToolServerRoute {
    fn open(&self, spawn: ToolServerSpawn, server_names: &[&'static str]) -> OpenedToolServerRoute {
        let (entries, guard) = self.open_entry(spawn, server_names);
        let browser = guard.browser();
        let registration = self.registration(&guard);
        let mut opened = OpenedToolServerRoute::new(entries, Box::new(guard));
        opened.browser = browser;
        opened.registration = registration;
        opened
    }

    fn adopt(
        &self,
        spawn: ToolServerSpawn,
        server_names: &[&'static str],
    ) -> OpenedToolServerRoute {
        let (session_id, conversation) = (spawn.session_id, spawn.conversation);
        let (entries, guard) = self.open_entry(spawn, server_names);
        let adoption = self
            .entries
            .adopt(session_id, conversation, Arc::clone(&self.key));
        // The adoption goes first, so it never answers through an entry already let go.
        let browser = guard.browser();
        let registration = self.registration(&guard);
        let mut opened = OpenedToolServerRoute::new(entries, Box::new((adoption, guard)));
        opened.browser = browser;
        opened.registration = registration;
        opened
    }

    fn has_moved_for(&self, session_id: SessionId) -> bool {
        self.moved_from.is_some() && !lock(&self.opened_sessions).contains(&session_id)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use reqwest::StatusCode;
    use reqwest::header::WWW_AUTHENTICATE;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_provider::driver::test_registry::second_provider;
    use sidekicks_provider::port::tool_server_route::{
        OpenedToolServerRoute, ToolServerConversation, ToolServerRoute, ToolServerSpawn,
    };
    use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
    use sidekicks_store::credential_store::SecretKeychain;
    use sidekicks_store::credential_store::service::KeychainService;
    use sidekicks_store::credential_store::test_keychain::test_keychain;

    use super::AgentToolServerRoute;
    use crate::tools::entries::tests::dispatcher;
    use crate::tools::listener::tests::{SECOND_SESSION, Served, initialize, ping, serve_stub};
    use crate::tools::secret_key::ToolServerSecretKey;
    use crate::tools::server::ToolServerPath;
    use crate::tools::session;

    const REVISION: &str = "2025-11-25";

    /// The second stand-in provider's spawn of `session_id` under a key of its own.
    fn stand_in_spawn(session_id: SessionId) -> ToolServerSpawn {
        ToolServerSpawn {
            session_id,
            conversation: ToolServerConversation::mint(),
            provider: second_provider(),
            dispatcher: dispatcher(),
            bridge: sidekicks_provider::driver::native_helpers::BridgeListing::default(),
            hook_tools: None,
        }
    }

    /// The path and the secret of the daemon's entry `opened` carries.
    fn path_and_secret(opened: &OpenedToolServerRoute) -> (String, String) {
        let entry = opened
            .entry(DAEMON_TOOL_SERVER_NAME)
            .expect("the spawn opened the daemon's entry");
        let path = entry
            .url
            .strip_prefix("http://127.0.0.1:4100")
            .expect("the address is the listener's")
            .to_owned();
        let [(_, value)] = entry.http_headers.as_slice() else {
            panic!("the entry carries one header");
        };
        let secret = value
            .strip_prefix("Bearer ")
            .expect("the header presents a bearer secret");
        assert!(!entry.url.contains(secret), "the address holds no secret");
        (path, secret.to_owned())
    }

    /// The route over `served`'s entries, its secrets derived from the key `keychain` keeps.
    async fn route_over(served: &Served, keychain: &dyn SecretKeychain) -> AgentToolServerRoute {
        let key = ToolServerSecretKey::read_or_create(keychain)
            .await
            .expect("the test keychain keeps the key");
        AgentToolServerRoute::new(
            Arc::clone(&served.entries),
            4_100,
            None,
            Arc::new(key),
            &session::TOOLS,
        )
    }

    // Adoption serves the earlier start's conversation only under the secret this daemon issued
    // for it, and only while the new spawn holds the adoption.
    #[tokio::test]
    async fn an_adopted_conversation_only_accepts_its_original_secret() {
        let (_data_folder, _platform_store, keychain) =
            test_keychain(KeychainService::ToolServerKey);
        let session_id = SessionId::new(SECOND_SESSION).expect("the text is a UUID");

        let earlier = serve_stub().await;
        let spawn = stand_in_spawn(session_id);
        let earlier_path = ToolServerPath {
            session_id,
            conversation: spawn.conversation,
            server_name: DAEMON_TOOL_SERVER_NAME.to_owned(),
        };
        let kept = route_over(&earlier, keychain.as_ref())
            .await
            .open(spawn, &[DAEMON_TOOL_SERVER_NAME]);
        let (path, secret) = path_and_secret(&kept);
        let kept_session = earlier.handshake(&path, &secret, REVISION).await;
        drop((kept, earlier));

        let later = serve_stub().await;
        let route = route_over(&later, keychain.as_ref()).await;
        let adopted = route.adopt(stand_in_spawn(session_id), &[DAEMON_TOOL_SERVER_NAME]);
        let answered = ping(&later, &path, &kept_session, REVISION)
            .bearer_auth(&secret)
            .send()
            .await
            .expect("an answer");
        assert_eq!(answered.status(), StatusCode::OK);

        let other_key = ToolServerSecretKey::of_bytes(7).secret_of(&earlier_path);
        let refused = initialize(&later, &path, REVISION)
            .bearer_auth(other_key.text().as_str())
            .send()
            .await
            .expect("an answer");
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        assert!(!refused.headers().contains_key(WWW_AUTHENTICATE));

        let other_session = ToolServerPath {
            session_id: SessionId::new("0192f3a4-5b6c-7d8e-9f01-23456789abcf")
                .expect("the text is a UUID"),
            conversation: ToolServerConversation::mint(),
            server_name: DAEMON_TOOL_SERVER_NAME.to_owned(),
        };
        let its_own = route.key.secret_of(&other_session);
        let refused = initialize(&later, &other_session.to_string(), REVISION)
            .bearer_auth(its_own.text().as_str())
            .send()
            .await
            .expect("an answer");
        assert_eq!(
            refused.status(),
            StatusCode::UNAUTHORIZED,
            "another session's address, under the secret derived for it"
        );

        drop(adopted);
        let let_go = initialize(&later, &path, REVISION)
            .bearer_auth(&secret)
            .send()
            .await
            .expect("an answer");
        assert_eq!(let_go.status(), StatusCode::UNAUTHORIZED);
    }
}
