import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderCommandBinding } from "@ai-sidekicks/contracts/provider/driver/commands";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionProviderCommandList } from "@ai-sidekicks/contracts/session/controls/methods";
import { SESSION_PROVIDER_COMMAND_STREAM } from "#shared/daemon/streams.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import {
  bridgeAnswering,
  withDaemonSubscribe,
  type RecordedDaemonCall,
} from "#test/helpers/fixture/bridge.js";
import { WAITING_FOR_INPUT_SCENARIO } from "#fixtures/scenarios/waiting-for-input.js";

const LEAD_BINDING: ProviderCommandBinding = {
  providerName: "claude" as ProviderId,
  providerAccountId: "pa-0001" as ProviderAccountId,
};

/** Record calls alongside the subscription that delivers idle and live commands. */
export function recordingBridge(recorded: RecordedDaemonCall[]): PlatformBridge {
  const { bridge } = bridgeAnswering((call, forward) => {
    recorded.push({ method: call.method, params: call.params });
    return forward();
  }, WAITING_FOR_INPUT_SCENARIO);
  return withDaemonSubscribe(bridge, (pass, deliver, params, _end, event) => {
    if (event !== SESSION_PROVIDER_COMMAND_STREAM) return pass();
    recorded.push({ method: event, params });
    const { sessionId } = params as { sessionId: SessionId };
    let open = true;
    queueMicrotask(() => {
      if (open)
        deliver({
          sessionId,
          skillsUseSlash: true,
          serverPrompts: [],
          commands: [
            {
              name: "compact",
              kind: "command",
              description: "Compact the conversation context.",
              binding: LEAD_BINDING,
            },
            {
              name: "init",
              kind: "command",
              description: "Write a memory file for this project.",
              binding: LEAD_BINDING,
            },
            {
              name: "review",
              kind: "command",
              scope: "project",
              enabled: true,
              binding: LEAD_BINDING,
            },
          ],
        } satisfies SessionProviderCommandList);
    });
    return () => {
      open = false;
    };
  });
}

/** The subscriptions among recorded calls. */
export function enumerationCalls(
  recorded: readonly RecordedDaemonCall[],
): readonly RecordedDaemonCall[] {
  return recorded.filter((entry) => entry.method === SESSION_PROVIDER_COMMAND_STREAM);
}
