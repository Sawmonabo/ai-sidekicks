// What the Electron preload exposes on `window.desktopBridge`.
//
// Every namespace and `app` member is `readonly`, so a compromised renderer cannot reassign
// `bridge.daemon`. No auth material (daemon session token, PASETO tokens, DPoP key) appears here:
// `preload-api.test-d.ts` fails the typecheck when a property name the page can reach, daemon
// results and delivered values included, matches /token|dpop|secret/i and is not a credential-free
// name or the webhook token shown to the person once, allowed only on the reply that sends it.
// Paths reach the renderer only as opaque `FilePathRef` values, which main mints and dereferences.
// Raw `ipcRenderer`, `require`, `process` and Node built-ins never appear.
//
// The daemon's calls and subscriptions ride a port the preload hands the page, straight to the
// client helper, and are typed by the generated method tables `daemon/method-bindings.ts` binds; a
// pane's typing into a shell rides the same port to the helper's queue for that shell.
// Every other shape is declared here or beside this file in `src/shared/`, with no dependency on
// the `electron` package.
//
// `PreloadApi` carries the members main answers and the members the renderer already calls.
// `createStubBridge` is the same object with every round-trip member throwing
// `NotImplementedError`, the shape the live bridge is checked against.
// Each call joins `PreloadApi` with its main handler.

import type { AccountSignInAttemptId } from "@ai-sidekicks/contracts/account/sign-in";
import type { ArtifactExportRequest } from "@ai-sidekicks/contracts/artifacts/operations";
import type { AppLinkTarget } from "@ai-sidekicks/contracts/app-link/target";
import type {
  BackupListEntry,
  DaemonBackupRestoredPayload,
  OfflineBackupListing,
} from "@ai-sidekicks/contracts/daemon/backup";
import type {
  DaemonDataEraseResponse,
  DaemonDataExportStartResponse,
} from "@ai-sidekicks/contracts/daemon/data";
import type {
  MachineSettings,
  MachineSettingsChange,
  MachineSettingsReading,
  SettingsFileRepair,
} from "@ai-sidekicks/contracts/machine/settings";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import type { Place } from "@ai-sidekicks/contracts/place";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";

import type { AppFacts, MachineClock } from "./app-facts.js";
import type { AppearanceChoice, AppearanceGrounds, PaintedAppearance } from "./appearance.js";
import type { DaemonSubscriptionEnd } from "./daemon/forwarding.js";
import type {
  DaemonParams,
  DaemonResult,
  DaemonStreamEmission,
  DaemonStreamMethod,
  DaemonStreamRequest,
  RegisteredDaemonMethod,
} from "./daemon/method-bindings.js";
import type {
  DaemonStatusRequest,
  DaemonStatusTopic,
  MainProcessState,
} from "./daemon/status-topic.js";
import type { WindowDiagnosticReport } from "./app-diagnostic/report.js";
import type {
  BrowserPlacementBridge,
  PreviewChord,
  PreviewConditions,
  PreviewPlacement,
} from "./preview.js";
import type { WindowDefaultSizes, WindowSize } from "./window/size.js";

/** Handle returned by every subscription. Idempotent: a second call does nothing. */
export type Unsubscribe = () => void;

/** A session or workflow page to bring forward for a link, command or notification. */
export type NavigationRequest = AppLinkTarget;

/** A web link, a hosted sign-in resolved by main or a named system pane. */
export type ExternalTarget =
  | string
  | { readonly settings: "loginItems" }
  | { readonly accountSignInAttemptId: AccountSignInAttemptId };

/** These actions require a reply before main can release the renderer. */
export type WindowSaveAction = "flush" | "flushForReload";

/** Acts directed to the shared console by a menu, a pane close or an app quit. */
export type WindowAction = "new" | "close" | WindowSaveAction | { readonly returnPane: string };

/** Opaque reference to a file path; the renderer never sees the raw path, main dereferences it. */
export type FilePathRef = string & { readonly __brand: "FilePathRef" };

/** A save chooser for a workflow definition or the exact stored artifact shown. */
export interface SaveDialogOptions {
  readonly suggestedName: string;
  readonly artifact?: Pick<ArtifactExportRequest, "sessionId" | "artifactId">;
}

/** The export destination the person approved, or `null` on cancel. */
export type SaveDialogResult = { readonly ref: FilePathRef } | null;

/**
 * What an open dialog answers for each purpose, which also decides what a person can pick:
 * `attachFiles` several files for the composer, `importFile` one file, `pickFolder` one folder.
 */
export interface OpenDialogResults {
  readonly attachFiles: OpenDialogResult;
  readonly importFile: OpenDialogResult;
  /** The picked folder, or `null` when the person canceled. */
  readonly pickFolder: PickedFolder | null;
}

/** What an open dialog is for. */
export type OpenDialogPurpose = keyof OpenDialogResults;

/** What the renderer asks an open dialog for. */
export interface OpenDialogOptions<Purpose extends OpenDialogPurpose = OpenDialogPurpose> {
  readonly purpose: Purpose;
}

/**
 * One file a person picked: its token, and the name and size a chip draws before it is read. The
 * name is the file's own name, never a folder.
 */
export interface PickedFile {
  readonly ref: FilePathRef;
  readonly name: string;
  readonly sizeBytes: number;
}

/** One folder a person picked: its token, and the folder's own name for the form to draw. */
export interface PickedFolder {
  readonly ref: FilePathRef;
  readonly name: string;
}

/** The files a person picked, empty when they canceled. */
export interface OpenDialogResult {
  readonly refs: readonly PickedFile[];
}

/**
 * Whether this machine will show an OS notification for this application.
 *
 * `not-determined` is the state before the person has been asked; it must not fold onto
 * `denied`, which says the notification center is the only place a notification will show.
 * `unsupported` is a platform main cannot read the permission on.
 */
export interface NotificationPermission {
  readonly state: "granted" | "denied" | "not-determined" | "unsupported";
}

/**
 * One editor the app looks for. `installed` is whether this machine has it, found through the
 * operating system's register of installed apps; one that is not can be shown, not chosen.
 */
export interface EditorEntry {
  readonly id: string;
  readonly label: string;
  readonly installed: boolean;
}

/**
 * What a copy of text puts on the clipboard: the plain text, and a formatted flavor beside it that
 * a paste target which reads formatting takes instead.
 */
export interface TextClipboardContent {
  readonly text: string;
  readonly html?: string;
}

/**
 * A picture a copy puts on the clipboard, as PNG bytes. Its bytes reach main as `png` pieces, a
 * piece a message, so no one message carries the whole picture.
 */
export interface PictureClipboardContent {
  readonly png: Uint8Array<ArrayBuffer>;
}

/**
 * What one copy puts on the clipboard: text with its formatted flavor, or a picture alone. A
 * picture carries no text flavor, so a paste target that reads both never prefers text.
 */
export type ClipboardContent = TextClipboardContent | PictureClipboardContent;

/**
 * One piece of a late copy, sent to main ahead of the write that names the copy, so no one message
 * carries a long text or a whole picture: a piece of its text or of its formatted flavor, or of a
 * picture's PNG bytes. `index` counts the flavor's pieces from 0. The page reserves the copy
 * with its snapshot before sending pieces, even when work on their content finishes later.
 * `clipboard` names the selection clipboard; absent, the system one. Main holds one copy per
 * clipboard.
 */
export type ClipboardPiece =
  | {
      readonly copyId: string;
      readonly clipboard?: "selection" | undefined;
      readonly flavor: "text" | "html";
      readonly index: number;
      readonly piece: string;
    }
  | {
      readonly copyId: string;
      readonly clipboard?: "selection" | undefined;
      readonly flavor: "png";
      readonly index: number;
      readonly piece: Uint8Array<ArrayBuffer>;
    };

/**
 * What a clipboard held when a copy was asked for, as a digest main reads: the copy's content,
 * coming later, is written only while the clipboard still holds it.
 */
export interface ClipboardSnapshot {
  /** The selection clipboard, or the system one when absent. */
  readonly clipboard?: "selection";
  readonly digest: string;
}

/**
 * Why this install cannot update itself. A local build has no updater or installation command.
 */
export type UpdateSelfBlock =
  | { readonly kind: "noUpdater" }
  | { readonly kind: "packageManager"; readonly command: string }
  | { readonly kind: "outsideApplications" };

/**
 * The step of the update path the updater failed on: the check, the download, the signature
 * check, or the restart into the downloaded update.
 */
export type UpdateFailedStep = "check" | "download" | "verify" | "restart";

/**
 * Auto-update state surfaced to the renderer: one arm, and the members every arm may carry.
 *
 * `idle` carries the instant of the last completed check so the settings read-out can say when
 * its answer was established; a build that has never completed a check has none. `available`
 * is an update found and not downloaded, with its version and release instant as the update
 * feed states them. `verifying` is the updater checking the downloaded update's signature.
 * `ready` names the version it installs on restart. `error` names the step that failed and the
 * updater's own message, which goes to the diagnostic log and never to the screen.
 */
export type UpdateState = (
  | { readonly status: "unavailable"; readonly cannotUpdateItself: UpdateSelfBlock }
  | { readonly status: "idle"; readonly lastCheckedAt?: string }
  | { readonly status: "checking" }
  | { readonly status: "available"; readonly version: string; readonly releasedAt: string }
  | { readonly status: "downloading"; readonly percent: number }
  | { readonly status: "verifying" }
  | { readonly status: "ready"; readonly version: string }
  | { readonly status: "error"; readonly step: UpdateFailedStep; readonly message: string }
) & {
  /** The version the updater found, on an arm that names one. */
  readonly version?: string;
  /** That version's notes, in plain sentences, drawn under `What changed`. */
  readonly notes?: string;
  /** An update a previous run staged and never applied, read at launch from the updater's cache. */
  readonly staged?: { readonly version: string };
};

/** The step a background-service update is on. */
export type ServiceUpdateStep = "checking" | "downloading" | "verifying" | "waiting" | "restarting";

/**
 * The running work a service update waits for: the sessions and workflow runs by title, and
 * the provider sessions typed in a terminal inside the service as a count.
 */
export interface ServiceUpdateWaitingOn {
  readonly sessions: readonly { readonly sessionId: SessionId; readonly title: string }[];
  readonly workflowRuns: readonly {
    readonly workflowRunId: WorkflowRunId;
    readonly title: string;
  }[];
  readonly terminalProviderSessionCount: number;
}

/** How a service update ended. */
export type ServiceUpdateOutcome =
  | { readonly kind: "landed"; readonly fromVersion: string; readonly toVersion: string }
  | {
      readonly kind: "rolledBack";
      readonly fromVersion: string;
      readonly toVersion: string;
      readonly reason: string;
    }
  | { readonly kind: "alreadyNewest" };

/**
 * One delivery of a service update's progress, the first being the current state.
 * `cancelable` turns false once main has asked the old service to stop.
 *
 * @consumedBy the background service update on Settings › Runtime
 */
export interface ServiceUpdateProgress {
  readonly step: ServiceUpdateStep;
  /** While downloading, the bytes received against the release's size, from 0 to 100. */
  readonly percent: number | undefined;
  /** The work it waits on, while it waits. */
  readonly waitingOn: ServiceUpdateWaitingOn | undefined;
  readonly cancelable: boolean;
  readonly outcome: ServiceUpdateOutcome | undefined;
}

/** A provider's version where it was found in a place, or `null` where it was not. */
export type ServicePlaceProvider = { readonly version: string } | null;

/** How far main has read one place. */
export type ServicePlaceReading =
  | { readonly state: "read" }
  | { readonly state: "checking" }
  | { readonly state: "failed"; readonly reason: string };

/**
 * One place the service can run from on a Windows computer, with what was found there and
 * whether the service uses it.
 *
 * @consumedBy the places list on Windows, when main answers it
 */
export interface ServicePlace {
  readonly place: Place;
  readonly inUse: boolean;
  /** A distribution's WSL version; absent for Windows itself. */
  readonly wslVersion?: 1 | 2;
  /** A distribution's C library; absent for Windows itself. */
  readonly libc?: "glibc" | "musl";
  readonly claude: ServicePlaceProvider;
  readonly codex: ServicePlaceProvider;
  readonly reading: ServicePlaceReading;
}

/**
 * One delivery of a service move's progress, ending in `moved` or `failed`.
 *
 * @consumedBy moving the background service on Windows
 */
export type ServiceMoveProgress =
  | { readonly step: "installing" }
  | { readonly step: "stopping" }
  | { readonly step: "copying"; readonly bytesDone: number; readonly bytesTotal: number }
  | { readonly step: "starting" }
  | { readonly step: "reconnecting" }
  | { readonly step: "moved" }
  | {
      readonly step: "failed";
      readonly reason: string;
      /** The worktrees the undo could not put back, by name. */
      readonly notRestored?: { readonly worktrees: readonly string[] };
    };

/**
 * The keyboard map: only the rows that differ from the shipped chord, keyed by the act's
 * command id. A chord string rebinds the act; `null` leaves it with no chord.
 */
export type KeyboardMap = Readonly<Record<string, string | null>>;

/** A shortcut the installed application menu holds, with the labels a person sees. */
export interface MenuKey {
  readonly chord: string;
  readonly menu: string;
  readonly label: string;
}

/**
 * A repaired file can be changed. If the original could not be read or kept safely, a fallback
 * can serve shortcuts until a fresh read succeeds, but cannot be written over the original.
 */
export interface KeyboardMapReading {
  readonly map: KeyboardMap;
  readonly repair?: SettingsFileRepair;
  readonly readOnlyFallback?: SettingsFileRepair["restoredFrom"];
}

/**
 * A preview pane: the one session whose active page it shows.
 *
 * @consumedBy the Preview pane's page host in main
 */
export interface BrowserPane {
  readonly sessionId: SessionId;
}

/**
 * A pane's rectangle in the window's content area, in CSS pixels.
 *
 * @consumedBy the Preview pane's page host in main
 */
export interface BrowserPaneRect {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}

/**
 * An act the pane performs on its page: its own editing, copying its address, and moving focus
 * into it. Back, forward and reload are the daemon's navigation, so history has one owner.
 *
 * @consumedBy the Preview pane's page host in main
 */
export type BrowserPaneAct = "cut" | "copy" | "paste" | "selectAll" | "copyLink" | "focus";

/**
 * A captured page, for marks: PNG bytes, their size, and the scale read from the image.
 *
 * @consumedBy the Preview pane's page host in main
 */
export interface CapturedPage {
  readonly image: Uint8Array;
  readonly width: number;
  readonly height: number;
  readonly scaleFactor: number;
}

/**
 * Something that happened to a pane's page that the pane shows.
 *
 * @consumedBy the Preview pane's page host in main
 */
export type BrowserPaneEvent =
  | { readonly kind: "downloadRefused"; readonly fileName: string }
  | { readonly kind: "pageCrashed" };

/** What `daemon.subscribe` opens: one of the daemon's subscriptions, or main's status topic. */
export type DaemonWireTopic = DaemonStreamMethod | DaemonStatusTopic;

/** What a topic is opened with: the request its daemon method registers, or nothing. */
export type DaemonWireRequest<E extends DaemonWireTopic> = E extends DaemonStreamMethod
  ? DaemonStreamRequest<E>
  : DaemonStatusRequest;

/** One value a topic delivers: its daemon method's emission, or main's state. */
export type DaemonWirePayload<E extends DaemonWireTopic> = E extends DaemonStreamMethod
  ? DaemonStreamEmission<E>
  : MainProcessState;

/**
 * What a served daemon call answers: the daemon's result, the bytes its `{"$bytes": n}` members
 * name, and the token main minted for each path the result offers to open, keyed by the path. The
 * bytes and the tokens are absent when it carries none.
 */
export interface ServedDaemonCall<Value> {
  readonly value: Value;
  readonly attachments?: readonly Uint8Array[];
  readonly fileRefs?: Readonly<Record<string, FilePathRef>>;
}

/** Main supervises these operations even when the service cannot start. */
interface ServiceControls {
  /** Begin a fresh start. The status topic reports how it goes. */
  requestStart(): Promise<void>;
  requestStop(): Promise<void>;
  requestRestart(): Promise<void>;
  /**
   * Replace the store and restart the service. An offline choice names a picked folder or null
   * for the configured one. It never stops a service that started in the meantime.
   */
  requestRestore(
    backup: BackupListEntry,
    offlineFolder?: FilePathRef | null,
  ): Promise<DaemonBackupRestoredPayload>;
  /** Erase the service's data and relaunch the app. */
  requestErase(): Promise<DaemonDataEraseResponse>;
}

/** A started export and the permission to reveal its destination, or null on cancel. */
export type StartedDataExport =
  | (DaemonDataExportStartResponse & { readonly ref: FilePathRef })
  | null;

/**
 * The daemon's own wire as the page holds it: its calls, its subscriptions, each opened with the
 * request its method registers, and a pane's typing into a shell. A call the daemon or the client
 * helper refuses rejects with the wire error itself (`{code, message, data}`), one the helper did
 * not send with the app's `request-unsendable` error, and any other failed call, one cut off by a
 * helper that exited among them, with an `Error`.
 */
export interface DaemonWire extends ServiceControls {
  /** List backups without opening the store. The signal stays in the renderer. */
  readBackups(folder?: FilePathRef, signal?: AbortSignal): Promise<OfflineBackupListing>;
  /** A read's signal stays in the renderer. Only its request id travels on cancellation. */
  call<M extends RegisteredDaemonMethod>(
    method: M,
    params: DaemonParams<M>,
    signal?: AbortSignal,
  ): Promise<ServedDaemonCall<DaemonResult<M>>>;
  /**
   * Open one subscription. `daemon.status` is main's own topic: it opens while no service
   * answers, its first delivery is the current state, and it never ends. A daemon subscription
   * that ends, because the daemon completed or refused it, the helper did not send it, or the link
   * or the helper under it failed, calls `onEnded` once and delivers nothing more; closing it
   * before then never does.
   * Each value comes with the bytes its `{"$bytes": n}` members name, and the token main minted
   * for each path it offers to open, keyed by the path, where it offers one. `onOpened` is told
   * the subscription's id once the daemon acknowledges a subscribe answered with the id alone.
   */
  subscribe<E extends DaemonWireTopic>(
    event: E,
    params: DaemonWireRequest<E>,
    handler: (
      payload: DaemonWirePayload<E>,
      attachments: readonly Uint8Array[],
      fileRefs?: Readonly<Record<string, FilePathRef>>,
    ) => void,
    onEnded?: (end: DaemonSubscriptionEnd) => void,
    onOpened?: (subscriptionId: SubscriptionId) => void,
  ): Unsubscribe;
  /**
   * Type into one shell through the client helper, whose client keeps one queue for the shell that
   * every pane's input shares, each input bound to `outputSubscriptionId`, the typing pane's own
   * open output subscription. `onAnswer` hears what the pane is told of its writes, and the input
   * handed back once that subscription ends or the input is closed, until it hears `closed`.
   */
  openShellInput(
    outputSubscriptionId: SubscriptionId,
    onAnswer: (answer: ShellWriteAnswer) => void,
  ): ShellInput;
}

/**
 * A pane's typing into one shell, in order; `resubmit` sends again, ahead of what is typed after,
 * the writes an earlier input of the pane handed back. `close` ends the input: nothing more is
 * sent through it, what the helper holds of it comes back unsent, and then `closed` is told.
 */
export interface ShellInput {
  typeKeys(data: string): void;
  pasteText(text: string): void;
  resubmit(writes: readonly UnsentShellWrite[]): void;
  close(): void;
}

/**
 * What a pane is told of its writes to a shell: one refused, in the wire's error shape; one taken,
 * for its first write and for the first after a refusal; input handed back unsent because the
 * output subscription it was bound to ended or the input closed, for the pane to send on its next
 * one; or, last, that the closed input hands back nothing more, told once its writes are answered,
 * its shell has ended or its connection has.
 */
export type ShellWriteAnswer =
  | { readonly kind: "refused"; readonly refusal: JsonRpcError }
  | { readonly kind: "taken" }
  | { readonly kind: "unsent"; readonly input: UnsentShellInput }
  | { readonly kind: "closed" };

/**
 * A pane's input that has not reached its shell: keys or a paste as typed, or the writes the
 * client's queue had cut and not sent, which go again as they are.
 */
export type UnsentShellInput =
  | { readonly kind: "keys"; readonly data: string }
  | { readonly kind: "paste"; readonly text: string }
  | { readonly kind: "queued"; readonly writes: readonly UnsentShellWrite[] };

/**
 * One write the client's queue handed back: typed keys, or text of a paste with its place in the
 * paste, which goes again as part of that paste. The page's copy of the client addon's type of the
 * same name: shared code imports only the contracts package, and the addon's type is not one of
 * its contracts, so the client helper checks each write the page sends back against this shape.
 */
export interface UnsentShellWrite {
  readonly data: string;
  readonly paste?: {
    readonly pasteId: string;
    readonly partIndex: number;
    readonly isLastPart: boolean;
  };
}

/**
 * The preload's daemon members, from which the page builds its `DaemonWire`: the port to the
 * client helper, main's status topic and the supervisor's controls.
 */
export interface DaemonPreload extends ServiceControls {
  /** The page may release a listing by its request id when it stops browsing. */
  readBackups(requestId: string, folder?: FilePathRef): Promise<OfflineBackupListing>;
  cancelBackupRead(requestId: string): Promise<void>;
  /**
   * Ask for a new channel to the client helper. The page's end arrives as a window message whose
   * data is `DAEMON_PORT_MESSAGE`, carrying the port; main hands the other end to the helper, or
   * holds it until the helper is running again.
   */
  openPort(): void;
  /** Main's `daemon.status` topic: the current state first, then each new one; it never ends. */
  subscribeStatus(handler: (state: MainProcessState) => void): Unsubscribe;
}

interface BrowserBridge extends BrowserPlacementBridge {
  onConditions(listener: (reading: PreviewPlacement & PreviewConditions) => void): Unsubscribe;
  onChord(listener: (chord: PreviewChord) => void): Unsubscribe;
}

/**
 * The one object the preload exposes on `window.desktopBridge`: the daemon's members, the OS calls
 * main makes for the renderer, the updater, the machine settings, the keyboard map, and build
 * facts. A member's rejection carries a message for the log, never words for a screen: the
 * renderer says what failed in its own words.
 */
export interface PreloadApi {
  readonly browser: BrowserBridge;
  readonly daemon: DaemonPreload;

  readonly native: {
    showOpenDialog<Purpose extends OpenDialogPurpose>(
      options: OpenDialogOptions<Purpose>,
    ): Promise<OpenDialogResults[Purpose]>;
    showSaveDialog(options: SaveDialogOptions): Promise<SaveDialogResult>;
    /** Pick a new folder and ask the service to export to it. */
    exportData(): Promise<StartedDataExport>;
    /**
     * A token for a file dropped on the composer. Refused for a `File` the page built itself,
     * which has no path, and for a folder.
     */
    getDroppedFileRef(file: File): Promise<FilePathRef>;
    /**
     * Write a pasted picture to a file only the person can read and answer its token. The file
     * lasts until `session.attachment.add` has copied it, or the page that pasted it goes; empty
     * bytes are refused.
     */
    savePastedImage(bytes: ArrayBuffer, previous?: FilePathRef): Promise<FilePathRef>;
    /** Open a web address, the current sign-in page or the system login settings. */
    openExternal(url: ExternalTarget): Promise<void>;
    /**
     * Open a file or folder, at a line from 1 where one is given, in the editor the machine's
     * settings name, or in the system default when none is named or the named one is gone.
     * Return its catalog id, or null when the system default handled the request.
     */
    openInEditor(ref: FilePathRef, line?: number): Promise<string | null>;
    /** Every editor the app looks for, in list order, each saying whether this machine has it. */
    listEditors(): Promise<EditorEntry[]>;
    /** The operating system's notification permission for this app. */
    getNotificationPermission(): Promise<NotificationPermission>;
    /**
     * Put the text, with its formatted flavor where one is given, on the clipboard in one write:
     * the system clipboard, or, named `"selection"`, the selection one a middle-click pastes,
     * which Linux alone keeps and is refused elsewhere.
     */
    copyToClipboard(content: TextClipboardContent, clipboard?: "selection"): Promise<void>;
    /**
     * Reserve this clipboard for a copy whose content comes later. Its snapshot can authorize
     * only that copy from this page. A newer reservation immediately retires the previous one.
     */
    takeClipboardSnapshot(copyId: string, clipboard?: "selection"): Promise<ClipboardSnapshot>;
    /**
     * Hand main one piece, returning false once its copy was released. Ordering and size errors
     * reject and release the copy.
     */
    sendClipboardPiece(piece: ClipboardPiece): Promise<boolean>;
    /** A clipboard change retires a pending copy only until it begins its own native write. */
    dropClipboardPieces(copyId: string, beforeWrite?: true): Promise<void>;
    /**
     * Put the copy whose pieces were sent under `copyId`, its text and formatted flavor or its
     * picture, on the clipboard `since` names in one write, only while that clipboard still holds
     * what it held when `since` was taken; resolves `false`, writing nothing, once a newer copy,
     * from this app or another, holds it, or once main no longer holds its pieces. Refused for a
     * picture that is not a PNG.
     */
    copyToClipboardUnlessChanged(copyId: string, since: ClipboardSnapshot): Promise<boolean>;
    /**
     * Put the formatted flavor whose pieces were sent under `copyId` beside the copy's text on the
     * system clipboard, in one write, only while the clipboard still holds that text, then let the
     * copy's pieces go; resolves `false`, writing nothing, once a newer copy, from this app or
     * another, holds it or was asked for, or once main no longer holds the copy's pieces. Refused
     * for a copy main holds no formatted flavor of.
     */
    addClipboardFormatting(copyId: string): Promise<boolean>;
    /** Show a file or folder selected in the platform's file manager. */
    revealInFileExplorer(ref: FilePathRef): Promise<void>;
  };

  /** The app's updater, in main. */
  readonly update: {
    getState(): Promise<UpdateState>;
    /** Each state main pushes; the current one is read through `getState`. */
    subscribe(handler: (state: UpdateState) => void): Unsubscribe;
    requestCheck(): Promise<void>;
    requestDownload(): Promise<void>;
    requestRestart(): Promise<void>;
  };

  /**
   * The machine's settings file, carried by the service, its one writer. A refused call rejects
   * with the wire error itself, as `daemon.call` does.
   */
  readonly machineSettings: {
    /** The file as it stands, with the repair the service made since the last change. */
    read(): Promise<MachineSettingsReading>;
    /** Write one change; answers the file as written. */
    write(change: MachineSettingsChange): Promise<MachineSettings>;
    /**
     * Each written change, the first delivery the file as it stands. A feed that ends after it
     * opened calls `onEnded` once, as a daemon subscription does.
     */
    subscribe(
      handler: (reading: MachineSettingsReading) => void,
      onEnded?: (end: DaemonSubscriptionEnd) => void,
    ): Unsubscribe;
  };

  /**
   * The keyboard map, main's own file. No change feed: one renderer drives every window, so
   * one reader holds the map.
   */
  readonly keyboardMap: {
    read(): Promise<KeyboardMapReading>;
    /** Read the installed roles and user-assigned shortcuts at the start of a recording. */
    readMenuKeys(): Promise<readonly MenuKey[]>;
    /** Replace the whole map; answers the map as stored. */
    write(map: KeyboardMap): Promise<KeyboardMap>;
  };

  /**
   * The windows a person sees, each named by its window id, the frame name the console document
   * opened it under: the one used last, the appearance, each one's minimum size, and main's asks.
   */
  readonly window: {
    /**
     * The window used last at the last quit, or a new id on a first launch. The console document
     * opens it first, and keys its kept window layout by window ids.
     */
    readonly lastUsedWindowId: string;
    /**
     * The appearance chosen and its theme's two grounds: main puts a new scheme in force at once,
     * ticks the View menu, paints first frames from the grounds and keeps the record. Rejects when
     * the record could not be saved; a new scheme stays in force all the same.
     */
    setAppearance(choice: AppearanceChoice, grounds: AppearanceGrounds): Promise<void>;
    /**
     * The appearance painted, with why its scheme was not saved, on every change; the first
     * delivery the one painted now.
     */
    subscribeAppearance(handler: (painted: PaintedAppearance) => void): Unsubscribe;
    /** The smallest size one window may shrink to. */
    setMinimumSize(windowId: string, size: WindowSize): Promise<void>;
    /**
     * Brings an open window forward through main's one reveal path; nothing for a window that
     * closed while the ask crossed.
     */
    bringForward(windowId: string): Promise<void>;
    /** Opens the installed application menu below the caption if the window is still open. */
    showApplicationMenu(windowId: string): Promise<void>;
    /** Main resolves unordered candidates in native stacking order and places a floating view. */
    trackViewDrag(request: {
      readonly candidates: readonly string[];
      readonly moving?: string;
      /** Pointerup in screen DIPs. The cursor may have moved again before main handles it. */
      readonly release?: { readonly x: number; readonly y: number };
      readonly gripX: number;
      readonly gripY: number;
    }): Promise<{ readonly windowId: string; readonly x: number } | null>;
    /**
     * Pastes the system clipboard into the focused field of an open window, as its Edit menu's
     * Paste does; nothing for a window that closed while the ask crossed.
     */
    paste(windowId: string): Promise<void>;
    /**
     * The console floor and pane opening widths and floors, handed before the first window opens
     * and again when the text size changes.
     */
    setDefaultSizes(sizes: WindowDefaultSizes): Promise<void>;
    /**
     * Ends a safe start once `Restore windows` reopened the kept windows, so main keeps each
     * window's place again.
     */
    endSafeStart(): Promise<void>;
    /**
     * Main's ask to open a window again, by its id, when none a person sees is open: a Dock click
     * or a second launch.
     */
    subscribeToReopenRequest(handler: (windowId: string) => void): Unsubscribe;
    /**
     * Subscribe after preparing the first window. New windows wait for the initial layout
     * and any held link. A quit or development reload needs the current handler's acknowledgment.
     */
    subscribeToWindowAction(handler: (action: WindowAction) => Promise<void>): Unsubscribe;
    /** Allow New windows after the initial layout opens, fails or is skipped. */
    markLayoutReady(): Promise<void>;
    /**
     * Main's ask to bring a session or a workflow run forward. A request that came before the
     * subscription, a link that launched the app among them, is the first delivery.
     */
    subscribeToNavigationRequest(handler: (request: NavigationRequest) => void): Unsubscribe;
  };

  readonly app: AppFacts & {
    /**
     * The machine's region and clock on every change main hears, the first delivery the newest
     * this window holds, so a setting changed while the app runs redraws every clock figure.
     */
    subscribeMachineClock(handler: (clock: MachineClock) => void): Unsubscribe;
    /**
     * Hands main a batch of what a window recorded about itself, an error nothing handled or a
     * line its diagnostic capture took, for the background service's diagnostic log; settles once
     * main has taken it, whether or not the service is reachable.
     */
    reportWindowDiagnostics(reports: readonly WindowDiagnosticReport[]): Promise<void>;
    /**
     * Free the renderer's cached memory nothing draws any more, for every window, once a session's
     * decoded pictures are released; what a page needs again is loaded again.
     */
    freeUnusedMemory(): void;
  };
}

/**
 * Thrown by every round-trip member of the stub bridge. Its `name` is stable, so a caller can test
 * it without importing the class.
 */
export class NotImplementedError extends Error {
  public constructor(member: string) {
    super(`The bridge member ${member} has no handler in the main process yet.`);
    this.name = "NotImplementedError";
  }
}

function stubThrow(member: string): never {
  throw new NotImplementedError(member);
}

/**
 * `PreloadApi` as an object literal, with every round-trip member throwing `NotImplementedError`
 * and the build facts and the window used last the caller gives, on a machine whose clock never
 * changes: the members the live bridge must have, and a bridge none of whose calls reaches main.
 */
export function createStubBridge(app: AppFacts, lastUsedWindowId: string): PreloadApi {
  return {
    browser: {
      publishPaneRect: () => stubThrow("browser.publishPaneRect"),
      act: () => stubThrow("browser.act"),
      onConditions: () => stubThrow("browser.onConditions"),
      onChord: () => stubThrow("browser.onChord"),
    },
    daemon: {
      openPort: () => stubThrow("daemon.openPort"),
      subscribeStatus: () => stubThrow("daemon.subscribeStatus"),
      requestStart: () => stubThrow("daemon.requestStart"),
      requestStop: () => stubThrow("daemon.requestStop"),
      requestRestart: () => stubThrow("daemon.requestRestart"),
      readBackups: () => stubThrow("daemon.readBackups"),
      cancelBackupRead: () => stubThrow("daemon.cancelBackupRead"),
      requestRestore: () => stubThrow("daemon.requestRestore"),
      requestErase: () => stubThrow("daemon.requestErase"),
    },
    native: {
      showOpenDialog: () => stubThrow("native.showOpenDialog"),
      showSaveDialog: () => stubThrow("native.showSaveDialog"),
      exportData: () => stubThrow("native.exportData"),
      getDroppedFileRef: () => stubThrow("native.getDroppedFileRef"),
      savePastedImage: () => stubThrow("native.savePastedImage"),
      openExternal: () => stubThrow("native.openExternal"),
      openInEditor: () => stubThrow("native.openInEditor"),
      listEditors: () => stubThrow("native.listEditors"),
      getNotificationPermission: () => stubThrow("native.getNotificationPermission"),
      copyToClipboard: () => stubThrow("native.copyToClipboard"),
      takeClipboardSnapshot: () => stubThrow("native.takeClipboardSnapshot"),
      sendClipboardPiece: () => stubThrow("native.sendClipboardPiece"),
      dropClipboardPieces: () => stubThrow("native.dropClipboardPieces"),
      copyToClipboardUnlessChanged: () => stubThrow("native.copyToClipboardUnlessChanged"),
      addClipboardFormatting: () => stubThrow("native.addClipboardFormatting"),
      revealInFileExplorer: () => stubThrow("native.revealInFileExplorer"),
    },
    update: {
      getState: () => stubThrow("update.getState"),
      subscribe: () => stubThrow("update.subscribe"),
      requestCheck: () => stubThrow("update.requestCheck"),
      requestDownload: () => stubThrow("update.requestDownload"),
      requestRestart: () => stubThrow("update.requestRestart"),
    },
    machineSettings: {
      read: () => stubThrow("machineSettings.read"),
      write: () => stubThrow("machineSettings.write"),
      subscribe: () => stubThrow("machineSettings.subscribe"),
    },
    keyboardMap: {
      read: () => stubThrow("keyboardMap.read"),
      readMenuKeys: () => stubThrow("keyboardMap.readMenuKeys"),
      write: () => stubThrow("keyboardMap.write"),
    },
    window: {
      lastUsedWindowId,
      setAppearance: () => stubThrow("window.setAppearance"),
      subscribeAppearance: () => stubThrow("window.subscribeAppearance"),
      setMinimumSize: () => stubThrow("window.setMinimumSize"),
      trackViewDrag: () => stubThrow("window.trackViewDrag"),
      bringForward: () => stubThrow("window.bringForward"),
      showApplicationMenu: () => stubThrow("window.showApplicationMenu"),
      paste: () => stubThrow("window.paste"),
      setDefaultSizes: () => stubThrow("window.setDefaultSizes"),
      endSafeStart: () => stubThrow("window.endSafeStart"),
      subscribeToWindowAction: () => stubThrow("window.subscribeToWindowAction"),
      markLayoutReady: () => stubThrow("window.markLayoutReady"),
      subscribeToReopenRequest: () => stubThrow("window.subscribeToReopenRequest"),
      subscribeToNavigationRequest: () => stubThrow("window.subscribeToNavigationRequest"),
    },
    app: {
      ...app,
      subscribeMachineClock: () => () => undefined,
      reportWindowDiagnostics: () => stubThrow("app.reportWindowDiagnostics"),
      freeUnusedMemory: () => stubThrow("app.freeUnusedMemory"),
    },
  };
}
