import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { ProviderAccount } from "@ai-sidekicks/contracts/provider/account/record";
import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import type { VoiceBinding, VoiceKind } from "@ai-sidekicks/contracts/voice";
import { useMemo, useSyncExternalStore } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useKeyBoundValue } from "#renderer/hooks/useKeyBoundValue.js";
import { accountIdentity } from "#renderer/lib/provider-accounts/listing.js";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  useProviderAccountRead,
  type ProviderAccountReadHold,
} from "#renderer/services/provider-accounts/hooks/useProviderAccountRead.js";
import { voices, type VoiceController } from "#renderer/services/voice/controller.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { findSessionLead } from "#renderer/store/agents/list.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";

/** The active session, mode and lead binding for this composer's speech controls. */
export function useVoice(
  bridge: PlatformBridge,
  sessionId: SessionId,
): {
  state: ReturnType<VoiceController["snapshot"]> | undefined;
  value: VoiceController | undefined;
  ready: boolean;
  mode: VoiceMode;
  kind: VoiceKind | undefined;
  provider: ProviderSection | undefined;
  account: ProviderAccount | undefined;
  registryFailure: ProviderAccountReadHold["failure"];
  binding: VoiceBinding | undefined;
  resolving: boolean;
  active: boolean;
} {
  const { value, subscribe } = useKeyBoundValue(voices, bridge, start);
  const state = useSyncExternalStore(subscribe, () => value?.snapshot());
  const { settings, snapshot } = useMachineSettings(bridge);
  const agents = useSessionAgentList(agentListFeedFor(bridge), sessionId);
  const lead = findSessionLead(agents)?.binding;
  const provider = useProviderSections().find((section) => section.provider === lead?.providerName);
  const kind = value?.kindFor(sessionId);
  const offered = kind && provider?.voiceKinds.includes(kind) ? kind : undefined;
  const reason = state?.notice?.sessionId === sessionId ? state.notice.value.reason : undefined;
  const registry = useProviderAccountRead(
    bridge,
    useClock(),
    kind !== undefined || reason === "notEntitled" || reason === "signInRefused",
  );
  const accounts =
    registry.state.kind === "loaded" ? registry.state.value : registry.state.lastRegistry;
  const identity =
    lead && accounts
      ? accountIdentity(accounts, lead).find((row) => row.provider === lead.providerName)
      : undefined;
  const { provider: providerId, accountId, credentialGeneration } = identity ?? {};
  const pinned = typeof lead?.providerAccountId === "string";
  // Only a continuously confirmed sign-in may carry an operation through a list refresh.
  const continuing =
    accountId === undefined ? undefined : registry.state.continuingAccounts?.get(accountId);
  const confirmed =
    registry.state.kind === "loaded" ||
    continuing === "default" ||
    (pinned && continuing === "pinned");
  const needsBinding =
    confirmed && (offered !== undefined || reason === "notEntitled" || reason === "signInRefused");
  const binding = useMemo<VoiceBinding | undefined>(
    () =>
      needsBinding &&
      providerId !== undefined &&
      accountId !== undefined &&
      credentialGeneration !== undefined
        ? { provider: providerId, accountId, credentialGeneration, pinned }
        : undefined,
    [needsBinding, providerId, accountId, credentialGeneration, pinned],
  );
  return {
    state,
    value,
    ready: offered !== undefined && snapshot.reading !== undefined && binding !== undefined,
    mode: settings.voice.mode,
    kind: offered,
    resolving: agents.status === "reading" || (registry.state.kind === "not-loaded" && !confirmed),
    provider,
    account: binding
      ? accounts?.accounts.find((entry) => entry.accountId === binding.accountId)
      : undefined,
    binding,
    registryFailure: registry.failure,
    active: kind !== undefined,
  };
}

function start(controller: VoiceController): void {
  controller.start();
}
