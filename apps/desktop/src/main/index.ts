// Electron main-process entrypoint. Refuse remote debugging first in a release build. Select the
// operating system and validate the private home before opening the profile. Register the renderer
// scheme before ready and install its handler before creating any window.
//
// The first instance opens the log, connects diagnostics to the service and prepares the window
// registry with the kept appearance. Listen for a second launch or a
// `sidekicks://` link before ready so the console can handle a link that started the app.

import { homedir } from "node:os";
import path from "node:path";

import {
  app,
  BaseWindow,
  crashReporter,
  nativeImage,
  nativeTheme,
  powerMonitor,
  screen,
  Tray,
  type NativeImage,
} from "electron";

import { BANNER_ARGUMENT } from "@ai-sidekicks/contracts/app-identity";
import { DAEMON_DATA_FOLDER_NAME } from "@ai-sidekicks/contracts/daemon/data";
import { appFactsSwitches } from "#shared/app-facts.js";
import { KEYBOARD_INPUT_RULES } from "#shared/chord.js";
import { fixtureLaunchSwitches, type FixtureLaunch } from "#shared/fixture-launch.js";
import { ConsoleThemeReport } from "./appearance/console-theme-report.js";
import { KeptAppearance } from "./appearance/kept-record.js";
import { APPEARANCE_FILE_NAME, AppearanceRecordFile } from "./appearance/record-file.js";
import { installMicrophonePermission } from "./windows/microphone.js";
import { openExternalUrl } from "./windows/navigation.js";
import { readAppFacts } from "./bridge/app-facts.js";
import { answerFilePathAsk } from "./bridge/daemon.js";
import { FilePathRefs } from "./bridge/file-path/refs.js";
import { createClipboardCopies, installBridgeHandlers } from "./bridge/install-handlers.js";
import { listEditors } from "./bridge/native/editors/installed.js";
import { PASTED_IMAGES_FOLDER_NAME, PastedImages } from "./bridge/native/file-intake.js";
import { checkFixtureLaunchAgainstCatalog, parseFixtureLaunch } from "./fixture-launch.js";
import { installApplicationMenu } from "./menu.js";
import type { ReadInstallerUpdate } from "./operating-system/contract.js";
import { selectMainOperatingSystem } from "./operating-system/selection.js";
import { firstWindowContents } from "./probes/first-window-contents.js";
import { startGcProbe } from "./probes/gc.js";
import { installReadinessBreadcrumbs, runSmokeProbe } from "./probes/smoke.js";
import { AppUpdates } from "./services/update/updater.js";
import {
  readUpdateCommand,
  serveUpdateCommands,
  takeUpdateCommand,
} from "./services/update/command.js";
import { installAppLinkHandler } from "./services/app-link.js";
import { createCrashReporterDependencies, startCrashReporter } from "./services/crash-reporter.js";
import { DaemonLink } from "./services/daemon/link/status.js";
import { PREVIEW_MENU_TRIGGER_SETS } from "@ai-sidekicks/contracts/preview/page-host";
import { PreviewPages } from "./services/preview/pages.js";
import { ClientHelperProcess } from "./services/daemon/client/process.js";
import { startClientHelper } from "./services/daemon/client/start.js";
import { readEraseState, type EraseState } from "./services/daemon/data-folder.js";
import {
  completeDesktopErase,
  finishDesktopErase,
  prepareDesktopProfile,
} from "./services/erase.js";
import { followLogRetention } from "./services/daemon/retention.js";
import { DaemonSupervisor } from "./services/daemon/supervisor.js";
import { installQuitFlush } from "./services/daemon/quit-flush.js";
import { offlineBackups } from "./services/daemon/service/backups.js";
import { resolveServiceProgram } from "./services/daemon/service/program.js";
import { resolveIsolatedService, startServiceDetached } from "./services/daemon/service/start.js";
import {
  createMainDiagnosticLog,
  reportUnwrittenDiagnostics,
  type MainDiagnosticLog,
} from "./services/diagnostic-log.js";
import { keyProfileToInstall } from "./services/install-profile.js";
import { NotificationFeed } from "./services/notifications/feed.js";
import { PresenceHeartbeat } from "./services/presence-heartbeat.js";
import { logRefusedRemoteDebugging, refuseRemoteDebugging } from "./services/remote-debugging.js";
import { describeFailure } from "#shared/failure-message.js";
import { installRendererProtocol, registerRendererScheme } from "./services/renderer/protocol.js";
import {
  currentInstallLocation,
  resolveResourceFile,
  type InstallLocation,
} from "./services/resource-file.js";
import { AppDiagnosticRelay } from "./services/app-diagnostic/relay.js";
import { OpenWindows } from "./windows/registry.js";
import { WINDOW_PLACES_FILE_NAME, WindowPlaceFile } from "./windows/places/file.js";
import { installActivationPolicy, isMenuBarIconShown } from "./windows/reveal.js";

/** Where main records a line while it has no log of its own: the startup is failing then. */
const STDERR_LOG: Pick<MainDiagnosticLog, "write"> = {
  write: (entry) => {
    console.error(`[ai-sidekicks/desktop] ${entry.source}: ${entry.message}`);
  },
};

// The build writes the main bundle to `out/main/` and the renderer to `out/renderer/`.
const RENDERER_ROOT = path.join(import.meta.dirname, "../renderer");

// The app icon at the Dock's size, inset by the system's icon margin, for a development run.
const DOCK_ICON_FILE = "dock-icon.png";

// The macOS menu-bar icon's resting face. The `Template` suffix makes macOS draw it in the menu
// bar's own color, and the image loads with its `@2x` beside it.
const MENU_BAR_IDLE_FACE_FILE = "menu-bar-idleTemplate.png";

// First, so no failure later in this script leaves the switches to be served: Electron starts the
// debugging server once the script ends, whether startup failed or not. A release build serves no
// debugging connection; the development build and the test-tier builds keep it for a debugger and
// Playwright.
const refusedRemoteDebugging =
  !import.meta.env.DEV && !__TEST_TIER_BUILD__ ? refuseRemoteDebugging(app.commandLine) : [];

// Validate a private launch before Electron opens a profile or main reads settings.
const operatingSystem = selectMainOperatingSystem(process.platform);
const isolatedService = resolveIsolatedService(process.env, app.isPackaged, operatingSystem.daemon);

// Runs at module evaluation, before `app.ready`: Electron refuses scheme registration after
// ready, and a scheme that is not `standard` has no origin, so no IndexedDB or `localStorage`,
// which hold the app's UI state.
registerRendererScheme();

// The lock, the crash reports and the logs all live under the profile folder, so it is keyed to
// the install first: a development build and a shipped one never share a lock or a profile.
keyProfileToInstall(app, isolatedService?.home);

// Startup reads and the log's erase check belong to the same home the service starts with.
const SERVICE_HOME = isolatedService?.home ?? homedir();
const DAEMON_DATA_FOLDER = path.join(SERVICE_HOME, DAEMON_DATA_FOLDER_NAME);

const command = readUpdateCommand(operatingSystem);
if (command) takeUpdateCommand(command, ownProfile);
else if (app.requestSingleInstanceLock()) ownProfile();
else app.quit();

function ownProfile(): void {
  let log: Pick<MainDiagnosticLog, "write"> = STDERR_LOG;
  let windows: OpenWindows | undefined;
  let opening: Promise<AppUpdates> | undefined;
  const updates = (readInstaller?: ReadInstallerUpdate): Promise<AppUpdates> => {
    opening ??= app.whenReady().then(() =>
      AppUpdates.open(
        {
          system: operatingSystem,
          log: { write: (entry) => log.write(entry) },
          publish: (state) => windows?.announceUpdate(state),
        },
        readInstaller,
      ),
    );
    return opening;
  };
  serveUpdateCommands(updates, operatingSystem, command, (args, handleUpdate, afterUpdates) => {
    startApplication(args, handleUpdate, afterUpdates, updates, (opened, mainLog) => {
      windows = opened;
      log = mainLog;
    });
  });
}

// Compile-time flag: `true` in `electron-vite build --mode=smoke`, `false` in the default
// build. In a release bundle the smoke branch folds away and Rollup drops the probe modules.
declare const __SMOKE_BUILD__: boolean;

/**
 * The fixture launch this command line asks for, checked, or `undefined` for a normal launch.
 * The `if`/`else` shape lets a release bundle fold to the refusal alone: the catalog check,
 * its dynamic import and the scenarios all go.
 */
async function resolveFixtureLaunch(): Promise<FixtureLaunch | undefined> {
  const launch = parseFixtureLaunch(process.argv.slice(1));
  if (launch === undefined) {
    return undefined;
  }
  if (__FIXTURE_BUILD__) {
    await checkFixtureLaunchAgainstCatalog(launch);
    return launch;
  } else {
    throw new Error(
      "--fixture needs a development or fixtures build, and this build carries no scenarios",
    );
  }
}

function openMainLog():
  | { readonly log: MainDiagnosticLog; readonly eraseState: EraseState }
  | { readonly failure: unknown } {
  try {
    const logDirectory = app.getPath("logs");
    const eraseState = prepareDesktopProfile(DAEMON_DATA_FOLDER, logDirectory);
    return { log: createMainDiagnosticLog(logDirectory, eraseState), eraseState };
  } catch (failure) {
    return { failure };
  }
}

// Whether a stream write failed because its reader has gone.
function isBrokenPipe(error: Error): boolean {
  return "code" in error && error.code === "EPIPE";
}

/** An image from the package's `resources/` folder; throws when it is missing or not an image. */
function readResourceImage(fileName: string, location: InstallLocation): NativeImage {
  const imagePath = resolveResourceFile(fileName, location);
  const image = nativeImage.createFromPath(imagePath);
  if (image.isEmpty()) {
    throw new Error(`the image at ${imagePath} could not be read`);
  }
  return image;
}

/**
 * Start the application once Electron is ready. A failed start is recorded and exits with 1;
 * the record is best-effort and the exit is the contract.
 */
function startApplication(
  launchArguments: readonly string[],
  handleUpdate: (data: unknown) => boolean,
  afterUpdates: (done: () => void) => void,
  openUpdates: (readInstaller: ReadInstallerUpdate) => Promise<AppUpdates>,
  opened: (windows: OpenWindows, log: MainDiagnosticLog) => void,
): void {
  // Main's one log, handed to everything that writes it: two logs over one file could interleave a
  // line. Opened before the crash reporter, which records in it a settings file it could not read; a
  // logs folder that cannot be resolved fails the startup below, and until then stderr stands in.
  const mainLogOpening = openMainLog();

  // Next and ahead of everything else, so a crash anywhere later in startup is kept. It touches no
  // network. The updater uses the same settings read.
  const startup = startCrashReporter(
    createCrashReporterDependencies(
      crashReporter,
      SERVICE_HOME,
      "log" in mainLogOpening ? mainLogOpening.log : STDERR_LOG,
    ),
  );

  logRefusedRemoteDebugging(
    refusedRemoteDebugging,
    "log" in mainLogOpening ? mainLogOpening.log : STDERR_LOG,
  );

  // Main's link to the background service, made now and attached by the supervisor once ready, so
  // an error main has before then waits on it for the service.
  const daemonLink = new DaemonLink();

  // Every error nothing in main or a window handles goes on to the service's diagnostic log, main's
  // own to main's log too, and to standard error for a developer. Listening for an uncaught exception
  // takes the place of Electron's own handling, a dialog over every window, so nothing is shown and
  // main goes on as Electron's handling would after its dialog; a rejection listener likewise
  // silences Node's warning. A standard error whose reader has gone fails every write to it with a
  // broken pipe, raised here as an uncaught exception, so that one is not written to it again.
  const appDiagnosticRelay = new AppDiagnosticRelay({
    link: daemonLink,
    log: "log" in mainLogOpening ? mainLogOpening.log : STDERR_LOG,
    now: () => new Date(),
  });
  process.on("uncaughtException", (error) => {
    if (!isBrokenPipe(error)) {
      console.error("[ai-sidekicks/desktop] uncaught exception:", error);
    }
    appDiagnosticRelay.reportFromMain(error, "uncaughtError");
  });
  process.on("unhandledRejection", (reason) => {
    console.error("[ai-sidekicks/desktop] unhandled rejection:", reason);
    appDiagnosticRelay.reportFromMain(reason, "unhandledRejection");
  });

  if ("log" in mainLogOpening) mainLogOpening.log.dropPastKeeping();
  let isBannerOnly = launchArguments.includes(BANNER_ARGUMENT);
  let startConsole: ((promoted: boolean) => void) | undefined;
  const openConsole = (): void => {
    const promoted = isBannerOnly;
    isBannerOnly = false;
    const start = startConsole;
    startConsole = undefined;
    start?.(promoted);
  };
  // Apply the kept scheme before anything paints and listen for links before ready so a second
  // launch or a link arriving during startup is held until the console document reads it.
  // The executor runs now and shares the startup failure handler with ready.
  const windowsReading = new Promise<{
    readonly log: MainDiagnosticLog;
    readonly eraseState: EraseState;
    readonly appearance: KeptAppearance;
    readonly openWindows: OpenWindows;
  }>((resolve) => {
    if ("failure" in mainLogOpening) {
      throw mainLogOpening.failure;
    }
    const { log, eraseState } = mainLogOpening;
    operatingSystem.configureNotifications?.(app);
    const { readHostColorScheme } = operatingSystem;
    const appearance = new KeptAppearance({
      file: new AppearanceRecordFile({
        filePath: path.join(app.getPath("userData"), APPEARANCE_FILE_NAME),
        log,
        operatingSystem,
        now: () => new Date(),
      }),
      nativeTheme,
      ...(readHostColorScheme && { host: { read: readHostColorScheme, log } }),
    });
    const openWindows = new OpenWindows({
      placeFile: new WindowPlaceFile(
        path.join(app.getPath("userData"), WINDOW_PLACES_FILE_NAME),
        log,
        operatingSystem,
      ),
      screen,
      appearance,
      log,
      appDiagnosticRelay,
      operatingSystem,
    });
    // macOS hands the link that launched the app to `open-url` before ready; a second launch can
    // arrive while the app starts.
    opened(openWindows, log);
    installAppLinkHandler({
      app,
      windows: openWindows,
      log,
      openConsole,
      launchArguments,
      handleUpdate,
    });
    resolve({ log, eraseState, appearance, openWindows });
  });
  Promise.all([windowsReading, app.whenReady()])
    .then(async ([{ log, eraseState, appearance, openWindows }]) => {
      const installLocation = currentInstallLocation();
      // First, so a launch this build cannot play stops before anything is installed.
      const fixtureLaunch = await resolveFixtureLaunch();
      if (operatingSystem.readHostColorScheme) {
        powerMonitor.on("resume", () => appearance.refreshSystemScheme());
      }

      // One table of the file tokens handed to the pages: the native members mint them and the
      // daemon relay swaps them for paths.
      const filePathRefs = new FilePathRefs();
      // The pictures pasted into the composer: the native member writes them, and the daemon
      // relay removes each once the service has copied it.
      const pastedImages = new PastedImages({
        folder: path.join(app.getPath("userData"), PASTED_IMAGES_FOLDER_NAME),
        filePathRefs,
        log,
      });
      if (typeof eraseState === "object") {
        await completeDesktopErase(DAEMON_DATA_FOLDER, eraseState, log, pastedImages);
      }

      // Test builds only, and only when the harness asked: the system's activation policy for an
      // app that never activates must be in place before the first reveal could activate it.
      installActivationPolicy(app, operatingSystem);
      // Before any window, which could otherwise load against an unhandled scheme. The stamp is
      // read at each serve: the record as it stands, the scheme the platform draws in, and whether
      // this load is a safe start.
      installRendererProtocol(
        RENDERER_ROOT,
        {
          get record() {
            return appearance.record;
          },
          get platformScheme() {
            return appearance.resolvedScheme;
          },
          get isSafeStart() {
            return openWindows.isSafeStart;
          },
        },
        log,
      );
      let quitPending: (() => boolean) | undefined;
      installApplicationMenu(
        appearance,
        log,
        {
          runDevelopmentAction: openWindows.runDevelopmentAction.bind(openWindows),
          requestWindowAction: (action) => {
            // New window promotes a banner-only launch just like opening a link.
            if (action === "new" && !quitPending?.()) openConsole();
            openWindows.requestWindowAction(action);
          },
        },
        installLocation,
        operatingSystem,
      );
      // A development run is the stock Electron app, whose bundle shows Electron's icon in the
      // Dock; an installed app's bundle carries its own. Electron has a `dock` only on macOS,
      // and the image is read only there.
      if (!app.isPackaged) {
        app.dock?.setIcon(readResourceImage(DOCK_ICON_FILE, installLocation));
      }
      // On macOS the menu-bar icon stays when the last window closes, and a click on it brings
      // the window used last back.
      if (isMenuBarIconShown(operatingSystem)) {
        openWindows.installMenuBarIcon(
          new Tray(readResourceImage(MENU_BAR_IDLE_FACE_FILE, installLocation)),
        );
      }
      // Before the supervisor starts, so the first link that comes up is told the console theme.
      new ConsoleThemeReport({ link: daemonLink, appearance, log }).start();
      // Before the supervisor starts too, so the first link that comes up is sent the presence.
      const presence = new PresenceHeartbeat({
        app,
        powerMonitor,
        isAnyWindowFocused: () => BaseWindow.getFocusedWindow() !== null,
        daemonLink,
        logWarning: (message) => {
          log.write({ level: "warning", source: "main/presence-heartbeat", message });
        },
      });
      const clipboardCopies = createClipboardCopies(operatingSystem);
      const previewPages = new PreviewPages({
        menuTriggers: PREVIEW_MENU_TRIGGER_SETS[operatingSystem.platform],
        links: {
          copy: (text, sender) => clipboardCopies.copyToClipboard({ content: { text } }, sender),
          open: (address) => openExternalUrl(address, operatingSystem),
        },
        keyboard: KEYBOARD_INPUT_RULES[operatingSystem.platform],
        link: daemonLink,
        windows: openWindows,
        onFailure: (message) => {
          log.write({ level: "warning", source: "main/preview", message });
        },
      });
      // The one connection to the service, held in its own utility process for main and every
      // window; the supervisor forks it again after it exits.
      const helperProcess = new ClientHelperProcess({
        start: () => startClientHelper(isolatedService),
        isPackaged: installLocation.isPackaged,
        presentsToken: operatingSystem.isTokenPresented(installLocation.isPackaged),
        answerPageRequest: async (request) => {
          if (request.method === "machine.editor.list")
            return { editors: await listEditors(operatingSystem.installedEditors) };
          return previewPages.answer(request);
        },
        answerFilePathAsk: (window, ask) =>
          answerFilePathAsk({ filePathRefs, pastedImages }, window, ask),
        logWarning: (message) => {
          log.write({ level: "warning", source: "main/client-helper", message });
        },
      });
      const serviceProgram = resolveServiceProgram(installLocation, operatingSystem.daemon);
      const loginAgent =
        installLocation.isPackaged && isolatedService === undefined
          ? operatingSystem.loginAgent?.(
              helperProcess,
              serviceProgram.command,
              () => !isBannerOnly,
              () => startServiceDetached(serviceProgram, undefined),
            )
          : undefined;
      const supervisor = new DaemonSupervisor({
        loginAgent,
        backups: offlineBackups(serviceProgram, isolatedService),
        link: daemonLink,
        helper: helperProcess,
        prepareErase: async () => {
          await log.drain();
          if (readEraseState(DAEMON_DATA_FOLDER) !== "present") {
            throw new Error("Reopen the app to finish clearing the previous data first.");
          }
        },
        finishErase: (result, exit) => finishDesktopErase(result, exit, DAEMON_DATA_FOLDER),
        startService: isolatedService?.isExternallyManaged
          ? undefined
          : async (canStart) => {
              if (loginAgent) return loginAgent.start(canStart);
              const scheduled = await helperProcess.startScheduledService(serviceProgram.command);
              if (scheduled || (await helperProcess.wasStopped()) || !canStart()) return undefined;
              return startServiceDetached(serviceProgram, isolatedService);
            },
        log,
      });
      if (app.isPackaged) {
        try {
          operatingSystem.registerNotificationShortcut?.(app);
        } catch (failure) {
          log.write({
            level: "warning",
            source: "main/notifications",
            message: `Could not register the notification shortcut: ${describeFailure(failure)}`,
          });
        }
      }
      const updates = await openUpdates(() =>
        helperProcess.readInstallerUpdate(serviceProgram.command),
      );
      let automatic = startup.updatesAutomatic;
      if (!isBannerOnly) updates.setAutomatic(automatic);
      const notifications = new NotificationFeed({
        setPreferences: (enabled, rememberSiteData) => {
          previewPages.setRememberSiteData(rememberSiteData);
          automatic = enabled;
          if (!isBannerOnly) updates.setAutomatic(enabled);
        },
        link: daemonLink,
        operatingSystem,
        isAppVisible: () => presence.isAppVisible(),
        withdraw: (momentId, groupId) => helperProcess.withdrawBanner(momentId, groupId),
        open: (target) => {
          openConsole();
          openWindows.requestNavigation(target);
        },
        setCount: (count) => {
          if (operatingSystem.taskbarOverlay === undefined) {
            app.setBadgeCount(count);
          } else {
            openWindows.setOverlayIcon(
              operatingSystem.taskbarOverlay(count),
              count === 0 ? "" : `${String(count)} waiting on you`,
            );
          }
        },
        logWarning: (message) => {
          log.write({ level: "warning", source: "main/notifications", message });
        },
        onSettled: () =>
          afterUpdates(() => {
            if (isBannerOnly) {
              // A launch during quit must get its own lock. There is no window to drive a quit.
              isBannerOnly = false;
              app.releaseSingleInstanceLock();
              app.quit();
            }
          }),
      });
      helperProcess.linkedAttention = (update) => notifications.linked(update);
      installBridgeHandlers({
        updates,
        clipboardCopies,
        notificationPermission: () => notifications.readPermission(),
        browser: previewPages,
        userData: app.getPath("userData"),
        filePathRefs,
        pastedImages,
        supervisor,
        helperProcess,
        daemonLink,
        log,
        appDiagnosticRelay,
        windowContext: { appearance, openWindows },
        operatingSystem,
      });

      // Read after ready because the locales are unknown before it. A fact out of range stops the
      // launch here rather than reaching a page as an unchecked value.
      const appSwitches = appFactsSwitches(readAppFacts(operatingSystem));
      // Heard from here on, so a region or clock changed while the app runs redraws every figure.
      operatingSystem.machineClock.watch?.((clock) => {
        openWindows.announceMachineClock(clock);
      }, log);

      // The probes in `./probes/` are gated twice: the compile-time `__SMOKE_BUILD__` (a release
      // bundle references nothing there, so Rollup drops the modules) and a per-run env var, so
      // even a smoke bundle never auto-runs one. A release binary must not embed a path such as
      // `executeJavaScript` against the renderer, which is untrusted.
      const smokeProbeRequested = __SMOKE_BUILD__ && process.env["SIDEKICKS_SMOKE_PROBE"] === "1";

      // A daemon launch reads and settles the same feed without a renderer. A second, ordinary
      // launch or a click can arrive before or after ready and opens the console exactly once.
      startConsole = (promoted) => {
        if (promoted && fixtureLaunch === undefined) supervisor.refreshLogin();
        updates.setAutomatic(automatic);
        // Sampled before the hidden window, which starts the load being timed.
        const probeStartedAt = Date.now();

        // `did-finish-load` is registered in `beforeLoad` because the load starts inside the
        // factory; a listener attached afterward would depend on Electron's event timing.
        installMicrophonePermission(openWindows, operatingSystem);
        openWindows.openHiddenWindow({
          // The app's facts and any fixture launch reach the console document as renderer switches,
          // which the preload reads once, before the page's first render.
          additionalArguments:
            fixtureLaunch === undefined
              ? appSwitches
              : [...appSwitches, ...fixtureLaunchSwitches(fixtureLaunch)],
          beforeLoad: ({ view }) => {
            if (smokeProbeRequested) {
              // Registered ahead of the load so a boot that never reaches `did-finish-load`
              // still shows where it stopped.
              const traceReadiness = installReadinessBreadcrumbs(view.webContents, probeStartedAt);
              const drawnContents = firstWindowContents(app);
              view.webContents.once("did-finish-load", () => {
                traceReadiness("did-finish-load");
                const windowMs = Date.now() - probeStartedAt;
                void runSmokeProbe(view.webContents, drawnContents, windowMs);
              });
            }
          },
        });
      };
      // A fixture launch uses the fixture bridge. A live launch connects to the service and
      // starts it when main manages its lifecycle. At quit, main waits for a bounded flush and
      // leaves the service, runs and shells running.
      if (fixtureLaunch === undefined) {
        const stopRetention = followLogRetention(daemonLink, log);
        let installerCleanup: Promise<void> | undefined;
        const saveWindows = (signal: AbortSignal, forUpdate = true): Promise<() => void> =>
          openWindows.prepareClose(signal, forUpdate, helperProcess.flushWaitMs || 5_000, () =>
            previewPages.carry(),
          );
        const stopFollowing = (): void => {
          helperProcess.linkedAttention = undefined;
          notifications.dispose();
          stopRetention();
        };
        updates.attach({
          supervisor,
          link: daemonLink,
          saveWindows,
          beforeQuit: () => {
            // The updater calls quit immediately after acceptance. Start here and let
            // before-quit wait for this same work without preparing the windows twice.
            installerCleanup = previewPages.close().catch((failure: unknown) => {
              log.write({
                level: "error",
                source: "main/preview",
                message: describeFailure(failure),
              });
            });
            stopFollowing();
            openWindows.prepareForQuit();
            void supervisor.dispose();
          },
        });
        supervisor.start();
        quitPending = installQuitFlush(
          app,
          async () => {
            if (installerCleanup) return installerCleanup;
            stopFollowing();
            await supervisor.flushAtQuit();
          },
          {
            prepare: async () => {
              if (installerCleanup) return;
              updates.cancelRestart();
              const release = await saveWindows(new AbortController().signal, false);
              try {
                await previewPages.close();
              } catch (error) {
                release();
                throw error;
              }
            },
            flushWaitMs: () => helperProcess.flushWaitMs || 5_000,
            log,
            reportUnwrittenLog: (message) => {
              console.error(message);
            },
          },
        );
      }

      // A held quit must leave the renderer alive until the flush answers.
      openWindows.installLifecycle(
        app,
        import.meta.env.DEV
          ? () => {
              if (quitPending?.()) return 0;
              // Fixtures and offline starts have no client deadline. Bound their renderer wait too.
              return helperProcess.flushWaitMs || 5_000;
            }
          : undefined,
        quitPending,
      );
      if (!isBannerOnly || fixtureLaunch !== undefined) openConsole();

      // The GC probe registers its own listener and defers itself, so nothing scheduled here
      // closes over the window it measures.
      if (!smokeProbeRequested && __SMOKE_BUILD__ && process.env["SIDEKICKS_GC_PROBE"] === "1") {
        startGcProbe(app);
      }
    })
    .catch(async (startupFailure: unknown) => {
      // Two records for two readers: stderr for a developer watching, the JSONL log for a
      // launch nobody watched. The log is drained before the exit because a queued append does
      // not survive `app.exit`; the log never throws at this handler, so an unwritten one is
      // reported to stderr.
      console.error("[ai-sidekicks/desktop] startup failed:", startupFailure);
      try {
        if ("failure" in mainLogOpening) return;
        const startupLog = mainLogOpening.log;
        startupLog.write({
          level: "error",
          source: "main/index",
          message: `startup failed: ${describeFailure(startupFailure)}`,
        });
        await reportUnwrittenDiagnostics(startupLog, (message) => {
          console.error(message);
        });
      } catch (loggingFailure) {
        // The conditions that break a startup (a read-only home, a full disk) also break
        // its log, and `app.getPath` throws when a path cannot be resolved.
        console.error(
          "[ai-sidekicks/desktop] the startup log could not be written:",
          loggingFailure,
        );
      } finally {
        // The exit is the contract and the record is best-effort, so it runs whatever the record
        // did: a rejection escaping this handler would only be reported, and main would go on
        // running with no window.
        app.exit(1);
      }
    });
}
