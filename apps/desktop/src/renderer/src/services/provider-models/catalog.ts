// The driver catalog, read for the provider, model and effort pickers and, with no session, for the
// settings rows that pick or name a model. What each driver declares beside its models (its
// built-in tools, its one speed list) is its section in the service's provider list, which the
// provider store keeps current; this read holds only the models.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import type { Clock } from "#renderer/lib/clock.js";
import {
  modelAccountRequirement,
  type DriverCatalogReading,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { callDaemon, unwrapDaemonReply } from "../daemon/reply.js";
import { type PlatformBridge } from "../platform/bridge.js";

/**
 * The driver catalog of one session, whose own provider the service lists first, or with no
 * session each installed provider's models read once on its current account. Login failures
 * wait for the account registry to change. Other partial failures retry on the usual schedule.
 */
export function createDriverCatalogRead(
  bridge: PlatformBridge,
  clock: Clock,
  sessionId?: SessionId,
): PushDrivenRead<DriverCatalogReading> {
  return new PushDrivenRead<DriverCatalogReading>({
    clock,
    origin: DRIVER_CATALOG_ORIGIN,
    read: async (signal: AbortSignal) => {
      const modelsReply = await callDaemon(
        bridge,
        "provider.model.list",
        sessionId === undefined ? {} : { sessionId },
        { signal },
      );
      return { models: unwrapDaemonReply(modelsReply) };
    },
    // The holder subscribes to account changes. Models have no separate notification stream.
    subscribe: () => () => undefined,
    shouldRetryFailedReads: true,
    isPartlyFailed: (reading) =>
      reading.models.providers.some(
        ({ failure }) => failure !== undefined && modelAccountRequirement(failure) === undefined,
      ),
  });
}

/** Names the driver catalog read in a refusal. */
const DRIVER_CATALOG_ORIGIN = "driver-catalog";
