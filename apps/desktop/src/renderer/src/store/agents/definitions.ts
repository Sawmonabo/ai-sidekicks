import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import { createContext } from "react";
import type {
  AgentDefinitionListEntry,
  AgentDefinitionListResponse,
  AgentListedProviderBinding,
} from "@ai-sidekicks/contracts/agent/definition";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { compareCodeUnits } from "#renderer/lib/compare-code-units.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { SharedFeeds, type Feed } from "../shared-feed.js";
import { DurableViewState } from "../persistence/durable-view-state.js";
import type { UiStateStore } from "../persistence/ui-state-store.js";

/** A shared source of complete definition snapshots. */
export type AgentDefinitionFeed = Feed<Delivery>;

/** An unopened inventory is distinct from an empty or refused one. */
export type AgentDefinitions = Delivery | { readonly status: "reading" };

/** Preview only the chosen provider's own account and model, leaving unconfigured rows blank. */
export function listedBinding(
  entry: AgentDefinitionListEntry,
  provider: string,
): AgentListedProviderBinding | undefined {
  const bindings = entry.bindings;
  return bindings.default.providerName === provider
    ? bindings.default
    : bindings.overrides.find((binding) => binding.providerName === provider);
}

/** Source failures affect the whole definition. A provider error affects only its binding. */
export function definitionLoadError(
  entry: AgentDefinitionListEntry,
  target: string | undefined = entry.bindings.default.providerName,
): AgentDefinitionListEntry["loadErrors"][number] | undefined {
  return (
    entry.loadErrors.find((error) => error.sourceUnavailable) ??
    entry.loadErrors.find((error) => error.provider === target)
  );
}

/** A registry delivery replaces definitions, workflow counts and last use together. */
type Delivery =
  | ({ readonly status: "served" } & AgentDefinitionListResponse)
  | { readonly status: "failed"; readonly refusal: Refusal; readonly retryStanding: RetryStanding };

/** Keep one registry per bridge while any library or chooser is mounted. */
export const agentDefinitions: SharedFeeds<Delivery, AgentDefinitions> = new SharedFeeds<
  Delivery,
  AgentDefinitions
>({
  initial: { status: "reading" },
  open: () => (_state, frame) => frame,
});

type Ordering = DurableViewState<{ readonly lastUsed: boolean }>;

/** The ordering shared by the library and its consumers in every window. */
export const DefinitionOrderContext: React.Context<Ordering | undefined> = createContext<
  Ordering | undefined
>(undefined);

/** Keep only the ordering choice on this device, never a name or an id. */
export function definitionOrder(store: UiStateStore): Ordering {
  return new DurableViewState({
    store,
    key: "agent-definition-order",
    valueClass: "preference",
    initial: { lastUsed: false },
    narrow: (raw) =>
      typeof raw === "object" &&
      raw !== null &&
      "lastUsed" in raw &&
      typeof raw.lastUsed === "boolean"
        ? { lastUsed: raw.lastUsed }
        : undefined,
  });
}

/** Most recent first when chosen, never used last. Opaque ids break ties between like names. */
export function projectDefinitionRows(
  list: AgentDefinitionListResponse,
  lastUsed: boolean,
): AgentDefinitionListEntry[] {
  const collator = new Intl.Collator();
  const used =
    lastUsed && list.lastUsedAt !== undefined
      ? new Map(
          Object.entries(list.lastUsedAt).map(([id, instant]) => [id, parseInstant(instant ?? "")]),
        )
      : undefined;
  return list.definitions.toSorted((left, right) => {
    if (used !== undefined) {
      const a = used.get(left.definitionId),
        b = used.get(right.definitionId);
      if (a !== b) {
        if (a === undefined) return 1;
        if (b === undefined) return -1;
        const difference = compareInstants(a, b, "newest-first");
        if (difference !== 0) return difference;
      }
    }
    return (
      collator.compare(left.name, right.name) ||
      compareCodeUnits(left.definitionId, right.definitionId)
    );
  });
}
