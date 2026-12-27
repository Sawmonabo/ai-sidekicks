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
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use tokio::sync::{Mutex, Notify, watch};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use crate::cdp::{Connection, Result};
use crate::site_data::{Carry, Profile, SignInOrigins};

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
    secondary: bool,
    touched: Instant,
}

impl Running {
    async fn close(mut self) {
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

    /// Starts only the idle listener until the first page needs a process.
    pub(crate) fn new(launch: Launch, pages: Arc<crate::pages::Store>) -> Arc<Self> {
        let browsers = Arc::new(Self {
            appender: OnceLock::new(),
            pages,
            launch,
            active: Mutex::default(),
            changed: Notify::new(),
            download: Mutex::default(),
            failure: std::sync::Mutex::default(),
            reading: std::sync::Mutex::default(),
        });
        let idle = Arc::clone(&browsers);
        tokio::spawn(async move {
            idle.retire().await;
        });
        browsers
    }

    /// Reads the machine default for a new browser operation.
    pub(crate) fn sandboxed(&self) -> bool {
        self.launch.settings.borrow().sandbox_background_browser
    }

    async fn retire(&self) {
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
                ()=self.launch.stop.cancelled()=>{},
                ()=self.changed.notified()=>continue,
                () = async {
                    if let Some(next) = next {
                        tokio::time::sleep_until(next).await;
                    } else {
                        std::future::pending().await
                    }
                } => {}
            }
            let stopping = self.launch.stop.is_cancelled();
            let mut active = self.active.lock().await;
            for secondary in [true, false] {
                for index in 0..2 {
                    let Some(browser) = active[index].as_ref() else {
                        continue;
                    };
                    if browser.secondary != secondary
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
                    let mut browser = active[index].take().expect("active");
                    if secondary
                        && let Some(primary) = &active[1 - index]
                        && let Err(error) = crate::site_data::carry(
                            &browser.connection,
                            &primary.connection,
                            &self.pages,
                            Carry::Sandbox,
                        )
                        .await
                    {
                        tracing::warn!(
                            error = error.as_ref(),
                            "Couldn't return site data to the shared browser"
                        );
                        if !stopping && !browser.connection.closed() {
                            // Keep the original copy for the next idle handoff.
                            browser.touched = Instant::now();
                            active[index] = Some(browser);
                            continue;
                        }
                    }
                    browser.close().await;
                }
            }
            if stopping {
                return;
            }
        }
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
        let running = sidekicks_std::mutex_lock::lock(&self.reading).clone();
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
            .or_else(|| sidekicks_std::mutex_lock::lock(&self.failure).clone());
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

    /// Acquire the shared profile, leaving an unused installation alone for reads.
    pub(crate) async fn primary(&self, create: bool) -> Result<Option<Arc<Connection>>> {
        let mut active = self.active.lock().await;
        self.primary_locked(&mut active, create).await
    }

    /// Return any secondary visits before the desktop takes over the shared profile.
    pub(crate) async fn for_desktop(&self) -> Result<Option<Arc<Connection>>> {
        let mut active = self.active.lock().await;
        let secondary = active
            .iter()
            .flatten()
            .find(|browser| browser.secondary && !browser.connection.closed())
            .map(|browser| Arc::clone(&browser.connection));
        let primary = self
            .primary_locked(&mut active, secondary.is_some())
            .await?;
        if let (Some(source), Some(target)) = (secondary, &primary) {
            crate::site_data::carry(&source, target, &self.pages, Carry::PendingStorage).await?;
        }
        Ok(primary)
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
            .position(|slot| slot.as_ref().is_some_and(|browser| !browser.secondary))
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
        let mut active = self.active.lock().await;
        let shared = self
            .primary_locked(&mut active, true)
            .await?
            .expect("created profile");
        if !self.sandboxed() || active[1].as_ref().is_some_and(|browser| !browser.secondary) {
            return Ok(shared);
        }
        // A newly launched secondary is already initialized from the shared profile.
        let reused = active[1]
            .as_ref()
            .is_some_and(|browser| !browser.connection.closed());
        let target = self.connection_locked(&mut active, true, None).await?;
        if reused {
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
        let mut active = self.active.lock().await;
        let browser = active
            .iter()
            .flatten()
            .find(|browser| Arc::ptr_eq(&browser.connection, source))
            .ok_or(crate::pages::Refusal::NoPage)?;
        if browser.secondary {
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
    pub(crate) async fn each_profile(
        &self,
        clear: impl AsyncFn(Arc<Connection>) -> Result<()>,
    ) -> Result<()> {
        let mut active = self.active.lock().await;
        if let Some(primary) = self.primary_locked(&mut active, false).await? {
            clear(primary).await?;
        }
        for browser in active
            .iter()
            .flatten()
            .filter(|browser| browser.secondary && !browser.connection.closed())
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
    ) -> Result<Arc<Connection>> {
        let mut active = self.active.lock().await;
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
        if let Some(browser) = &mut active[index]
            && !browser.connection.closed()
        {
            browser.touched = Instant::now();
            return Ok(Arc::clone(&browser.connection));
        }
        for slot in active.iter_mut() {
            if let Some(ended) = slot.take_if(|browser| browser.connection.closed()) {
                ended.close().await;
            }
        }
        if sandboxed && current_user_id() == Some(0) {
            return Err(crate::pages::Refusal::CannotStart(
                BrowserChromiumCannotStart::SandboxAsRoot {},
            )
            .into());
        }
        *sidekicks_std::mutex_lock::lock(&self.failure) = None;
        *sidekicks_std::mutex_lock::lock(&self.reading) = None;
        let primary = active[1 - index]
            .as_ref()
            .filter(|browser| !browser.secondary);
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
                                *sidekicks_std::mutex_lock::lock(&self.failure) =
                                    Some(reason.clone());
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
            browser.close().await;
            return Err(error);
        }
        let connection = Arc::clone(&browser.connection);
        active[index] = Some(browser);
        self.changed.notify_one();
        Ok(connection)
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
        if !secondary {
            let exists = tokio::fs::try_exists(&kept).await?;
            if !keep && exists {
                tokio::fs::remove_dir_all(&kept).await?;
            }
            if !keep || !exists {
                self.pages.discard_shared_profile().await?;
            }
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
        *sidekicks_std::mutex_lock::lock(&self.reading) = Some(reading);
        Ok(Running {
            process,
            connection,
            secondary,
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
