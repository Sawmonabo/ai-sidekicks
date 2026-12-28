import { useEffect, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { WorkspaceTransferFile } from "@ai-sidekicks/contracts/repo/transfer";
import type {
  SessionTransferMode,
  SessionTransferStartRequest,
} from "@ai-sidekicks/contracts/session/transfer";
import {
  BridgeFeeds,
  machineSource,
  type MachineSource,
} from "#renderer/services/daemon/bridge-feeds.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

interface TransferIntent {
  readonly mode: SessionTransferMode;
  readonly chosen: MachineEntry["machineId"] | undefined;
  readonly include?: boolean;
  readonly selected?: ReadonlySet<WorkspaceTransferFile["path"]>;
  readonly mount?: SessionTransferStartRequest["repoMountId"];
  /** null follows the provider. An account id is always a deliberate pin. */
  readonly account?: SessionTransferStartRequest["accountId"] | null;
}

interface Setup {
  readonly sessionId: SessionId;
  readonly intent: TransferIntent;
}

const setups = new BridgeFeeds<{ pending?: Setup }, MachineSource>(() => ({}));

/** Keep choices through reconnect. Only a trip to setup survives leaving the source.
 * Never retain an offer, credentials or a start request. */
export function useTransferIntent(
  bridge: PlatformBridge,
  sessionId: SessionId,
  destinations: readonly MachineEntry[],
): {
  readonly intent: TransferIntent;
  readonly change: (intent: TransferIntent) => void;
  readonly prepare: (target: SetupTarget) => void;
} {
  const setup = setups.feedFor(machineSource(bridge));
  const [intent, change] = useState<TransferIntent>(() =>
    setup.pending?.sessionId === sessionId
      ? setup.pending.intent
      : {
          mode: "move",
          chosen: destinations.length === 1 ? destinations[0]?.machineId : undefined,
        },
  );
  useEffect(() => {
    if (setup.pending?.sessionId === sessionId) delete setup.pending;
  }, [setup, sessionId]);
  function prepare(target: SetupTarget): void {
    if (!intent.chosen || !bridge.machines) return;
    setup.pending = { sessionId, intent };
    bridge.machines.openOn(
      intent.chosen,
      target === "newSession" ? { kind: "newSession" } : { kind: "settings", page: "providers" },
    );
  }
  return { intent, change, prepare };
}

type SetupTarget = "newSession" | "providers";
