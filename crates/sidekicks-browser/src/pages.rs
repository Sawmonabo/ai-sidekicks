//! Session tab order and selection are committed together. The latest list is the only frame
//! retained for a subscriber. A live page's debugger is held only in memory.

mod icons;
pub(crate) mod release;
pub mod schema;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use serde_json::json;
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::preview::page::{
    PreviewActiveIndex, PreviewAddress, PreviewAddressRefusedReason, PreviewPage, PreviewPageId,
    PreviewPageListFrame, PreviewPageLoadState, PreviewUnparsedAddress, PreviewZoomFactor,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::web_address::web_address_fault;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::{Port, SafeInt};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::writer::DatabaseWriter;
use tokio::sync::{Mutex as AsyncMutex, OnceCell, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::cdp::{Commands, Page, Result, field};
use crate::site_data::Visit;

/// Mints the identifier shared by a new tab and its debugger.
pub(crate) fn new_id() -> PreviewPageId {
    PreviewPageId::new(mint_uuid_v7().to_string()).expect("a page UUID")
}

/// A refusal the caller can report without including the address entered.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    /// The background browser needs a machine-level change.
    #[error("Preview's browser cannot start on this machine.")]
    CannotStart(sidekicks_contracts::browser::BrowserChromiumCannotStart),
    /// The session has gone away.
    #[error("The session no longer exists.")]
    NoSession,
    /// A download report named a path outside its private staging folder.
    #[error("Invalid browser download path.")]
    FilePath,
    /// The page has gone away.
    #[error("The page is no longer open.")]
    NoPage,
    /// Preview opens web addresses only.
    #[error("Enter an HTTP or HTTPS address.")]
    Address(PreviewAddressRefusedReason),
}

/// A tab attached to one debugger with the host and mode that created it.
pub(crate) struct LivePage {
    /// The page receiving calls.
    pub(crate) page: Page,
    /// Desktop transport for native pages, absent on the pipe.
    pub(crate) owner: Option<u64>,
    /// The background mode chosen when the tab opened.
    pub(crate) sandboxed: bool,
    /// Last use, for idle release.
    pub(crate) touched: Instant,
}

/// A session owns one serialized tab directory and its live page handles.
pub(crate) struct Session {
    retired: CancellationToken,
    /// Listeners and active local routes for the session.
    pub(crate) servers: crate::dev_servers::Servers,
    /// Network routes and offline emulation, shared only within this session.
    pub(crate) network: Arc<crate::tools::network::Settings>,
    /// The session owning these pages.
    pub(crate) id: SessionId,
    /// Newest list committed to the database.
    pub(crate) updates: watch::Sender<PreviewPageListFrame>,
    /// Observe live documents before waiting for the command lock. Only the page
    /// owns its events, so dropping a debugger retires its pending selections.
    pub(crate) documents: Mutex<HashMap<PreviewPageId, Weak<crate::tools::events::Events>>>,
    /// Serializes changes to this session and protects page handles across commands.
    pub(crate) live: AsyncMutex<HashMap<PreviewPageId, LivePage>>,
}

impl Session {
    /// A delayed open cannot revive a session whose purge already holds its files.
    pub(crate) fn check_active(&self) -> Result<()> {
        if self.retired.is_cancelled() {
            return Err(Refusal::NoSession.into());
        }
        Ok(())
    }

    /// Copies the latest view without holding the receiver over an await.
    pub(crate) fn list(&self) -> PreviewPageListFrame {
        self.updates.borrow().clone()
    }
}

#[derive(Default)]
struct CacheEntry {
    retired: CancellationToken,
    session: OnceCell<Arc<Session>>,
}

/// The daemon directory and its live sessions.
pub(crate) struct Store {
    /// Reader for page and site-data records.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Serializes updates to the directory and the origin index.
    pub(crate) writer: Arc<DatabaseWriter>,
    sessions: Mutex<HashMap<SessionId, Arc<CacheEntry>>>,
}

impl Store {
    /// Opens an empty cache over the existing database.
    pub(crate) fn new(pool: Arc<DatabaseReadPool>, writer: Arc<DatabaseWriter>) -> Self {
        Self {
            pool,
            writer,
            sessions: Mutex::default(),
        }
    }

    /// Returns the currently loaded sessions without opening dormant ones.
    pub(crate) fn loaded(&self) -> Vec<Arc<Session>> {
        lock(&self.sessions)
            .values()
            .filter_map(|entry| entry.session.get().cloned())
            .collect()
    }

    /// Retire both an in-progress lookup and any loaded tab directory.
    pub(crate) fn retire(&self, id: SessionId) -> Option<Arc<Session>> {
        let entry = lock(&self.sessions).get(&id).cloned()?;
        entry.retired.cancel();
        entry.session.get().cloned()
    }

    /// Lazily reads a session once and shares each concurrent first read.
    pub(crate) async fn session(&self, id: SessionId) -> Result<Arc<Session>> {
        let entry = {
            let mut sessions = lock(&self.sessions);
            if !sessions.contains_key(&id) {
                sessions.retain(|_, entry| {
                    Arc::strong_count(entry) > 1
                        || entry.session.get().is_some_and(|session| {
                            Arc::strong_count(session) > 1
                                || session.updates.receiver_count() > 0
                                || session.servers.active()
                                || !session.live.try_lock().is_ok_and(|live| live.is_empty())
                        })
                });
            }
            Arc::clone(sessions.entry(id).or_default())
        };
        let session = entry
            .session
            .get_or_try_init(|| self.load(id, entry.retired.clone()))
            .await?;
        session.check_active()?;
        Ok(Arc::clone(session))
    }

    async fn load(&self, id: SessionId, retired: CancellationToken) -> Result<Arc<Session>> {
        let mut frame = self
            .pool
            .read(
                ReadLength::Short,
                move |connection| -> Result<PreviewPageListFrame> {
                    let (exists, stored): (bool, Option<String>) = connection.query_row(
                        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND state<>?2),
                    (SELECT frame FROM preview_pages WHERE session_id=?1)",
                        [
                            id.text().as_str(),
                            <&'static str>::from(
                                sidekicks_contracts::session::methods::SessionState::PurgeRequested,
                            ),
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    if !exists {
                        return Err(Refusal::NoSession.into());
                    }
                    Ok(match stored {
                        Some(frame) => icons::read(&frame)?,
                        None => PreviewPageListFrame {
                            pages: Vec::new(),
                            active_index: active(None),
                        },
                    })
                },
            )
            .await?;
        for page in &mut frame.pages {
            page.released = true;
        }
        Ok(Arc::new(Session {
            retired,
            servers: crate::dev_servers::Servers::default(),
            network: Arc::default(),
            id,
            updates: watch::channel(frame).0,
            documents: Mutex::default(),
            live: AsyncMutex::default(),
        }))
    }

    /// Looks up the session for a page main reported on reconnect.
    pub(crate) async fn owner(&self, page_id: PreviewPageId) -> Result<Option<SessionId>> {
        self.pool.read(ReadLength::Short,move|connection|->Result<_>{
            let id:Option<String>=connection.query_row(
                "SELECT (SELECT session_id FROM preview_pages, json_each(frame,'$.pages') AS page
                 WHERE json_extract(page.value,'$.pageId')=?1 LIMIT 1)",[page_id.as_str()],|row|row.get(0))?;
            Ok(id.as_deref().map(SessionId::new).transpose()?)
        }).await
    }

    /// Publishes only after the directory write succeeds.
    pub(crate) async fn save(
        &self,
        session: &Session,
        mut frame: PreviewPageListFrame,
    ) -> Result<()> {
        session.check_active()?;
        session.servers.retain(&mut frame);
        let written = icons::store(&mut frame)?;
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO preview_pages(session_id,frame) VALUES(@session,@frame)
                ON CONFLICT(session_id) DO UPDATE SET frame=excluded.frame",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@session", session.id.text().as_str()),
                    text_binding("@frame", &written),
                ]),
                expected_row_count: Some(1),
            }])
            .await?;
        session.updates.send_replace(frame);
        Ok(())
    }
}

/// Encodes an unselected tab as the reserved negative index.
pub(crate) fn active(index: Option<usize>) -> PreviewActiveIndex {
    PreviewActiveIndex::new(index.map_or(-1, |index| {
        i64::try_from(index).expect("an index in memory")
    }))
    .expect("a tab index")
}

/// Finds the tab in the same frame the caller will edit.
pub(crate) fn index(frame: &PreviewPageListFrame, id: &PreviewPageId) -> Result<usize> {
    frame
        .pages
        .iter()
        .position(|page| &page.page_id == id)
        .ok_or_else(|| Refusal::NoPage.into())
}

/// Resolves a typed address before enforcing the shared web scheme rule.
pub(crate) fn address(text: &str) -> Result<Url> {
    let text = text.trim();
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        let port = text
            .parse::<u16>()
            .ok()
            .and_then(Port::new)
            .ok_or_else(unparsed)?;
        return Ok(Url::parse(&format!("http://localhost:{}", port.get()))?);
    }
    let host = text.split(['/', '?', '#']).next().unwrap_or_default();
    let bare_port = host
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
    let url = if !host.contains(':') || host.starts_with('[') || bare_port {
        let scheme = if bare_port || matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
            "http"
        } else {
            "https"
        };
        Url::parse(&format!("{scheme}://{text}"))
    } else {
        Url::parse(text)
    }
    .map_err(|_invalid| unparsed())?;
    if url.port() == Some(0) {
        return Err(unparsed().into());
    }
    if let Some(fault) = web_address_fault(&url) {
        return Err(Refusal::Address(PreviewAddressRefusedReason::Fault(fault)).into());
    }
    Ok(url)
}

fn unparsed() -> Refusal {
    Refusal::Address(PreviewAddressRefusedReason::Unparsed(
        PreviewUnparsedAddress::NotAnAddress,
    ))
}

/// Resolves a page path only when it keeps the current web origin.
pub(crate) fn location(current: &PreviewPage, text: &str) -> Result<(Url, Option<Port>)> {
    let base = Url::parse(current.address.as_str())?;
    let text = text.trim();
    let url = if text.starts_with('/') {
        let path = base.join(text).map_err(|_invalid| unparsed())?;
        if text.starts_with("//")
            || path.origin() != base.origin()
            || web_address_fault(&path).is_some()
        {
            return Err(unparsed().into());
        }
        path
    } else {
        address(text)?
    };
    let original = if base.origin() == url.origin() {
        current.dev_server_port
    } else {
        None
    };
    Ok((url, original))
}

/// The address shared by the tab and debugger, refusing invalid or oversized URLs.
pub(crate) fn public_address(mut url: Url) -> Result<PreviewAddress> {
    // Credentials may be part of a typed address. Never keep them in the page directory.
    if url.as_str() == "about:blank" {
        return Ok(PreviewAddress::new(url.into()).expect("a blank page"));
    }
    url.set_password(None)
        .map_err(|()| "Couldn't remove the password from a web address.")?;
    url.set_username("")
        .map_err(|()| "Couldn't remove the username from a web address.")?;
    PreviewAddress::new(url.into()).ok_or_else(|| "The address was too long.".into())
}

/// Initial metadata for a tab whose navigation has started.
pub(crate) fn opening(page_id: PreviewPageId, url: Url) -> Result<PreviewPage> {
    Ok(PreviewPage {
        page_id,
        host: url.host_str().unwrap_or_default().to_owned(),
        address: public_address(url)?,
        dev_server_port: None,
        title: String::new(),
        favicon: None,
        load_state: PreviewPageLoadState::Loading { progress: None },
        back_depth: SafeInt::ZERO,
        forward_depth: SafeInt::ZERO,
        zoom_factor: PreviewZoomFactor::new(1.0).expect("the default zoom"),
        released: false,
    })
}

/// A reload keeps the last known icon while the same page is loading.
pub(crate) fn replace(tab: &mut PreviewPage, mut opening: PreviewPage) {
    opening.zoom_factor = tab.zoom_factor;
    if opening.address == tab.address {
        opening.favicon = tab.favicon.take();
    }
    *tab = opening;
}

impl Page {
    /// Read the browser's current keys, including out-of-process frames. A frame's URL
    /// alone cannot tell whether its data belongs to this origin or a partition.
    pub(crate) async fn origins(&self) -> Result<Vec<Visit>> {
        let mut origins = Vec::new();
        for frame in self.snapshots().pending_frames() {
            let response = self
                .send("Storage.getStorageKeyForFrame", json!({"frameId":frame}))
                .await;
            let reply = match response {
                Ok(reply) => reply,
                Err(error) => {
                    // Opaque frames have no serializable key and a child can disappear mid-read.
                    tracing::debug!(error = error.as_ref(), "No storage key for this frame");
                    continue;
                }
            };
            let key = field(&reply, "storageKey")?;
            let (origin, partition) = if let Some((origin, _)) = key.split_once("/^") {
                (origin, Some(key.to_owned()))
            } else if let Some(origin) = key.strip_suffix('/') {
                (origin, None)
            } else {
                continue;
            };
            if let Some(origin) = SiteOrigin::new(origin.to_owned()) {
                origins.push(Visit {
                    origin,
                    first_party: partition.is_none(),
                    partition,
                });
            }
        }
        Ok(origins)
    }
}

impl Commands<'_> {
    /// Reads Chromium's own entry id and the guest port that served it, if any.
    pub(crate) async fn history(&self, offset: isize) -> Result<(i64, Url, Option<Port>)> {
        let (history, current) = self.navigation_history(None).await?;
        let index = current
            .checked_add_signed(offset)
            .ok_or("No history in this direction.")?;
        let entry = &history["entries"][index];
        let id = entry["id"]
            .as_i64()
            .ok_or("No history in this direction.")?;
        let url = address(field(entry, "url")?)?;
        let port = lock(&self.server_ports).get(&id).copied();
        Ok((id, url, port))
    }

    /// Resolve the tab even when its navigation succeeded but its final history read failed.
    pub(crate) async fn finish_navigation(
        &self,
        page: &mut PreviewPage,
        navigation: Result<()>,
        expected_entry: Option<i64>,
    ) -> Result<()> {
        let result = match navigation {
            Ok(()) => self.refresh(page, expected_entry).await,
            Err(error) => Err(error),
        };
        if result.is_err() {
            page.load_state = PreviewPageLoadState::Failed {};
        }
        result
    }

    /// Read the address, title and history depths once Back or Forward reaches its entry.
    pub(crate) async fn refresh(
        &self,
        page: &mut PreviewPage,
        expected_entry: Option<i64>,
    ) -> Result<()> {
        let (history, current) = self.navigation_history(expected_entry).await?;
        let entries = history["entries"].as_array().ok_or("No page history.")?;
        let entry = entries.get(current).ok_or("No current page.")?;
        let (state, unreachable) = self.events().load_state();
        let url = if let Some(address) = &unreachable {
            address.as_str()
        } else {
            field(entry, "url")?
        };
        if url == "about:blank" {
            page.load_state = state;
            page.released = false;
            return Ok(());
        }
        let url = address(url)?;
        let mut ports = lock(&self.server_ports);
        ports.retain(|id, _| entries.iter().any(|entry| entry["id"] == *id));
        if let Some(port) = page.dev_server_port
            && Url::parse(page.address.as_str())?.origin() == url.origin()
            && let Some(id) = entry["id"].as_i64()
        {
            ports.insert(id, port);
        }
        url.host_str()
            .unwrap_or_default()
            .clone_into(&mut page.host);
        let address = public_address(url)?;
        if page.address != address {
            page.favicon = None;
        }
        page.address = address;
        field(entry, "title")?.clone_into(&mut page.title);
        let blank = entries
            .first()
            .is_some_and(|entry| entry["url"] == "about:blank");
        page.back_depth = SafeInt::from_usize(current.saturating_sub(usize::from(blank)));
        page.forward_depth = SafeInt::from_usize(entries.len() - current - 1);
        page.released = false;
        page.load_state = state;
        Ok(())
    }
}
