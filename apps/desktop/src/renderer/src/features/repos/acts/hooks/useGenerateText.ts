import type {
  GitChangeRequestTextGenerateResponse,
  GitCommitMessageGenerateResponse,
} from "@ai-sidekicks/contracts/git/local";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { ActController } from "../controller.js";
import { useActController } from "./useActController.js";

/** Fill the open Git form once for this press, dropping a reply after a close or session change. */
export function useGenerateText(bridge: PlatformBridge, sessionId: string): GenerateText {
  const { controller, reading } = useActController(
    bridge,
    sessionId,
    () => new GenerateController({ label: "Git text generation" }),
  );
  const request = { sessionId: sessionId as SessionId };
  return {
    isGenerating: reading.status === "sending",
    failure:
      reading.status === "refused"
        ? (reading.refusal.providerFailureDetail ?? reading.refusal.detail)
        : undefined,
    unreadPaths: reading.status === "generated" ? reading.unreadPaths : [],
    generateCommit: (apply) => {
      controller.generate(
        async (signal) =>
          unwrapDaemonReply(
            await callDaemon(bridge, "git.commitMessage.generate", request, { signal }),
          ),
        apply,
      );
    },
    generateChangeRequest: (apply) => {
      controller.generate(
        async (signal) =>
          unwrapDaemonReply(
            await callDaemon(bridge, "git.changeRequest.text.generate", request, { signal }),
          ),
        apply,
      );
    },
  };
}

interface Generated {
  readonly status: "generated";
  readonly unreadPaths: readonly string[];
}

interface GenerateText {
  readonly isGenerating: boolean;
  readonly failure: string | undefined;
  readonly unreadPaths: readonly string[];
  readonly generateCommit: (onGenerated: (text: GitCommitMessageGenerateResponse) => void) => void;
  readonly generateChangeRequest: (
    onGenerated: (text: GitChangeRequestTextGenerateResponse) => void,
  ) => void;
}

class GenerateController extends ActController<Generated> {
  readonly #cancel = new AbortController();

  public override dispose(): void {
    super.dispose();
    this.#cancel.abort();
  }

  public generate<Text extends Pick<Generated, "unreadPaths">>(
    request: (signal: AbortSignal) => Promise<Text>,
    apply: (text: Text) => void,
  ): void {
    void this.act(
      () => request(this.#cancel.signal),
      (text) => {
        if (!this.isDisposed) apply(text);
        return { status: "generated", unreadPaths: text.unreadPaths };
      },
    );
  }
}
