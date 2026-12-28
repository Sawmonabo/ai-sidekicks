// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Backups of what the person would lose with the disk: where they stand, starting one now, the events a run records, and each backup's manifest.

import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { DistroName } from "../place.js";
import type { ReleaseVersion, Sha256Hex } from "../release-manifest.js";

/** The default folder for backups inside the service's data folder. */
export const BACKUP_DEFAULT_FOLDER_NAME = "backups" as const;

/** Lists the configured backups or those in a chosen folder without opening the database. */
export const DATABASE_BACKUPS_MODE = ["database", "backups"] as const;

/** Restores one backup folder, or one id within a backups folder, with the service stopped. */
export const DATABASE_RESTORE_MODE = ["database", "restore"] as const;

/** Inspect a CLI generation before asking for confirmation. */
export const RESTORE_SELECT = "select" as const;

/** Verify a listed generation before stopping the service. */
export const RESTORE_CHECK = "check" as const;

/** Apply the selected backup under the data-folder lock. */
export const RESTORE_APPLY = "apply" as const;

/** Read the committed event after a lost reply. */
export const RESTORE_RECEIPT = "receipt" as const;

/** The restore result for a part kept because its distribution is missing. */
export const BACKUP_MISSING_DISTRIBUTION_MESSAGE =
  "Restored, except {sessions} in {distro}, which is not on this computer." as const;

/** The longest backup id or computer name accepted, in code points. */
export const BACKUP_LABEL_MAX_LEN = 256 as const;

/**
 * One backup's id, minted by the service when it writes the backup. Opaque to every client.
 */
export type BackupId = string & { readonly __brand: "BackupId" };
/**
 * How the last run ended. A failed run keeps the backups already there.
 */
export type BackupLastRun =
  | {
      outcome: "completed";
      /**
       * The recorded event for this particular run.
       */
      eventId: string;
      /**
       * When it ended.
       */
      finishedAt: WireInstant;
      /**
       * The generation written by this run, even after a clock change.
       */
      backupId: BackupId;
      /**
       * Its recorded size, even if the selected folder has changed.
       */
      totalBytes: number;
      /**
       * Only a failed run has a reason.
       */
      message?: never;
    }
  | {
      outcome: "failed";
      /**
       * The recorded event for this particular run.
       */
      eventId: string;
      /**
       * When it ended.
       */
      finishedAt: WireInstant;
      /**
       * The cause, in the service's own words.
       */
      message: string;
      /**
       * No size was recorded.
       */
      totalBytes?: never;
      /**
       * A failed run selects no generation.
       */
      backupId?: never;
    };
/**
 * Whether the selected folder can be listed now, independent of how a previous run ended.
 */
export type BackupLocation =
  | {
      status: "available";
      /**
       * The measured contents.
       */
      listing: BackupFolder;
    }
  | {
      status: "unavailable";
      /**
       * No list is safe to use.
       */
      listing?: never;
    };

/**
 * What a backup records about itself: when it was taken, the app and service versions that wrote
 * it, its size and the computer that wrote it. On a Windows computer it also names each WSL 2
 * distribution whose part it holds, so a restore writes each part back into the distribution of
 * that name and keeps a part whose distribution is not on the computer.
 */
export interface BackupManifest {
  /**
   * The backup.
   */
  backupId: BackupId;
  /**
   * When it was taken.
   */
  takenAt: WireInstant;
  /**
   * The app version that wrote it.
   */
  appVersion: ReleaseVersion;
  /**
   * The service version that wrote it.
   */
  serviceVersion: ReleaseVersion;
  /**
   * Its size in bytes.
   */
  totalBytes: number;
  /**
   * The computer that wrote it.
   */
  computerName: string;
  /**
   * The WSL 2 distributions whose parts it holds, by name; absent where it holds none.
   *
   * @minItems 1
   */
  distributionParts?: [DistroName, ...DistroName[]];
}
/**
 * One backup in the folder, as `Restore…` lists it.
 */
export interface BackupListEntry {
  /**
   * Binds confirmation to this generation, its manifest, parent and shared mirror.
   */
  source: Sha256Hex;
  /**
   * The backup.
   */
  backupId: BackupId;
  /**
   * When it was taken.
   */
  takenAt: WireInstant;
  /**
   * Its size in bytes.
   */
  totalBytes: number;
  /**
   * The app version that wrote it.
   */
  appVersion: ReleaseVersion;
  /**
   * The computer that wrote it.
   */
  computerName: string;
}
/**
 * The backups available to restore even when the service cannot open the database.
 */
export interface OfflineBackupListing {
  /**
   * The chosen folder or the default.
   */
  folder: string;
  /**
   * The backups whose manifests could be read, newest first.
   */
  backups: BackupListEntry[];
}
/**
 * The selected folder and everything available to restore there.
 */
export interface BackupFolder {
  /**
   * The folder.
   */
  folder: string;
  /**
   * Whether the folder sits on the service's own disk.
   */
  folderOnServiceDisk: boolean;
  /**
   * The folder's total size in bytes.
   */
  totalBytes: number;
  /**
   * Every backup in the folder, newest first.
   */
  backups: BackupListEntry[];
}
/**
 * The current folder and the last recorded run. A folder read failure leaves
 * the run's outcome available, including a failure to read the settings file.
 */
export interface DaemonBackupReadResponse {
  /**
   * Whether a backup can be selected from the configured folder.
   */
  location: BackupLocation;
  /**
   * The last run, or `null` before the first.
   */
  lastRun: BackupLastRun | null;
}
/**
 * `daemon.backup.completed`: a run wrote a backup.
 */
export interface DaemonBackupCompletedPayload {
  /**
   * The backup.
   */
  backupId: BackupId;
  /**
   * Its size in bytes.
   */
  totalBytes: number;
}
/**
 * `daemon.backup.failed`: a run did not finish, in the service's own words.
 */
export interface DaemonBackupFailedPayload {
  /**
   * The cause.
   */
  message: string;
}
/**
 * One WSL 2 distribution's part a restore kept in the backup, because no distribution of that
 * name is on this computer, with how many sessions it holds.
 */
export interface BackupKeptDistributionPart {
  /**
   * The distribution, by name.
   */
  distro: DistroName;
  /**
   * How many sessions the part holds.
   */
  sessionCount: number;
}
/**
 * `daemon.backup.restored`: the service started again from a backup, naming each distribution part
 * it kept in the backup.
 */
export interface DaemonBackupRestoredPayload {
  /**
   * The backup.
   */
  backupId: BackupId;
  /**
   * The distribution parts kept in the backup; absent where every part was written back.
   *
   * @minItems 1
   */
  keptDistributionParts?: [BackupKeptDistributionPart, ...BackupKeptDistributionPart[]];
}

export {
  validateBackupId,
  validateBackupKeptDistributionPart,
  validateBackupListEntry,
  validateDaemonBackupCompletedPayload,
  validateDaemonBackupFailedPayload,
  validateDaemonBackupRestoredPayload,
} from "../checks/daemon/backup.js";

/** The methods of {@link DAEMON_BACKUP_METHOD_DESCRIPTORS}, each with its kind. */
export interface DaemonBackupMethodDescriptors {
  readonly "daemon.backup.read": {
    readonly method: "daemon.backup.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "daemon.backup.subscribe": {
    readonly method: "daemon.backup.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "daemon.backup.start": {
    readonly method: "daemon.backup.start";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link DAEMON_BACKUP_METHOD_DESCRIPTORS}. */
export interface DaemonBackupMethodTypes {
  readonly "daemon.backup.read": {
    readonly params: EmptyPayload;
    readonly result: DaemonBackupReadResponse;
  };
  readonly "daemon.backup.subscribe": {
    readonly params: EmptyPayload;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: EmptyPayload;
  };
  readonly "daemon.backup.start": { readonly params: EmptyPayload; readonly result: EmptyPayload };
}
/** The backup methods. A run started now reports its end through the `daemon.backup.*` events. */
export const DAEMON_BACKUP_METHOD_DESCRIPTORS: DaemonBackupMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "daemon.backup.read": /* @__PURE__ */ Object.freeze({
      method: "daemon.backup.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "daemon.backup.subscribe": /* @__PURE__ */ Object.freeze({
      method: "daemon.backup.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "daemon.backup.start": /* @__PURE__ */ Object.freeze({
      method: "daemon.backup.start",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
