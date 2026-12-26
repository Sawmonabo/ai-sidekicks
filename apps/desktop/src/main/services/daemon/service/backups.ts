// Only the service program reads a backup. Listing reads the manifests without opening the
// database. Restoring takes its lock and writes the receipt into the replacement store.

import { type ChildProcess, execFile } from "node:child_process";

import {
  DATABASE_BACKUPS_MODE,
  DATABASE_RESTORE_MODE,
  type BackupId,
  type DaemonBackupRestoredPayload,
  type OfflineBackupListing,
} from "@ai-sidekicks/contracts/daemon/backup";
import { ISOLATED_HOME_OPTION } from "@ai-sidekicks/contracts/daemon/lifecycle";
import { MAX_MESSAGE_BYTES } from "@ai-sidekicks/contracts/jsonrpc/framing";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";

import { DaemonRefusal } from "../client/process.js";
import type { ServiceProgram } from "./program.js";
import type { IsolatedService } from "./start.js";

/** The two offline operations the supervisor can run against this installation's store. */
export interface OfflineBackups {
  list(folder?: string, signal?: AbortSignal): Promise<OfflineBackupListing>;
  restore(folder: string, backupId: BackupId): Promise<DaemonBackupRestoredPayload>;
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
  return {
    list: (folder, signal) => {
      // Allow startup and output delivery around the service's bounded folder read.
      const deadline = AbortSignal.timeout(15_000);
      return run<OfflineBackupListing>(
        folder === undefined ? DATABASE_BACKUPS_MODE : [...DATABASE_BACKUPS_MODE, folder],
        signal === undefined ? deadline : AbortSignal.any([signal, deadline]),
      );
    },
    restore: (folder, backupId) =>
      run<DaemonBackupRestoredPayload>([...DATABASE_RESTORE_MODE, folder, backupId]),
  };
}
