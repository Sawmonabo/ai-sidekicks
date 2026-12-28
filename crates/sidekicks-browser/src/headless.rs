//! One pipe child for each sandbox mode, shared across sessions and retired after ten idle
//! minutes. A second mode has its own temporary profile while the first owns the saved one.

mod install;

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use chromiumoxide_cdp::cdp::browser_protocol::browser::GetVersionReturns;
use serde_json::json;
use sidekicks_contracts::browser::{
    BrowserChromiumCannotStart, BrowserChromiumReadResponse, BrowserFetchedChromiumSource,
    BrowserInstalledChromiumSource, FetchedChromiumReading, InstalledChromiumReading,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::{
    LastingCommand, NULL_DEVICE_PATH, PathRules, PipeChildProcess, Spawner, current_user_id,
    find_installed_browser, start_pipe_child,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use tokio::sync::{Mutex, Notify, watch};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use crate::cdp::{Connection, Result};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::site_data::{Carry, Profile, SignInOrigins, VisitSource};

const IDLE: Duration = Duration::from_secs(600);
const LAUNCH: Duration = Duration::from_secs(180);
const CLOSE: Duration = Duration::from_secs(30);

static SWITCHES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut switches: Vec<String> = serde_json::from_str(include_str!(
        "../../sidekicks-daemon/js/dist/playwright/chromiumSwitches.json"
    ))
    .expect("bundled Chromium switches");
    switches.retain(|switch| switch != "--unsafely-disable-devtools-self-xss-warnings");
    for switch in &mut switches {
        if let Some(features) = switch.strip_prefix("--disable-features=") {
            let features = features
                .split(',')
                .filter(|name| *name != "ThirdPartyStoragePartitioning")
                .collect::<Vec<_>>()
                .join(",");
            *switch = format!("--disable-features={features}");
        }
    }
    switches.extend(
        [
            "--enable-unsafe-swiftshader",
            "--headless",
            "--hide-scrollbars",
            "--mute-audio",
            "--blink-settings=primaryHoverType=2,availableHoverTypes=2,\
        primaryPointerType=4,availablePointerTypes=4",
            "--site-per-process",
            "--remote-debugging-pipe",
            "--no-startup-window",
        ]
        .into_iter()
        .map(ToOwned::to_owned),
    );
    switches
});

/// Inputs the daemon owns for launching the background browser.
pub struct Launch {
    /// Browser-owned data under the daemon folder.
    pub folder: PathBuf,
    /// Incoming transfers shared with the desktop host for this daemon lifetime.
    pub staging: crate::saves::Staging,
    /// Headroom reserved for the system, in bytes.
    pub headroom: u64,
    /// The daemon's lasting spawner thread.
    pub spawner: Spawner,
    /// Captured login environment.
    pub environment: sidekicks_platforms::LoginEnvironment,
    /// The current browser settings.
    pub settings: watch::Receiver<MachineSettings>,
    /// Closes both browsers as the daemon stops.
    pub stop: CancellationToken,
}

/// Owns the shared profile and its optional companion in the other sandbox mode.
pub(crate) struct Browsers {
    /// The session log for automatic browser fetch notices.
    pub(crate) appender: OnceLock<Arc<SessionEventAppender>>,
    pages: Arc<crate::pages::Store>,
    launch: Launch,
    active: Mutex<[Option<Running>; 2]>,
    changed: Notify,
    download: Mutex<()>,
    reading: std::sync::Mutex<Option<BrowserChromiumReadResponse>>,
    failure: std::sync::Mutex<Option<BrowserChromiumCannotStart>>,
}

struct Running {
    connection: Arc<Connection>,
    process: PipeChildProcess,
    temporary: Option<tempfile::TempDir>,
    touched: Instant,
}

impl Running {
    fn secondary(&self) -> bool {
        self.connection.profile.secondary().is_some()
    }

    fn stale(&self) -> bool {
        self.connection
            .profile
            .secondary()
            .is_some_and(|copy| lock(copy).stale)
    }

    async fn close(mut self, browsers: &Browsers) {
        let erase = !browsers.launch.stop.is_cancelled()
            && matches!(&self.connection.profile, Profile::Shared)
            && !browsers.launch.settings.borrow().remember_site_data;
        if erase {
            browsers.mark_erase().await;
        }
        let ending = async {
            if let Err(error) = self.connection.call(None, "Browser.close", json!({})).await {
                tracing::debug!(
                    error = error.as_ref(),
                    "The background browser was already closing"
                );
            }
            self.process.wait().await
        };
        match timeout(CLOSE, ending).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(
                error = &error as &dyn std::error::Error,
                "Couldn't wait for Chromium to close"
            ),
            Err(_) => tracing::warn!("Chromium took too long to close"),
        }
        drop(self.process);
        if erase && let Err(error) = browsers.erase_saved_profile().await {
            tracing::warn!(
                error = error.as_ref(),
                "Couldn't erase the saved browser profile"
            );
        }
        if let Some(folder) = self.temporary
            && let Err(error) = tokio::task::spawn_blocking(move || folder.close())
                .await
                .map_err(std::io::Error::other)
                .and_then(std::convert::identity)
        {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "Couldn't remove the temporary browser profile"
            );
        }
    }
}

impl Browsers {
    /// One destination for both browser transports until the daemon stops.
    pub(crate) fn staging(&self) -> &crate::saves::Staging {
        &self.launch.staging
    }

    /// The first page starts the process.
    pub(crate) fn new(launch: Launch, pages: Arc<crate::pages::Store>) -> Arc<Self> {
        Arc::new(Self {
            appender: OnceLock::new(),
            pages,
            launch,
            active: Mutex::default(),
            changed: Notify::new(),
            download: Mutex::default(),
            failure: std::sync::Mutex::default(),
            reading: std::sync::Mutex::default(),
        })
    }

    /// Reads the machine default for a new browser operation.
    pub(crate) fn sandboxed(&self) -> bool {
        self.launch.settings.borrow().sandbox_background_browser
    }

    /// The daemon drains this task before closing the writer and releasing the folder.
    pub(crate) async fn retire<L: PageLink + 'static>(&self, browser: &Browser<L>) -> Result<()> {
        tokio::select! {
            () = self.launch.stop.cancelled() => {}
            () = self.idle(browser) => return Ok(()),
        }
        let erase = !self.launch.settings.borrow().remember_site_data;
        let mut result = Ok(());
        if erase {
            // Record the final preference before a slow close can consume the stop bound.
            self.mark_erase().await;
        } else if let Err(error) = browser.retire_browsers(true).await {
            tracing::warn!(
                error = error.as_ref(),
                "Retrying the final browser profile save"
            );
            // Re-read journals and both inventories while the original source is still live.
            result = browser.retire_browsers(true).await;
        }
        // No new operations are admitted. A canceled drain must drop both process handles.
        let closing = std::mem::take(&mut *self.active.lock().await);
        for browser in closing.into_iter().flatten() {
            browser.close(self).await;
        }
        if erase {
            self.erase_saved_profile().await?;
        }
        result
    }

    async fn idle<L: PageLink + 'static>(&self, browser: &Browser<L>) {
        loop {
            let next = self
                .active
                .lock()
                .await
                .iter()
                .flatten()
                .map(|browser| browser.touched + IDLE)
                .min();
            tokio::select! {
                ()=self.changed.notified()=>continue,
                () = async {
                    if let Some(next) = next {
                        tokio::time::sleep_until(next).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
            if let Err(error) = browser.retire_browsers(false).await {
                tracing::warn!(error = error.as_ref(), "Couldn't settle the idle browser");
                for entry in self.active.lock().await.iter_mut().flatten() {
                    entry.touched = Instant::now();
                }
            }
        }
    }

    /// A failed return leaves the source in place until the next attempt. At shutdown
    /// the drain owns the final close, including any unsaved-state failure.
    pub(crate) async fn retire_profiles(&self, stopping: bool) -> Result<()> {
        let mut active = self.active.lock().await;
        if stopping {
            // A stop cut short during settlement must release both child handles. An
            // ordinary error returns ownership so the drain can retry before closing.
            let mut closing = std::mem::take(&mut *active);
            let result = self.close_ready(&mut closing, true).await;
            *active = closing;
            return result;
        }
        self.close_ready(&mut active, false).await
    }

    async fn close_ready(&self, active: &mut [Option<Running>; 2], stopping: bool) -> Result<()> {
        for secondary in [true, false] {
            for index in 0..2 {
                let Some(browser) = active[index].as_ref() else {
                    continue;
                };
                if browser.secondary() != secondary
                    || (!stopping && browser.touched.elapsed() < IDLE)
                {
                    continue;
                }
                if !stopping && browser.connection.streaming()
                    || !secondary && active[1 - index].is_some()
                {
                    active[index].as_mut().expect("active").touched = Instant::now();
                    continue;
                }
                // Do not take the temporary source out of the directory until a
                // missing primary has restarted and accepted all pending changes.
                if secondary && !browser.stale() {
                    if !browser.connection.closed() {
                        self.settle(active, index).await?;
                    } else if stopping {
                        return Err(
                            "The temporary browser closed before its profile was saved.".into()
                        );
                    }
                }
                if !stopping && let Some(browser) = active[index].take() {
                    browser.close(self).await;
                }
            }
        }
        Ok(())
    }

    /// Joins the current fetch and records which session first needed it.
    pub(crate) async fn fetch(&self, session: Option<SessionId>) -> Result<PathBuf> {
        let _download = self.download.lock().await;
        if let Some(session_id) = session
            && !tokio::fs::try_exists(install::program(&self.launch.folder.join("chromium")))
                .await?
        {
            let appender = self
                .appender
                .get()
                .ok_or("The session log is unavailable.")?;
            let notice = SessionNotice::ChromiumFetching {
                session_id,
                version: NonEmptyText::new(install::VERSION.to_owned()).expect("a version"),
            };
            let draft = SessionEventDraft::of_session(
                session_id,
                &SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice)),
            )?;
            appender
                .append(draft, SessionEventLinkage::default())
                .await?;
        }
        install::fetch(&self.launch.folder.join("chromium")).await
    }

    /// Reports the build most recently running or the kept download.
    pub(crate) async fn reading(&self) -> Result<BrowserChromiumReadResponse> {
        let running = lock(&self.reading).clone();
        if let Some(reading) = running {
            return Ok(reading);
        }
        let program = install::program(&self.launch.folder.join("chromium"));
        let time = tokio::fs::metadata(program)
            .await
            .and_then(|metadata| metadata.modified())
            .ok();
        let version = NonEmptyText::new(install::VERSION.to_owned()).expect("a version");
        let cannot_start = (self.sandboxed() && current_user_id() == Some(0))
            .then_some(BrowserChromiumCannotStart::SandboxAsRoot {})
            .or_else(|| lock(&self.failure).clone());
        let fetching_version = self.download.try_lock().is_err().then(|| version.clone());
        if let Some(time) = time {
            return Ok(BrowserChromiumReadResponse::Fetched(
                FetchedChromiumReading {
                    version,
                    source: BrowserFetchedChromiumSource::Value,
                    fetched_at: WireInstant::from_timestamp(jiff::Timestamp::try_from(time)?)
                        .ok_or("Invalid browser installation time.")?,
                    fetching_version,
                    cannot_start,
                },
            ));
        }
        Err("A background browser has not started yet.".into())
    }

    async fn active(&self) -> Result<tokio::sync::MutexGuard<'_, [Option<Running>; 2]>> {
        let active = self.active.lock().await;
        if self.launch.stop.is_cancelled() {
            return Err(crate::pages::Refusal::NoPage.into());
        }
        Ok(active)
    }

    /// Acquire the shared profile, leaving an unused installation alone for reads.
    pub(crate) async fn primary(&self, create: bool) -> Result<Option<Arc<Connection>>> {
        let mut active = self.active().await?;
        self.primary_locked(&mut active, create).await
    }

    async fn settle(&self, active: &mut [Option<Running>; 2], index: usize) -> Result<()> {
        let source = Arc::clone(&active[index].as_ref().expect("active").connection);
        let primary = self
            .primary_locked(active, true)
            .await?
            .expect("created profile");
        crate::site_data::carry(&source, &primary, &self.pages, Carry::Sandbox).await
    }

    /// Hold the profile directory through the entire copy, including the desktop's reply.
    pub(crate) async fn with_primary<F: Future<Output = Result<()>> + Send>(
        &self,
        create: bool,
        entering: bool,
        transfer: impl FnOnce(Arc<Connection>) -> F + Send,
    ) -> Result<()> {
        let mut active = self.active().await?;
        if entering
            && let Some(index) = active.iter().position(|slot| {
                slot.as_ref().is_some_and(|browser| {
                    browser.secondary() && !browser.stale() && !browser.connection.closed()
                })
            })
        {
            self.settle(&mut active, index).await?;
            if let Some(browser) = &active[index] {
                let profile = &browser.connection.profile;
                self.pages.settled(profile).await?;
                lock(profile.secondary().expect("temporary browser")).stale = true;
            }
        }
        if let Some(primary) = self.primary_locked(&mut active, create).await? {
            transfer(primary).await?;
        }
        Ok(())
    }

    /// The same origin can be redisplayed after a desktop handoff. Do not let a
    /// delayed page notification make a discarded temporary snapshot authoritative.
    pub(crate) async fn visit(
        &self,
        connection: &Arc<Connection>,
        visits: &[crate::site_data::Visit],
    ) -> Result<()> {
        let active = self.active.lock().await;
        let current = active
            .iter()
            .flatten()
            .any(|browser| Arc::ptr_eq(&browser.connection, connection) && !browser.stale());
        let source = if current && !connection.closed() {
            VisitSource::Current(&connection.profile)
        } else {
            VisitSource::Accounting
        };
        self.pages.visit(source, visits).await
    }

    async fn primary_locked(
        &self,
        active: &mut [Option<Running>; 2],
        create: bool,
    ) -> Result<Option<Arc<Connection>>> {
        // Either sandbox mode may have started first. Even after a failed restart,
        // the surviving temporary profile cannot take the shared profile's place.
        let index = active
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|browser| !browser.secondary()))
            .or_else(|| {
                active
                    .iter()
                    .position(Option::is_some)
                    .map(|other| 1 - other)
            })
            .unwrap_or_else(|| usize::from(self.sandboxed()));
        if active[index]
            .as_ref()
            .is_none_or(|browser| browser.connection.closed())
            && !create
            && !tokio::fs::try_exists(self.launch.folder.join("profile")).await?
        {
            return Ok(None);
        }
        self.connection_locked(active, index != 0, None)
            .await
            .map(Some)
    }

    /// Use the shared profile unless the current sandbox requirement excludes it.
    pub(crate) async fn sign_in(&self, site: &str) -> Result<Arc<Connection>> {
        let mut active = self.active().await?;
        let shared = self
            .primary_locked(&mut active, true)
            .await?
            .expect("created profile");
        if !self.sandboxed()
            || active[1]
                .as_ref()
                .is_some_and(|browser| !browser.secondary())
        {
            return Ok(shared);
        }
        // A newly launched secondary is already initialized from the shared profile.
        let reused = active[1]
            .as_ref()
            .is_some_and(|browser| !browser.connection.closed());
        let stale = active[1].as_ref().is_some_and(Running::stale);
        let target = self.connection_locked(&mut active, true, None).await?;
        if reused && !stale {
            crate::site_data::carry(&shared, &target, &self.pages, Carry::BeginSignIn(site))
                .await?;
        }
        Ok(target)
    }

    /// Return the selected site before the settings page reads the shared profile again.
    pub(crate) async fn finish_sign_in(
        &self,
        source: &Arc<Connection>,
        origins: &SignInOrigins,
    ) -> Result<()> {
        let mut active = self.active().await?;
        let browser = active
            .iter()
            .flatten()
            .find(|browser| Arc::ptr_eq(&browser.connection, source))
            .ok_or(crate::pages::Refusal::NoPage)?;
        if browser.stale() {
            return Err(crate::pages::Refusal::NoPage.into());
        }
        if browser.secondary() {
            let shared = self
                .primary_locked(&mut active, true)
                .await?
                .expect("created profile");
            crate::site_data::carry(source, &shared, &self.pages, Carry::FinishSignIn(origins))
                .await?;
        }
        Ok(())
    }

    /// Excludes profile creation and retirement while clearing site data, so
    /// carrying a temporary profile back cannot restore a just-cleared cookie.
    pub(crate) async fn each_profile<F: Future<Output = Result<()>> + Send>(
        &self,
        clear: impl Fn(Arc<Connection>) -> F + Send,
    ) -> Result<()> {
        let mut active = self.active().await?;
        if let Some(primary) = self.primary_locked(&mut active, false).await? {
            clear(primary).await?;
        }
        for browser in active
            .iter()
            .flatten()
            .filter(|browser| browser.secondary() && !browser.connection.closed())
        {
            clear(Arc::clone(&browser.connection)).await?;
        }
        Ok(())
    }

    /// Starts the needed sandbox mode, falling back once to the verified build.
    pub(crate) async fn connection(
        &self,
        sandboxed: bool,
        session: Option<SessionId>,
        lifetime: &CancellationToken,
    ) -> Result<Arc<Connection>> {
        let mut active = self.active().await?;
        // A desktop may have settled the sandbox while this request waited for the directory.
        if lifetime.is_cancelled() {
            return Err(crate::pages::Refusal::NoPage.into());
        }
        if active[usize::from(sandboxed)]
            .as_ref()
            .is_some_and(Running::secondary)
        {
            self.primary_locked(&mut active, true).await?;
        }
        self.connection_locked(&mut active, sandboxed, session)
            .await
    }

    async fn connection_locked(
        &self,
        active: &mut [Option<Running>; 2],
        sandboxed: bool,
        session: Option<SessionId>,
    ) -> Result<Arc<Connection>> {
        let index = usize::from(sandboxed);
        if active[index]
            .as_ref()
            .is_some_and(|browser| browser.stale() && !browser.connection.closed())
        {
            let shared = active[1 - index]
                .as_ref()
                .filter(|browser| !browser.secondary() && !browser.connection.closed())
                .ok_or("The shared browser is unavailable.")?;
            let target = &active[index]
                .as_ref()
                .expect("temporary browser")
                .connection;
            crate::site_data::carry(&shared.connection, target, &self.pages, Carry::Sandbox)
                .await?;
            lock(target.profile.secondary().expect("temporary browser")).stale = false;
        }
        if let Some(browser) = &mut active[index]
            && !browser.connection.closed()
        {
            browser.touched = Instant::now();
            return Ok(Arc::clone(&browser.connection));
        }
        for slot in active.iter_mut() {
            if let Some(ended) = slot.take_if(|browser| browser.connection.closed()) {
                ended.close(self).await;
            }
        }
        if sandboxed && current_user_id() == Some(0) {
            return Err(crate::pages::Refusal::CannotStart(
                BrowserChromiumCannotStart::SandboxAsRoot {},
            )
            .into());
        }
        *lock(&self.failure) = None;
        *lock(&self.reading) = None;
        let primary = active[1 - index]
            .as_ref()
            .filter(|browser| !browser.secondary());
        let installed = tokio::task::spawn_blocking(find_installed_browser).await?;
        let mut launched = None;
        if let Some(program) = installed {
            match self
                .start(program, sandboxed, primary.is_some(), false)
                .await
            {
                Ok(browser) => launched = Some(browser),
                Err(error) => tracing::warn!(
                    error = error.as_ref(),
                    "The installed browser couldn't start, trying Chrome for Testing"
                ),
            }
        }
        let browser = if let Some(browser) = launched {
            browser
        } else {
            let program = self.fetch(session).await?;
            match self
                .start(program.clone(), sandboxed, primary.is_some(), true)
                .await
            {
                Ok(browser) => browser,
                Err(error) => {
                    match self
                        .launch
                        .spawner
                        .run(move || sidekicks_platforms::browser_launch_issue(&program, sandboxed))
                        .await?
                    {
                        Ok(Some(issue)) => {
                            if let Some(reason) = diagnosis(issue) {
                                *lock(&self.failure) = Some(reason.clone());
                                return Err(crate::pages::Refusal::CannotStart(reason).into());
                            }
                        }
                        Ok(None) => {}
                        Err(cause) => tracing::warn!(
                            error = &cause as &dyn std::error::Error,
                            "Couldn't diagnose the browser launch"
                        ),
                    }
                    return Err(error);
                }
            }
        };
        if let Some(shared) = primary
            && let Err(error) = crate::site_data::carry(
                &shared.connection,
                &browser.connection,
                &self.pages,
                Carry::Sandbox,
            )
            .await
        {
            browser.close(self).await;
            return Err(error);
        }
        let connection = Arc::clone(&browser.connection);
        active[index] = Some(browser);
        self.changed.notify_one();
        Ok(connection)
    }

    async fn mark_erase(&self) {
        let folder = &self.launch.folder;
        if let Err(error) = tokio::fs::create_dir_all(folder.join("erase-profile")).await {
            tracing::warn!(%error, "Couldn't record browser profile removal");
        }
    }

    async fn erase_saved_profile(&self) -> Result<()> {
        let kept = self.launch.folder.join("profile");
        let marker = self.launch.folder.join("erase-profile");
        if tokio::fs::try_exists(&kept).await? {
            tokio::fs::create_dir_all(&marker).await?;
            // A canceled recursive delete may still run on the blocking pool. Keep it
            // away from the live path even if another daemon starts immediately.
            tokio::fs::rename(&kept, marker.join("profile")).await?;
        }
        self.pages.discard_shared_profile().await?;
        if tokio::fs::try_exists(&marker).await? {
            tokio::fs::remove_dir_all(marker).await?;
        }
        Ok(())
    }

    async fn start(
        &self,
        program: PathBuf,
        sandboxed: bool,
        secondary: bool,
        fetched: bool,
    ) -> Result<Running> {
        let keep = self.launch.settings.borrow().remember_site_data;
        let folder = self.launch.folder.clone();
        tokio::fs::create_dir_all(&folder).await?;
        let kept = folder.join("profile");
        if !secondary
            && (!keep
                || !tokio::fs::try_exists(&kept).await?
                || tokio::fs::try_exists(folder.join("erase-profile")).await?)
        {
            self.erase_saved_profile().await?;
        }
        let temporary = if keep && !secondary {
            None
        } else {
            let folder = folder.clone();
            Some(tokio::task::spawn_blocking(move || tempfile::tempdir_in(folder)).await??)
        };
        let profile = temporary
            .as_ref()
            .map_or(kept.as_path(), tempfile::TempDir::path);
        let mut arguments = SWITCHES.clone();
        arguments.push(format!("--user-data-dir={}", profile.display()));
        if !sandboxed {
            arguments.push("--no-sandbox".to_owned());
        }
        let environment = self
            .launch
            .environment
            .snapshot()
            .iter()
            .filter(|(name, _)| {
                matches!(
                    PathRules::NATIVE.environment_name_key(name).as_ref(),
                    "HOME"
                        | "USERPROFILE"
                        | "PATH"
                        | "SYSTEMROOT"
                        | "TEMP"
                        | "TMP"
                        | "TMPDIR"
                        | "LANG"
                        | "LC_ALL"
                        | "LOCALAPPDATA"
                        | "APPDATA"
                        | "XDG_RUNTIME_DIR"
                )
            })
            .map(|(key, value)| (key.as_str().into(), value.as_str().into()))
            .collect();
        let launched = async {
            let child = self
                .launch
                .spawner
                .run(move || {
                    let error_output = std::fs::OpenOptions::new()
                        .write(true)
                        .open(NULL_DEVICE_PATH)?;
                    start_pipe_child(LastingCommand {
                        program,
                        working_folder: folder,
                        environment,
                        arguments,
                        error_output,
                    })
                })
                .await??;
            let connection = Connection::pipe(
                child.reader,
                child.writer,
                Profile::background(keep, secondary),
            );
            let answer = connection
                .call(None, "Browser.getVersion", json!({}))
                .await?;
            let version: GetVersionReturns = serde_json::from_value(answer)?;
            let staging = self.launch.staging.folder();
            connection.downloads(self.launch.staging.clone());
            connection
                .call(
                    None,
                    "Browser.setDownloadBehavior",
                    json!({
                        "behavior":"allowAndName","downloadPath":staging,"eventsEnabled":true
                    }),
                )
                .await?;
            Ok::<_, sidekicks_workflow::engine::ports::PortError>((
                child.process,
                connection,
                version.product,
            ))
        };
        let (process, connection, product) = timeout(LAUNCH, launched).await??;
        let version = NonEmptyText::new(product.clone()).ok_or("Chromium returned no version.")?;
        let reading = if fetched {
            self.reading().await?
        } else {
            BrowserChromiumReadResponse::Installed(InstalledChromiumReading {
                version,
                source: if product.contains("Edg") {
                    BrowserInstalledChromiumSource::Edge
                } else {
                    BrowserInstalledChromiumSource::Chrome
                },
                fetched_at: None,
                fetching_version: None,
                cannot_start: None,
            })
        };
        *lock(&self.reading) = Some(reading);
        Ok(Running {
            process,
            connection,
            temporary,
            touched: Instant::now(),
        })
    }
}

fn diagnosis(issue: sidekicks_platforms::BrowserLaunchIssue) -> Option<BrowserChromiumCannotStart> {
    use sidekicks_platforms::BrowserLaunchIssue;
    match issue {
        BrowserLaunchIssue::Sandbox { install_step } => {
            Some(BrowserChromiumCannotStart::SandboxRefused {
                install_step: NonEmptyText::new(install_step)?,
            })
        }
        BrowserLaunchIssue::Libraries {
            distribution,
            missing,
        } => {
            let table: serde_json::Value = serde_json::from_str(include_str!(
                "../../sidekicks-daemon/js/dist/playwright/nativeDeps.json"
            ))
            .expect("bundled system library table");
            let native = &table[&distribution];
            let mut packages = std::collections::BTreeSet::new();
            for library in missing {
                packages.insert(native.get("lib2package").unwrap_or(native)[&library].as_str()?);
            }
            packages.insert("fonts-liberation");
            let packages = packages.into_iter().collect::<Vec<_>>().join(" ");
            Some(BrowserChromiumCannotStart::MissingSystemLibraries {
                install_step: NonEmptyText::new(format!(
                    "sudo apt-get update && sudo apt-get install -y \
                     --no-install-recommends {packages}"
                ))?,
            })
        }
    }
}
