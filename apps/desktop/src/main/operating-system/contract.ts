// What main takes from the operating system it runs on. One module per system supplies it, and
// main's startup picks one, before ready, for everything it builds.

import type {
  AboutPanelOptionsOptions,
  App,
  NativeImage,
  BaseWindow,
  BaseWindowConstructorOptions,
  WebContents,
  MenuItemConstructorOptions,
  RelaunchOptions,
} from "electron";
import type { UpdateDownloadedEvent } from "electron-updater";

import type { AppLinkTarget } from "@ai-sidekicks/contracts/app-link/target";
import type { SupportedPlatform } from "@ai-sidekicks/contracts/platform";
import type { AppFacts } from "#shared/app-facts.js";
import type { ColorScheme } from "#shared/color-scheme.js";
import type { UpdateSelfBlock } from "#shared/preload-api.js";

import type { MachineClockReader } from "../bridge/machine-clock/reader.js";
import type { ClipboardOperatingSystem } from "../bridge/native/clipboard/host.js";
import type { InstalledEditorsFactory } from "../bridge/native/editors/installed.js";
import type { WhileSignedOut } from "#shared/daemon/status-topic.js";
import type { ClientHelperProcess } from "../services/daemon/client/process.js";
import type { StartedService } from "../services/daemon/service/start.js";
import type { OwnerOnlyFileOperatingSystem } from "../services/owner-only-file.js";
import type { InstallLocation } from "../services/resource-file.js";
import type { DaemonOperatingSystem } from "./detached.js";

/**
 * How a test build asked to keep out of the way puts its windows up: `hidden` leaves a window as
 * constructed, never ordered onto a screen, and `inactive` shows it without activating the app;
 * the activation policy is set before the first window, where the system has one, so the app never
 * activates and shows no Dock icon.
 */
export interface UnobtrusiveWindows {
  readonly reveal: "hidden" | "inactive";
  readonly activationPolicy?: "accessory";
}

/** The parts of the application menu and the About panel that differ by system. */
export interface ApplicationMenuParts {
  /** Native View menu shortcuts available only during development. */
  readonly developmentKeys:
    | {
        readonly reload: string;
        readonly forceReload: string;
        readonly toggleDeveloperTools: string;
      }
    | undefined;
  /** What the About panel shows beyond the app's name and version, which every system fills. */
  readonly aboutPanelOptions: (
    version: string,
    location: InstallLocation,
  ) => AboutPanelOptionsOptions;
  /** The menus before File. */
  readonly leadingMenus: readonly MenuItemConstructorOptions[];
  /** File ends with Quit on systems without a separate app menu. */
  readonly fileMenuEnd: readonly MenuItemConstructorOptions[];
  /** The system's Window menu, including its own window close where applicable. */
  readonly windowMenu: MenuItemConstructorOptions;
  /** The menus after Window, given the app's name. */
  readonly trailingMenus: (appName: string) => readonly MenuItemConstructorOptions[];
}

/** Both hosts that require an administrator use the same wake switch. */
export const WAKE_HELPER = {
  disclosure:
    "Turning this on asks once for administrator approval to install a helper that only schedules wakes. Turning it off asks for approval to remove it.",
  missing: "The wake helper is missing. Turn this off and on to install it again.",
} as const;

/** An installed app's service registration, observed on launch and activation. */
export interface LoginAgent {
  readonly whileSignedOut: WhileSignedOut | undefined;
  readonly denied: boolean;
  /** Check whether this connection must restart to transfer registration to the app. */
  recheckTakeover(canStart: () => boolean): Promise<boolean>;
  observe(canStart: () => boolean): Promise<void>;
  start(canStart: () => boolean): Promise<StartedService | undefined>;
  onActive(refresh: () => void): () => void;
}

/** The native relauncher waits for this desktop to exit. */
export type RelaunchInstaller = (options?: RelaunchOptions) => void;

/** Read the package that supplied this desktop's bundled service through the client helper. */
export type ReadInstallerUpdate = () => ReturnType<ClientHelperProcess["readInstallerUpdate"]>;

/** Apply an authenticated restore immediately after the supervisor confirms the service stopped. */
export type PreparedRestore = () => void | Promise<void>;

/** A previous installation, kept privately until the replacement service answers. */
export interface InstallRecovery {
  /** The canonical destination on both sides of a swap. Absent for an unsupported install. */
  destination(): Promise<string | undefined>;
  /** Retain the authenticated installation and bind this attempt to its destination. */
  keepPreviousInstall(
    copyId: string,
    staged: UpdateDownloadedEvent,
  ): Promise<
    { readonly fingerprint: string } & (
      | { readonly verifyNativeDownload: () => Promise<void> }
      | {
          /** Refuse a replacement of a verified file while the receipt was being written. */
          readonly checkFiles: () => void;
          readonly handOff: (relaunch: RelaunchInstaller) => void;
        }
    )
  >;
  /** Reauthenticate the bytes independently of the receipt without changing the installation. */
  prepareRestore(
    copyId: string,
    version: string,
    fingerprint: string,
    relaunch: RelaunchInstaller,
  ): Promise<PreparedRestore>;
  /** Discard only the copy made for this attempt. */
  discardPreviousInstall(copyId: string): Promise<void>;
}

/** The facts and readers of one operating system that main's windows, menus and files take. */
export interface MainOperatingSystem
  extends OwnerOnlyFileOperatingSystem, ClipboardOperatingSystem {
  /** The system in Node's spelling, which the app's facts hand every page. */
  readonly platform: SupportedPlatform;
  readonly hostWords: AppFacts["hostWords"];
  /** How to locate the daemon and isolate its home before opening the profile. */
  readonly daemon: DaemonOperatingSystem;
  /** Check ownership and installation before opening the bundled update feed. */
  readonly updateBlock?: (
    readInstaller: ReadInstallerUpdate | undefined,
  ) => Promise<UpdateSelfBlock | undefined>;
  readonly installRecovery: InstallRecovery;
  /** Register only the installed desktop, never an isolated service or development run. */
  readonly loginAgent?: (
    helper: Pick<ClientHelperProcess, "loginAgent" | "wasStopped">,
    program: string,
    openForPerson: () => boolean,
    startSession: () => Promise<StartedService>,
  ) => LoginAgent;
  /** Open the system's login consent pane. */
  readonly openLoginItems?: () => Promise<void>;
  /** Hand a canonical web address to the browser where Electron cannot report launch failures. */
  readonly openWebAddress?: (href: string) => Promise<void>;
  /** Whether this installation presents a token to the daemon. */
  readonly isTokenPresented: (isPackaged: boolean) => boolean;
  /** Set the app identity before the first window or notification. */
  readonly configureNotifications?: (app: Pick<App, "setAppUserModelId">) => void;
  /** Bind the installed shortcut to the app's notifications once the OS shell is ready. */
  readonly registerNotificationShortcut?: (app: Pick<App, "getPath">) => void;
  /** A native toast whose protocol action survives a quit. */
  readonly toastXml?: (target: AppLinkTarget, title: string, body: string) => string | undefined;
  /** Draw the count where the operating system takes an image instead of a number. */
  readonly taskbarOverlay?: (count: number) => NativeImage | null;
  /** A privacy pane for the microphone, where this system offers one. */
  readonly microphoneSettings?: string;
  /** How this host schedules wake-ups when it requires an administrator-installed helper. */
  readonly wakeHelper?: AppFacts["wakeHelper"];
  /** The native prompt a recording must wait for on systems with app-level microphone consent. */
  readonly requestMicrophone?: () => Promise<boolean>;
  /** Where the machine's region and 12- or 24-hour clock are read. */
  readonly machineClock: MachineClockReader;
  /** Read the host's app colors where Electron sees only a guest desktop. */
  readonly readHostColorScheme?: () => Promise<ColorScheme | undefined>;
  /** Read installed editors on demand so changes to the system's register are visible. */
  readonly installedEditors: InstalledEditorsFactory;
  /** The title bar every window is built with. */
  readonly titleBar: Pick<
    BaseWindowConstructorOptions,
    "titleBarStyle" | "titleBarOverlay" | "autoHideMenuBar"
  >;
  /** Apply the platform's frame scheduling to a user window before it first gains focus. */
  readonly configureWindowRendering?: (window: BaseWindow, contents: WebContents) => void;
  /** Leave shortcuts shared with the shell to the visible console document. */
  readonly configureDocumentShortcuts?: (contents: WebContents) => void;
  /** Whether the app keeps running once the last window a person sees closes. */
  readonly keepsRunningWithNoWindow: boolean;
  readonly usesNativeViewDrag?: boolean;
  /** Frontmost visible native id, null if none are visible. An indeterminate lookup throws. */
  readonly frontmostWindow: (
    candidates: ReadonlySet<number>,
  ) => number | null | Promise<number | null>;
  /** The application menu's and the About panel's parts that differ by system. */
  readonly applicationMenu: ApplicationMenuParts;
  /** Whether the app keeps an icon in the menu bar for its whole life. */
  readonly hasMenuBarIcon: boolean;
  /**
   * How a test build asked to keep out of the way puts its windows up. Set only behind the
   * compile-time test build flag, so a release bundle carries none of it.
   */
  readonly unobtrusiveWindows?: UnobtrusiveWindows;
}

/** A completed swap whose launch and reversal both failed. Preserve the receipt
 * and retry only the launch of the checked replacement. */
export class PendingRelaunch extends Error {
  public readonly prepare: () => Promise<() => void>;

  public constructor(prepare: () => Promise<() => void>, cause: unknown) {
    super("The installation changed but the app could not reopen.", { cause });
    this.prepare = prepare;
  }
}
