// The driver catalog, read for the provider, model and effort pickers and, with no session, for the
// settings rows that pick or name a model. What each driver declares beside its models (its
// built-in tools, its one speed list) is its section in the service's provider list, which the
// provider store keeps current; this read holds only the models.

import type {
  ProviderModelListRequest,
  ProviderReadFailure,
} from "@ai-sidekicks/contracts/provider/driver/methods";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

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
 * session each installed provider on its current account or one workflow payer. Login failures
 * wait for the account registry to change. Other partial failures retry on the usual schedule.
 */
export function createDriverCatalogRead(
  bridge: PlatformBridge,
  clock: Clock,
  scope: ProviderModelListRequest,
  immediateInitialSubscribe = false,
): PushDrivenRead<DriverCatalogReading> {
  // An automatic refresh can return the same partial refusal in a fresh object.
  // Keep its identity for announcements until the person asks to try again.
  let failures = new Map<ProviderId, ProviderReadFailure>();
  return new PushDrivenRead<DriverCatalogReading>({
    clock,
    immediateInitialSubscribe,
    origin: DRIVER_CATALOG_ORIGIN,
    read: async (signal, reasons) => {
      const modelsReply = await callDaemon(bridge, "provider.model.list", scope, { signal });
      const models = unwrapDaemonReply(modelsReply);
      const next = new Map<ProviderId, ProviderReadFailure>();
      const providers = models.providers.map((report) => {
        const { providerName, failure } = report;
        if (!failure) return report;
        const prior = failures.get(providerName);
        const explicit = reasons.includes("user-request") && !modelAccountRequirement(failure);
        const held =
          !explicit &&
          prior?.code === failure.code &&
          prior.providerFailureDetail === failure.providerFailureDetail
            ? prior
            : failure;
        next.set(providerName, held);
        return { providerName, failure: held };
      });
      if (!signal.aborted) failures = next;
      return { models: { ...models, providers } };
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
