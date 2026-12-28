import type {
  ProviderWorkspaceEmailOutcome,
  ProviderWorkspaceEmailRequest,
} from "@ai-sidekicks/contracts/provider/account/methods";
import { useRef, useState } from "react";

import { callDaemon } from "../../daemon/reply.js";
import { usePlatformBridge } from "../../platform/hooks/usePlatformBridge.js";

/** An email is sent only by a deliberate press, never a refresh or automatic retry. */
export function useWorkspaceNudge(request: ProviderWorkspaceEmailRequest): {
  readonly state: NudgeState;
  readonly send: () => Promise<void>;
} {
  const bridge = usePlatformBridge();
  const busy = useRef(false);
  const [state, setState] = useState<NudgeState>("ready");
  async function send(): Promise<void> {
    if (busy.current) return;
    busy.current = true;
    setState("sending");
    const reply = await callDaemon(bridge, "provider.account.workspace.notify", request);
    if (reply.status === "refused") {
      busy.current = false;
      setState("failed");
      return;
    }
    setState(reply.value.outcome);
  }
  return { state, send };
}

type NudgeState = "ready" | "sending" | "failed" | ProviderWorkspaceEmailOutcome["outcome"];
