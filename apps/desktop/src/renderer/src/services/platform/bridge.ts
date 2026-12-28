// Every host implements the same console boundary. Desktop-only controls are absent in the
// browser. Device capabilities belong to the linked browser, never to the selected machine.
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { MachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type { ClipboardContent, DaemonWire, PreloadApi } from "#shared/preload-api.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import type { MachineBell } from "#renderer/store/attention/bell.js";
import type { WebAccount } from "../web/account.js";
import type { WebMachine } from "../web/channel.js";
import type { WebFiles } from "../web/files.js";
import type { BrowserNotificationSettings } from "../web/notifications/preferences.js";
import type { TransportReconnectSignal } from "../transport/reconnect.js";
import type { ClockLocale } from "./clock-locale.js";
import type { PendingClipboardCopies } from "./clipboard/pending-copies.js";
import type { SessionOwners } from "./session-owners.js";

/** The selected desktop, fixture or browser host. Rendered, never inferred. */
export type PlatformBridgeSource = "live" | "fixture" | "web";

/** Resolve an existing machine connection without changing the console's selection. */
export type LinkedSettingsTarget = (id: MachineId) => PlatformBridge | WebMachine | undefined;

/** The picker is a one-time request, never part of a saved or pasted address. */
export type MachineDestination = AppRoute | { readonly kind: "newSession" };

/** A known notification target already names its computer. A pasted address does not. */
export interface MachineNavigation {
  readonly current: MachineId | undefined;
  select(id: MachineId): void;
  readonly bell: MachineBell;
  readonly sessionOwners: Pick<SessionOwners, "watch" | "snapshot">;
  readonly startWithPicker?: boolean;
  openOn(id: MachineId, route: MachineDestination): void;
  openAddress(route: Extract<AppRoute, { kind: "session" }>, here: () => void): void;
  cancelAddress(): void;
}

/** The local computer and its last signed directory, shared by every desktop view. */
export interface DirectoryReading {
  readonly localId: MachineId | undefined;
  readonly machines: readonly MachineEntry[];
}

/** A window may select an existing connection, never grant itself a new one. */
export interface DesktopMachines extends Pick<MachineNavigation, "bell" | "sessionOwners"> {
  subscribe(changed: () => void): () => void;
  snapshot(): DirectoryReading;
  start(): () => void;
  forMachine(id: MachineId): PlatformBridge | undefined;
  owns(source: MachineConnectionSubscribeRequest): boolean;
  locate(sessionId: string, signal: AbortSignal): Promise<MachineId | undefined>;
}

/** The bridge a window holds: the host's capabilities and the signals every host answers. */
export interface PlatformBridge extends Pick<PreloadApi, "machineSettings" | "keyboardMap"> {
  readonly machines?: MachineNavigation;
  /** The lifetime of this authorized target. No local host uses a remote file path. */
  readonly remote?: { readonly machineId: MachineId; readonly view: AbortSignal };
  readonly desktop?: { readonly local: PlatformBridge; readonly directory: DesktopMachines };
  readonly web?: {
    readonly account: WebAccount;
    readonly machine: WebMachine;
    readonly settingsTarget: LinkedSettingsTarget;
    readonly canPickFolder: boolean;
    guardSwitch(guard: (commit: () => void) => void): () => void;
  };
  readonly files?: WebFiles;
  readonly webNotifications?: BrowserNotificationSettings;
  readonly browser?: PreloadApi["browser"];
  readonly update?: PreloadApi["update"];
  readonly native: HostNative;
  readonly window: Shared<
    PreloadApi["window"],
    | "lastUsedWindowId"
    | "setAppearance"
    | "subscribeAppearance"
    | "bringForward"
    | "subscribeToNavigationRequest"
  >;
  readonly app: Shared<
    PreloadApi["app"],
    Exclude<keyof PreloadApi["app"], "arch" | "reportWindowDiagnostics" | "freeUnusedMemory">
  >;

  /** The daemon's calls and streams, and main's status topic beside them. */
  readonly daemon: Shared<DaemonWire, "call" | "subscribe" | "openShellInput" | "requestStart">;
  /**
   * The app's one transport-reconnect signal, which every window shares. Not a host capability:
   * the renderer derives it from main's `daemon.status` topic and its own opens. Both halves are
   * published because observers report into it from above and below this seam; readings take the
   * subscribe-only `TransportReconnectObservable` view.
   */
  readonly transportReconnect: TransportReconnectSignal;
  /** The locale every clock figure and date is written in, following the machine as it changes. */
  readonly clockLocale: ClockLocale;
  /** The app's late copies still to be written, which a paste in any window waits for. */
  readonly pendingClipboardCopies: PendingClipboardCopies;
  readonly source: PlatformBridgeSource;
}

type Shared<Members, Keys extends keyof Members> = Pick<Members, Keys> &
  Partial<Omit<Members, Keys>>;

type ClipboardPieces = Pick<
  PreloadApi["native"],
  | "takeClipboardSnapshot"
  | "dropClipboardPieces"
  | "sendClipboardPiece"
  | "copyToClipboardUnlessChanged"
  | "addClipboardFormatting"
>;

type HostNative = Shared<
  Omit<PreloadApi["native"], keyof ClipboardPieces>,
  | "openExternal"
  | "getNotificationPermission"
  | "copyToClipboard"
  | "readClipboardText"
  | "listEditors"
> & { saveFile?: WebFiles["saveFile"] } & (
    | ClipboardPieces
    | {
        copyContent(content: ClipboardContent): Promise<void>;
      }
  );
