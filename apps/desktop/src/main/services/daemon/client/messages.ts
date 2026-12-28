// The messages the client helper exchanges with main over its parentPort: main's own requests and
// their answers, which are a window's too (`#shared/daemon/port-message.ts`), the link's connect
// and state, the service's ending and its process identity, which only main asks for, a window's
// port, and the file-path asks main answers for a window's call.

import type { AttentionProjection } from "@ai-sidekicks/contracts/attention";
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { MachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";
import type {
  DaemonEndingOutcome,
  DaemonEndingRequest,
  InstallerUpdate,
  LoginAgentAction,
} from "@ai-sidekicks/client-sdk";
import type { DaemonRepairingDetails } from "@ai-sidekicks/contracts/daemon/recovery";
import type {
  DaemonCannotStart,
  ServiceStatusFile,
} from "@ai-sidekicks/contracts/daemon/service-status";
import type { Issue } from "@ai-sidekicks/contracts/jsonrpc/issue";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ConnectionInitializeResponse } from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import type { MachineEditorMethodTypes } from "@ai-sidekicks/contracts/machine/editor";
import type { PreviewPageHostMethodTypes } from "@ai-sidekicks/contracts/preview/page-host";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";

import type { WhileSignedOut } from "#shared/daemon/status-topic.js";
import type { DesktopPageSave, FilePathRef } from "#shared/preload-api.js";
import type {
  ClientHelperAnswer,
  ClientHelperRequest,
  ClientHelperWindowAnswer,
} from "#shared/daemon/port-message.js";

/** A window's port as the helper serves it: Electron's `MessagePortMain`. */
export interface ClientHelperWindowPort {
  on(event: "message", listener: (messageEvent: { data: unknown }) => void): unknown;
  on(event: "close", listener: () => void): unknown;
  postMessage(message: ClientHelperWindowAnswer): void;
  start(): void;
  close(): void;
}

/** The helper's port to main: Electron's `ParentPort` in the utility process. */
export interface ClientHelperParentPort {
  on(
    event: "message",
    listener: (messageEvent: {
      data: MainToClientHelperMessage;
      ports: readonly ClientHelperWindowPort[];
    }) => void,
  ): unknown;
  postMessage(message: ClientHelperToMainMessage): void;
}

/** The helper only mirrors authenticated, existing streams. A window can neither
 * supply notification words nor select a device banner on another window's behalf. */
export type AttentionUpdate =
  | { kind: "devices"; machines: readonly Pick<MachineEntry, "machineId" | "name">[] }
  | {
      kind: "attention";
      source: MachineConnectionSubscribeRequest;
      projection: AttentionProjection | undefined;
    };

/** Desktop admission is settled on every socket before the native client can replay calls. */
export interface ClientHelperHandshake {
  readonly initializeResponse: ConnectionInitializeResponse;
  readonly restartOnly: boolean;
  readonly verifiedProcess: ProcessIdentity;
}

/**
 * A new socket carries its handshake. An existing socket that answered a ping simply says
 * `open`. A changed device requires a new client before any more work can leave.
 */
export type ClientHelperLinkState =
  | "open"
  | "quiet"
  | "reconnecting"
  | "silent"
  | "down"
  | "deviceChanged"
  | { readonly reopened: ClientHelperHandshake };

/** The daemon client's quit allowance, reported once at start. */
export interface ClientHelperFacts {
  readonly kind: "helper.started";
  /** How long a flush may take before a quit goes ahead without it, in milliseconds. */
  readonly flushWaitMs: number;
}

/** Current system registration and login agent under that hold. */
export interface LoginAgentState {
  readonly whileSignedOut: Extract<
    WhileSignedOut,
    "off" | "on" | "notOffered" | "turnedOffInLoginItems"
  > | null;
  readonly loaded: boolean;
  readonly running: boolean;
  readonly commandLine: boolean;
  readonly disabled: boolean;
}

/** Main's asks that end the service or read a process's identity, each answered by its `askId`. */
export type ClientHelperServiceAsk =
  | {
      readonly kind: "daemon.loginAgent";
      readonly askId: number;
      readonly action: LoginAgentAction;
      readonly lastStop: string | undefined;
    }
  | { readonly kind: "daemon.readStatusFile"; readonly askId: number }
  | {
      readonly kind: "daemon.readInstallerUpdate";
      readonly askId: number;
      readonly program: string;
    }
  | { readonly kind: "daemon.setUpdateHold"; readonly askId: number; readonly acquire: boolean }
  | {
      readonly kind: "daemon.readManualStop";
      readonly askId: number;
      readonly previous: string | undefined;
    }
  | {
      readonly kind: "daemon.startScheduled";
      readonly askId: number;
      readonly program: string;
      readonly lastStop: string | undefined;
    }
  | { readonly kind: "daemon.whileSignedOut"; readonly askId: number }
  | {
      readonly kind: "banner.withdraw";
      readonly askId: number;
      readonly momentId: string;
      readonly groupId: string;
    }
  | {
      /** End the service through the client's one ending. */
      readonly kind: "daemon.end";
      readonly askId: number;
      readonly request: DaemonEndingRequest;
      readonly selected?: ProcessIdentity;
      /** Whether the ending's handshake presents the token file's token. */
      readonly presentsToken: boolean;
    }
  | {
      /** A link loss can require an immediate signal. An idle restart drains first. */
      readonly kind: "daemon.endProcess";
      readonly afterIdleRestart: boolean;
      readonly askId: number;
      readonly identity: ProcessIdentity;
    }
  | {
      /** An erase must finish on its own. */
      readonly kind: "daemon.waitForErase";
      readonly askId: number;
      readonly identity: ProcessIdentity;
    }
  | { readonly kind: "process.identityRead"; readonly askId: number; readonly processId: number };

/** The helper's answer to one of main's service asks. */
export type ClientHelperServiceAnswer =
  | {
      readonly kind: "daemon.agentState";
      readonly askId: number;
      readonly status: LoginAgentState | null;
    }
  | {
      readonly kind: "daemon.statusFile";
      readonly askId: number;
      readonly status: ServiceStatusFile | undefined;
    }
  | { readonly kind: "daemon.scheduled"; readonly askId: number; readonly didStart: boolean }
  | { readonly kind: "daemon.manualStop"; readonly askId: number; readonly lastStop: string | null }
  | {
      readonly kind: "daemon.signedOutStatus";
      readonly askId: number;
      readonly status: WhileSignedOut | undefined;
    }
  | { readonly kind: "banner.withdrawn"; readonly askId: number }
  | { readonly kind: "daemon.updateHoldSet"; readonly askId: number }
  | {
      readonly kind: "daemon.installerUpdate";
      readonly askId: number;
      readonly installer: InstallerUpdate | null;
    }
  | { readonly kind: "daemon.ended"; readonly askId: number; readonly outcome: DaemonEndingOutcome }
  /** Answering the ask threw, with the failure's words. */
  | { readonly kind: "service.askFailed"; readonly askId: number; readonly error: string }
  | {
      readonly kind: "process.identity";
      readonly askId: number;
      /** The identity, or `undefined` when no process holds the id. */
      readonly identity: ProcessIdentity | undefined;
    }
  | { readonly kind: "process.identityRefused"; readonly askId: number; readonly error: string };

/** A daemon request main alone answers, never a message from a window. */
export type PageHostRequest = {
  [Method in keyof PreviewPageHostMethodTypes]: {
    readonly method: Method;
    readonly params: PreviewPageHostMethodTypes[Method]["params"];
  };
}[keyof PreviewPageHostMethodTypes];

/** The reply types of the page host's method table. */
export type PageHostReply = PreviewPageHostMethodTypes[keyof PreviewPageHostMethodTypes]["result"];

/** The editor read shares the desktop connection and requires no open page. */
export type DesktopHostReply =
  | PageHostReply
  | MachineEditorMethodTypes["machine.editor.list"]["result"];

/** The helper's correlation id is local to the one parent port. */
export interface PageHostAsk {
  readonly kind: "page.requested";
  readonly askId: number;
  readonly request:
    | PageHostRequest
    | {
        readonly method: "machine.editor.list";
        readonly params: MachineEditorMethodTypes["machine.editor.list"]["params"];
      };
}

/** A private answer over that same port, already serialized by main. */
export type PageHostAnswer = { readonly kind: "page.answered"; readonly askId: number } & (
  | { readonly json: string }
  | { readonly error: JsonRpcError }
);

/** The helper binds one system save dialog to the exact save offered to this document. */
export interface PageSaveOffer {
  readonly offerId: string;
  readonly fileName: string;
  readonly size: number;
}

/** No offset asks for the original offer, checked again just before committing. */
export interface PageSaveRead {
  readonly windowId: number;
  readonly source: DesktopPageSave;
  readonly offerId?: string;
  readonly offset?: number;
}

/**
 * What main sends the helper: its own requests, the one connect, the service asks, a window's port
 * (carried in the message's `ports`), and its answers to the helper's file-path asks.
 */
export type MainToClientHelperMessage =
  | { readonly kind: "page.save"; readonly callId: number; readonly read: PageSaveRead }
  | PageHostAnswer
  | (ClientHelperRequest & { readonly restartIdentity?: ProcessIdentity })
  | ClientHelperServiceAsk
  | {
      /** Connect, or connect again once the last connect failed or the link was closed. */
      readonly kind: "link.connect";
      readonly generation: number;
      /** Whether the handshake presents the token file's token. */
      readonly presentsToken: boolean;
      /** Whether to wait for a daemon that is starting rather than try once. */
      readonly waitsForStart: boolean;
      /** The Stop already known at app launch or explicit Start, retained across helper exits. */
      readonly lastStop?: string;
    }
  /**
   * Close the link: every call and stream on it ends, a connect under way is dropped, and the next
   * request waits for a connect.
   */
  | { readonly kind: "link.close" }
  | {
      readonly kind: "window.port";
      readonly windowId: number;
      readonly selection?: MachineConnectionSubscribeRequest;
    }
  | {
      readonly kind: "filePaths.swapped";
      readonly askId: number;
      /** The params with each file token put back as its path. */
      readonly params: unknown;
      /** Whether the method's reply offers paths main mints tokens for. */
      readonly readsReply: boolean;
    }
  | { readonly kind: "filePaths.swapRefused"; readonly askId: number; readonly issues: Issue[] }
  | {
      readonly kind: "filePaths.minted";
      readonly askId: number;
      readonly fileRefs: Readonly<Record<string, FilePathRef>>;
    };

/**
 * What the helper sends main: its facts once at start, answers to main's own requests and service
 * asks, the link's connect and state, the file-path asks for a window's call, a window port it
 * stopped serving, a flow update of its own the daemon did not take, refused writes no pane hears,
 * and why it did not send a call or a subscribe, main's or a window's.
 */
export type ClientHelperToMainMessage =
  | {
      readonly kind: "linked.attention";
      readonly generation: number;
      readonly update: AttentionUpdate;
    }
  | PageHostAsk
  | ClientHelperFacts
  | { readonly kind: "helper.loadFailed"; readonly detail: string }
  | ClientHelperAnswer
  | ClientHelperServiceAnswer
  | {
      readonly kind: "link.connected";
      readonly generation: number;
      readonly handshake: ClientHelperHandshake;
    }
  | {
      readonly kind: "link.connectFailed";
      readonly generation: number;
      /** Set only by the local client. A remote refusal cannot authorize a launch. */
      readonly isNotListening: boolean;
      readonly error: JsonRpcError;
      /** Why the service cannot start, when the connect's failure says. */
      readonly cannotStart?: DaemonCannotStart;
    }
  | {
      readonly kind: "link.state";
      readonly generation: number;
      readonly state: ClientHelperLinkState;
    }
  /** A starting daemon answered that it is repairing its database file. */
  | {
      readonly kind: "link.repairing";
      readonly generation: number;
      readonly details: DaemonRepairingDetails;
    }
  | {
      readonly kind: "filePaths.swap";
      readonly askId: number;
      readonly windowId: number;
      readonly method: string;
      readonly params: unknown;
    }
  | {
      readonly kind: "filePaths.mint";
      /** The id of the swap a call's params went through, or a stream frame's own. */
      readonly askId: number;
      readonly windowId: number;
      readonly method: string;
      /** The params the daemon was sent, each token swapped for its path. */
      readonly params: unknown;
      /** The served reply or the stream frame, parsed. */
      readonly value: unknown;
    }
  | { readonly kind: "window.portDropped"; readonly windowId: number; readonly reason: string }
  | { readonly kind: "flowControl.failed"; readonly message: string }
  | { readonly kind: "shellWrite.failed"; readonly message: string }
  /**
   * Why a call or a subscribe to `method` was not sent: each fault's place and rule, never a
   * value.
   */
  | {
      readonly kind: "request.unsendableReason";
      readonly method: string;
      readonly message: string;
    };
