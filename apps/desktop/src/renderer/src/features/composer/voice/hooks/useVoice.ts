import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import type { VoiceKind } from "@ai-sidekicks/contracts/voice";
import { useSyncExternalStore } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useKeyBoundValue } from "#renderer/hooks/useKeyBoundValue.js";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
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
  accountId: ProviderAccountId | undefined;
  active: boolean;
} {
  const { value, subscribe } = useKeyBoundValue(voices, bridge, start);
  const state = useSyncExternalStore(subscribe, () => value?.snapshot());
  const { settings, snapshot } = useMachineSettings(bridge);
  const agents = useSessionAgentList(agentListFeedFor(bridge), sessionId);
  const lead = findSessionLead(agents)?.binding;
  const provider = useProviderSections().find((section) => section.provider === lead?.providerName);
  const kind = value?.kindFor(sessionId);
  return {
    state,
    value,
    ready: snapshot.reading !== undefined,
    mode: settings.voice.mode,
    kind: kind && provider?.voiceKinds.includes(kind) ? kind : undefined,
    provider,
    accountId: lead?.providerAccountId ?? undefined,
    active: kind !== undefined,
  };
}

function start(controller: VoiceController): void {
  controller.start();
}
