// Only the service program reads a backup. Listing reads the manifests without opening the
// database. Restoring takes its lock and writes the receipt into the replacement store.

import { type ChildProcess, execFile } from "node:child_process";
import { randomUUID } from "node:crypto";

import {
  DATABASE_BACKUPS_MODE,
  DATABASE_RESTORE_MODE,
  RESTORE_APPLY,
  RESTORE_CHECK,
  RESTORE_RECEIPT,
  validateBackupListEntry,
  validateDaemonBackupRestoredPayload,
  type BackupListEntry,
  type DaemonBackupRestoredPayload,
  type OfflineBackupListing,
} from "@ai-sidekicks/contracts/daemon/backup";
import { ISOLATED_HOME_OPTION } from "@ai-sidekicks/contracts/daemon/lifecycle";
import { MAX_MESSAGE_BYTES } from "@ai-sidekicks/contracts/jsonrpc/framing";
import { JsonRpcErrorCode } from "@ai-sidekicks/contracts/jsonrpc/error-code";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";

import { DaemonRefusal, type ClientHelperProcess } from "../client/process.js";
import type { ServiceProgram } from "./program.js";
import type { IsolatedService } from "./start.js";

/** The offline operations the supervisor can run against this installation's store. */
export interface OfflineBackups {
  list(folder?: string, signal?: AbortSignal): Promise<OfflineBackupListing>;
  check(folder: string, backup: BackupListEntry): Promise<void>;
  restore(folder: string, backup: BackupListEntry): Promise<DaemonBackupRestoredPayload>;
}

/** Run the same program and use the same home as a supervised start, including private test homes. */
export function offlineBackups(
  program: ServiceProgram,
  isolated: IsolatedService | undefined,
): OfflineBackups {
  const environment = isolated?.environment ?? process.env;
  const prefix =
    isolated === undefined ? program.args : [...program.args, ISOLATED_HOME_OPTION, isolated.home];
  // Count a listing until the child closes, even if its caller has already abandoned it.
  const listings = new Set<ChildProcess>();
  function run<T>(words: readonly string[], listing?: AbortSignal): Promise<T> {
    return new Promise((resolve, reject) => {
      if (listing !== undefined) {
        listing.throwIfAborted();
        if (listings.size >= 4) throw new Error("Too many backup folders are being read");
      }
      // A refusal exits with a failure code and still answers on stdout.
      const child = execFile(
        program.command,
        [...prefix, ...words],
        {
          env: environment,
          encoding: "utf8",
          windowsHide: true,
          maxBuffer: MAX_MESSAGE_BYTES,
          ...(listing !== undefined && { signal: listing, killSignal: "SIGKILL" as const }),
        },
        (failure, output) => {
          if (output.length === 0) {
            reject(failure ?? new Error("The background service did not answer."));
            return;
          }
          try {
            const reply = JSON.parse(output) as { result: T } | { error: JsonRpcError };
            if ("error" in reply) {
              if (typeof reply.error.code !== "number" || typeof reply.error.message !== "string") {
                throw new Error("The service returned an unreadable refusal.");
              }
              reject(new DaemonRefusal(reply.error));
            } else if (failure !== null) {
              reject(failure);
            } else {
              resolve(reply.result);
            }
          } catch (error) {
            reject(
              new Error("The background service's answer could not be read.", { cause: error }),
            );
          }
        },
      );
      if (listing !== undefined) {
        listings.add(child);
        child.once("close", () => listings.delete(child));
      }
      child.stdin?.end();
    });
  }
  // A mode's internal error carries a message without domain refusal fields.
  // Keep that message on the error channel, separate from lost child output.
  async function restoreReply<T>(operation: Promise<T>): Promise<T> {
    try {
      return await operation;
    } catch (error) {
      if (error instanceof DaemonRefusal && error.refusal.code === JsonRpcErrorCode.InternalError) {
        throw new Error(error.refusal.message, { cause: error });
      }
      throw error;
    }
  }

  return {
    list: (folder, signal) => {
      // Allow startup and output delivery around the service's bounded folder read.
      const deadline = AbortSignal.timeout(15_000);
      return run<OfflineBackupListing>(
        folder === undefined ? DATABASE_BACKUPS_MODE : [...DATABASE_BACKUPS_MODE, folder],
        signal === undefined ? deadline : AbortSignal.any([signal, deadline]),
      );
    },
    check: async (folder, backup) => {
      const entry = await restoreReply(
        run([...DATABASE_RESTORE_MODE, RESTORE_CHECK, folder, backup.backupId, backup.source]),
      );
      if (
        !validateBackupListEntry(entry) ||
        entry.backupId !== backup.backupId ||
        entry.source !== backup.source
      ) {
        throw new Error("The selected backup could not be verified.");
      }
    },
    restore: async (folder, backup) => {
      const request = randomUUID();
      const read = async (args: readonly string[]): Promise<DaemonBackupRestoredPayload> => {
        const payload = await run([...DATABASE_RESTORE_MODE, ...args]);
        if (!validateDaemonBackupRestoredPayload(payload) || payload.backupId !== backup.backupId) {
          throw new Error("The restore result could not be confirmed.");
        }
        return payload;
      };
      return restoreReply(
        read([RESTORE_APPLY, request, folder, backup.backupId, backup.source]).catch(
          (error: unknown) => {
            if (error instanceof DaemonRefusal) throw error;
            // The mode may have committed before stdout closed. Never replay a replacement.
            return read([RESTORE_RECEIPT, request]);
          },
        ),
      );
    },
  };
}

/** Keep live listing on the connected service, which chooses its configured folder. */
export async function serviceBackupList(
  helper: Pick<ClientHelperProcess, "call">,
): Promise<OfflineBackupListing> {
  const { location } = await helper.call("daemon.backup.read", {});
  if (location.status === "unavailable") throw new Error("Couldn't read the backup folder");
  const { folder, backups } = location.listing;
  return { folder, backups };
}

/** Restore only the selected listing on the original service, or offline if it
 * was selected offline. A later Stop always wins over the implicit restart. */
export async function restoreListedBackup(
  {
    helper,
    backups,
  }: {
    readonly helper: Pick<ClientHelperProcess, "wasStopped">;
    readonly backups: Pick<OfflineBackups, "check" | "restore">;
  },
  backup: BackupListEntry,
  restore: {
    list: () => Promise<OfflineBackupListing>;
    stop?: (() => Promise<void>) | undefined;
    isCurrent: () => boolean;
    quitting: () => boolean;
  },
): Promise<DaemonBackupRestoredPayload> {
  if (!restore.stop) await helper.wasStopped(true);
  const listing = await restore.list();
  const matches = listing.backups.filter((entry) => entry.backupId === backup.backupId);
  if (matches.length !== 1 || matches[0]?.source !== backup.source) {
    throw new Error("The selected backup changed. Choose it again.");
  }
  if (restore.stop) await backups.check(listing.folder, backup);
  if ((restore.stop && (await helper.wasStopped())) || restore.quitting() || !restore.isCurrent()) {
    throw new Error("The background service changed while reading the backup. Try again.");
  }
  await restore.stop?.();
  if (restore.quitting()) throw new Error("The app is quitting.");
  if ((await helper.wasStopped()) || restore.quitting()) {
    throw new Error("The background service stopped before the restore.");
  }
  return backups.restore(listing.folder, backup);
}
