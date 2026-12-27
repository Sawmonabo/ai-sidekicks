import { useSyncExternalStore } from "react";
import { backupRecovery } from "../../controls.js";
import type {
  BackupListEntry,
  DaemonBackupRestoredPayload,
} from "@ai-sidekicks/contracts/daemon/backup";

import { Emitter } from "#renderer/lib/emitter.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { BridgeFeeds } from "#renderer/services/daemon/bridge-feeds.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { FilePathRef } from "#shared/preload-api.js";

type RestoreState =
  | { readonly kind: "idle" }
  | { readonly kind: "restoring" }
  | { readonly kind: "failed"; readonly refusal: Refusal }
  | { readonly kind: "restored"; readonly result: DaemonBackupRestoredPayload };

// A service stop unmounts Runtime's connected subtree while the restore is still running.
class BackupRestore {
  readonly #changes = new Emitter<void>("backup restore");
  readonly #bridge: PlatformBridge;
  #state: RestoreState = { kind: "idle" };

  public readonly snapshot = (): RestoreState => this.#state;
  public readonly subscribe = (listener: () => void): (() => void) =>
    this.#changes.subscribe(listener);

  public constructor(bridge: PlatformBridge) {
    this.#bridge = bridge;
  }

  public dismiss(): void {
    if (this.#state.kind !== "restoring") this.#publish({ kind: "idle" });
  }

  public async restore(
    backup: BackupListEntry,
    folder: FilePathRef | null | undefined,
  ): Promise<DaemonBackupRestoredPayload | undefined> {
    const recovery = backupRecovery(this.#bridge.daemon);
    if (!recovery || this.#state.kind === "restoring") return undefined;
    this.#publish({ kind: "restoring" });
    let result: DaemonBackupRestoredPayload;
    try {
      result = await recovery.restore(backup, folder);
    } catch (error) {
      this.#publish({ kind: "failed", refusal: normalizeWireRejection("backup-restore", error) });
      return undefined;
    }
    this.#publish({ kind: "restored", result });
    return result;
  }

  #publish(state: RestoreState): void {
    this.#state = state;
    this.#changes.emit();
  }
}

const restores = new BridgeFeeds((bridge) => new BackupRestore(bridge));

/** Keep one restore and its outcome through disconnects, navigation and startup recovery. */
export function useRestoreBackup(bridge: PlatformBridge): {
  readonly operation: BackupRestore;
  readonly state: RestoreState;
} {
  const operation = restores.feedFor(bridge);
  const state = useSyncExternalStore(operation.subscribe, operation.snapshot);
  return { operation, state };
}
