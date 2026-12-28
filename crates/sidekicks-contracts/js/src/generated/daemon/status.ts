// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// `daemon.status.read`: the service's own facts in one reply, and `daemon.crashReport.list`: the crash reports this machine keeps.

import type { AccountSignOutCause } from "../account/sign-in.js";
import type { ChannelPath } from "../channel/direct-path.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { DistroName, PlacedPath } from "../place.js";
import type { ProcessIdentity } from "../process-identity.js";
import type { ProviderWakeHelperState } from "../provider/account/methods.js";
import type { ReleaseVersion } from "../release-manifest.js";
import type { UserId } from "../session/id.js";
import type { DaemonRecoveryStatus } from "./recovery.js";

/** The longest free-form text the status carries, in code points. */
export const DAEMON_STATUS_TEXT_MAX_LEN = 4096 as const;

/** The most frames a report keeps of the crashing thread's stack. */
export const CRASH_REPORT_STACK_MAX_FRAMES = 256 as const;

/** The Windows service's connection belongs to another program. */
export const DAEMON_CONNECTION_NAME_TAKEN =
  "The background service cannot start because another program on this computer is using its connection. Restarting Windows usually clears it." as const;

/** The login agent has been disabled. */
export const DAEMON_LOGIN_ITEMS_DISABLED =
  "The background service cannot start because it is turned off in Login Items. Turn it on in System Settings, then it starts on its own." as const;

/** The start could not repair the saved sessions. */
export const DAEMON_REPAIR_FAILED = "Saved sessions could not be repaired" as const;

/** How to resume after a failed repair. */
export const DAEMON_REPAIR_ACTION = "Nothing was changed; restore a backup to go on." as const;

/** The service never published its token. */
export const DAEMON_TOKEN_MISSING =
  "The background service cannot start because it wrote no token file to let the app in. Restart it with `sidekicks daemon restart`." as const;

/** Why the service would not stop, following the subject of the sentence. */
export const DAEMON_STOP_INTENT_FAILED =
  "couldn't save that you stopped it, so it may resume your sessions when it starts" as const;

/** The Windows scheduler could no longer sign in. */
export const DAEMON_PASSWORD_OUT_OF_DATE =
  "The background service no longer runs while you are signed out, because the Windows password changed. Run sidekicks daemon install --while-signed-out again." as const;

/** Sessions in distributions require a Windows login. */
export const DAEMON_WSL_SESSIONS_WAIT =
  "Sessions in WSL wait while you are signed out of Windows." as const;

/** The service can open its sealed secrets. */
export const DAEMON_SECRETS_SEALED = "Secrets sealed to this computer" as const;

/** Protection by the security chip. */
export const DAEMON_SECRETS_CHIP =
  "Encrypted with the security chip. A disk copy cannot read them." as const;

/** Protection by the computer's own key. */
export const DAEMON_SECRETS_SYSTEM_KEY =
  "Encrypted with a system key. A full disk copy could read them." as const;

/** The secrets have only file permissions. */
export const DAEMON_SECRETS_PLAIN = "Secrets stored without encryption" as const;

/** Who can read the plain file. */
export const DAEMON_SECRETS_ACCESS = "Only this account can read them." as const;

/** The service cannot read its sealed secrets. */
export const DAEMON_SECRETS_UNOPENED = "Secrets cannot be opened" as const;

/** The action for each reason a sealed file cannot be opened. */
export const DAEMON_SECRETS_ACTIONS = {
  chipUnavailable: "The security chip is off. Turn it on in the firmware settings.",
  keyChanged: "From another device, remove this computer, then link it again.",
  sealServiceFailing: "Secrets cannot be read right now. Restart this computer.",
  sealServiceMissing: "Update the system, or relink this computer from another device.",
} as const;

/** Where each machine key state stands, with its default action. */
export const DAEMON_MACHINE_KEY_STATES = {
  changed: {
    description: "A different key replaced the one this computer made",
    action: "Remove this computer on Devices and link it again.",
  },
  lost: {
    description: "The key this computer made is gone",
    action: "Remove this computer on Devices and link it again.",
  },
  notMinted: {
    description: "None could be read or made",
    action: "The keychain can't be opened. Restart the background service.",
  },
  reading: { description: "Still being read", action: null },
} as const;

/** The action by cause where the service could not read or create the keys. */
export const DAEMON_MACHINE_KEY_ACTIONS = {
  database: "Restart the background service.",
  locked: "Unlock this computer's keychain, then try again.",
  random: "Restart the background service.",
  secretsFile: "The secrets file can't be opened. See its cause.",
  storedPin: "Remove this computer on Devices and link it again.",
  unavailable: "The keychain can't be opened. Restart the background service.",
} as const;

/**
 * Where the service is in its own life.
 */
export type DaemonProcessState = "running" | "starting" | "stopping" | "degraded";
/**
 * Where one WSL 2 distribution stands: running, stopped, or not answering since the time WSL
 * stopped answering.
 */
export type DaemonWslDistributionStatus =
  | {
      state: "running";
    }
  | {
      state: "stopped";
    }
  | {
      state: "notAnswering";
      /**
       * When WSL stopped answering.
       */
      since: WireInstant;
    };
/**
 * Why the file on Linux keeps its secrets plain.
 */
export type DaemonSecretsPlainReason = "noSealService" | "sealFailed" | "bootBound";
/**
 * Why the sealed file cannot be opened.
 */
export type DaemonSecretsFileUnopened =
  | "sealServiceMissing"
  | "sealServiceFailing"
  | "chipUnavailable"
  | "keyChanged";
/**
 * The file the service keeps its secrets in, tagged by how they are protected: a sealed file
 * by the weakest key any of them is sealed with, carrying why it cannot be opened while it
 * cannot, and a plain file carrying why it is plain on Linux.
 */
export type DaemonSecretsFile =
  | {
      protection: "sealedWithChip";
      /**
       * The file's path; only this account can read it.
       */
      path: string;
      /**
       * Why the file cannot be opened; absent while it opens.
       */
      cannotOpen?: DaemonSecretsFileUnopened;
    }
  | {
      protection: "sealedWithSystemKey";
      /**
       * The file's path; only this account can read it.
       */
      path: string;
      /**
       * Why the file cannot be opened; absent while it opens.
       */
      cannotOpen?: DaemonSecretsFileUnopened;
    }
  | {
      protection: "plain";
      /**
       * The file's path; only this account can read it.
       */
      path: string;
      /**
       * Why the file on Linux is plain; absent on a Mac and where the plain file is the store
       * the daemon was given.
       */
      reason?: DaemonSecretsPlainReason;
    };
/**
 * Where the service stands with its keys for other devices.
 */
export type DaemonMachineKeyState = "reading" | "notMinted" | "lost" | "changed";
/**
 * What stopped the service from reading or making its keys.
 */
export type DaemonMachineKeyCause =
  | "locked"
  | "unavailable"
  | "secretsFile"
  | "random"
  | "database"
  | "storedPin";
/**
 * This machine's sign-in to the hosted account, as the status reports it.
 */
export type DaemonHostedAccount =
  | {
      state: "signedIn";
      /**
       * The account.
       */
      userId: UserId;
    }
  | {
      state: "signedOut";
      /**
       * Why the relay signed this machine out; absent where the person signed out or never
       * signed in.
       */
      cause?: AccountSignOutCause;
    };
/**
 * A stack frame's module: its file name, never its path, so no user folder leaks; it holds no
 * `/` or `\`.
 */
export type CrashModuleFileName = string;

/**
 * How much of the machine's processor the service and every process it started use.
 */
export interface DaemonProcessorReading {
  /**
   * A share of the whole machine's processor, from 0 to 100.
   */
  percent: number;
  /**
   * When it was read.
   */
  readAt: WireInstant;
}
/**
 * How much memory the service and every process it started hold.
 */
export interface DaemonMemoryReading {
  /**
   * The resident bytes.
   */
  residentBytes: number;
  /**
   * When it was read.
   */
  readAt: WireInstant;
}
/**
 * One linked device as the relay last saw it, counted since the service started.
 */
export interface DaemonRelayDevice {
  /**
   * The device's name.
   */
  name: string;
  /**
   * Whether the device is connected to the relay.
   */
  connected: boolean;
  /**
   * The active channel's path, absent only when the device holds no channel.
   */
  path?: ChannelPath;
  /**
   * How long ago the last frame went out; absent when none has.
   */
  lastFrameOutAgeMs?: number;
  /**
   * How long ago the last frame came in; absent when none has.
   */
  lastFrameInAgeMs?: number;
  /**
   * How many times it reconnected.
   */
  reconnectCount: number;
  /**
   * How many of its frames were refused.
   */
  rejectedFrameCount: number;
}
/**
 * The relay block, present only while a relay is configured.
 */
export interface DaemonRelayStatus {
  /**
   * The linked devices.
   */
  devices: DaemonRelayDevice[];
  /**
   * The pinned relay presented a key other than the one pinned when it was linked.
   */
  pinRefused: boolean;
  /**
   * This signed-in computer's active connection is waiting for an explicit reconnect.
   */
  displaced: boolean;
}
/**
 * A distribution that went back to its previous runtime after an upgrade failed.
 */
export interface DaemonWslRollback {
  /**
   * The release that failed to start.
   */
  attempted: ReleaseVersion;
  /**
   * The release that started instead.
   */
  restored: ReleaseVersion;
  /**
   * Why the upgrade did not start.
   */
  reason: string;
}
/**
 * One line of the WSL block: a WSL 2 distribution with a WSL server running or a session in it,
 * where it stands and how many sessions run in it.
 */
export interface DaemonWslDistribution {
  /**
   * The distribution.
   */
  distro: DistroName;
  /**
   * Where it stands.
   */
  status: DaemonWslDistributionStatus;
  /**
   * How many sessions run in it.
   */
  sessionCount: number;
  /**
   * The last upgrade that fell back, until the intended version starts.
   */
  rollback?: DaemonWslRollback;
}
/**
 * Where the service stands with its keys for other devices while it does not hold them, and
 * what reaches them.
 */
export interface DaemonMachineKey {
  /**
   * Whether the keys are still being read, no key could be read or made, or the one made was
   * lost or changed.
   */
  state: DaemonMachineKeyState;
  /**
   * What stopped the service; absent where the state says it all.
   */
  cause?: DaemonMachineKeyCause;
}
/**
 * Distinct workspace folders held by the service, in place and path order.
 */
export interface DaemonWorkspaceStatus {
  /**
   * Each live checkout or root on an attached mount, once per place.
   */
  folders: PlacedPath[];
  /**
   * Additional distinct folders beyond the space in this reply.
   */
  omittedCount: number;
}
/**
 * Everything a status reader prints, in one reply.
 */
export interface DaemonStatusReadResponse {
  /**
   * Where the service is in its own life.
   */
  processState: DaemonProcessState;
  /**
   * The service's own process as the system knows it, by which a client that found it running
   * ends it and never a process that took over its id.
   */
  processIdentity: ProcessIdentity;
  /**
   * The mapped executable's file identity on systems where containment prevents
   * the client from inspecting it. Absent when unavailable.
   */
  processImage?: string;
  /**
   * The service's own version.
   */
  version: ReleaseVersion;
  /**
   * The protocol version it speaks.
   */
  protocolVersion: string;
  /**
   * Where it listens.
   */
  transportEndpoint: string;
  /**
   * When it started.
   */
  startedAt: WireInstant;
  /**
   * How long it has run, in milliseconds.
   */
  uptimeMs: number;
  /**
   * The data directory this service holds; a second service cannot hold it.
   */
  dataDirectory: string;
  /**
   * The service's workspace reading, empty when it holds none and `null` when unavailable.
   */
  workspaces: DaemonWorkspaceStatus | null;
  /**
   * The processor reading, or `null` when it could not be taken at this call.
   */
  processor: DaemonProcessorReading | null;
  /**
   * The memory reading, or `null` when it could not be taken at this call.
   */
  memory: DaemonMemoryReading | null;
  /**
   * Where the service stands in its recovery from the last restart; writes wait for `healthy`.
   */
  recovery: DaemonRecoveryStatus;
  /**
   * The relay, while one is configured.
   */
  relay?: DaemonRelayStatus;
  /**
   * One line per WSL 2 distribution with a WSL server running or a session in it; absent where
   * there is none.
   *
   * @minItems 1
   */
  wsl?: [DaemonWslDistribution, ...DaemonWslDistribution[]];
  /**
   * The file the service keeps its secrets in, how they are protected and, while they cannot be
   * opened, why: present while it holds an item or cannot be opened. That is on Linux, and on a
   * Mac from the logged-out service's takeover until uninstall moves them back, including after
   * it is turned off in Login Items & Extensions.
   */
  secretsFile?: DaemonSecretsFile;
  /**
   * Where this computer's keys for other devices stand while the service does not hold them:
   * `reading` while the start's read of them still runs once this read waited its bound for it,
   * else why a key is not held; absent while both are held.
   */
  machineKey?: DaemonMachineKey;
  /**
   * Why the app's tools could not start. Absent when all routes are ready.
   */
  appToolsFailure?: string;
  /**
   * The machine's one wake helper, `installed`, `turnedOff` or `missing`: present on a system
   * that uses the helper while the wake switch is on, and absent on one with no
   * helper.
   */
  wakeHelper?: ProviderWakeHelperState;
  /**
   * Whom this machine is signed in to the hosted account as, or that it is signed out and,
   * where the relay signed it out, why.
   */
  hostedAccount: DaemonHostedAccount;
}
/**
 * One frame of the crashing thread's stack: the module's file name, never its path, and the
 * offset into it.
 */
export interface CrashStackFrame {
  /**
   * The module's file name.
   */
  module: CrashModuleFileName;
  /**
   * The offset into it.
   */
  offset: number;
}
/**
 * What a panic said: its message and the place in the source it was raised at, each stripped as
 * the rest of the report is.
 */
export interface CrashPanic {
  /**
   * The panic's message, with file paths cut to their names and session ids replaced by
   * stable hashes.
   */
  message: string;
  /**
   * The source file's name and the line and column the panic was raised at.
   */
  location: string;
}
/**
 * A report the service built on this machine from a crash's dump, with personal data stripped:
 * file paths cut to their names and session ids replaced by stable hashes. The dump itself never
 * leaves the machine.
 */
export interface CrashReport {
  /**
   * When it crashed.
   */
  crashedAt: WireInstant;
  /**
   * The crashed process's type as the crash dump records it, such as `renderer`.
   */
  processType: string;
  /**
   * The app's version.
   */
  appVersion: string;
  /**
   * The service's version.
   */
  serviceVersion: string;
  /**
   * The platform.
   */
  platform: string;
  /**
   * The crashing thread's stack, at most [`CRASH_REPORT_STACK_MAX_FRAMES`] frames.
   *
   * @maxItems 256
   */
  stack: CrashStackFrame[];
  /**
   * What the panic said, on a crash the service's own panic ended.
   */
  panic?: CrashPanic;
}
/**
 * The reports this machine keeps, newest first; kept as long as its diagnostic logs.
 */
export interface DaemonCrashReportListResponse {
  /**
   * The reports, newest first.
   */
  reports: CrashReport[];
}

/** The methods of {@link DAEMON_STATUS_METHOD_DESCRIPTORS}, each with its kind. */
export interface DaemonStatusMethodDescriptors {
  readonly "daemon.status.read": {
    readonly method: "daemon.status.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "daemon.crashReport.list": {
    readonly method: "daemon.crashReport.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link DAEMON_STATUS_METHOD_DESCRIPTORS}. */
export interface DaemonStatusMethodTypes {
  readonly "daemon.status.read": {
    readonly params: EmptyPayload;
    readonly result: DaemonStatusReadResponse;
  };
  readonly "daemon.crashReport.list": {
    readonly params: EmptyPayload;
    readonly result: DaemonCrashReportListResponse;
  };
}
/** The status read and the crash list. */
export const DAEMON_STATUS_METHOD_DESCRIPTORS: DaemonStatusMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "daemon.status.read": /* @__PURE__ */ Object.freeze({
      method: "daemon.status.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "daemon.crashReport.list": /* @__PURE__ */ Object.freeze({
      method: "daemon.crashReport.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
