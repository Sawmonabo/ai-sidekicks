import type { GitCommitMessageGenerateResponse } from "@ai-sidekicks/contracts/git/local";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { ActController } from "../controller.js";
import { useActController } from "./useActController.js";

/** Fill the open form once per press. A request uses the base selected in that form. */
export function useGenerateText(
  bridge: PlatformBridge,
  sessionId: SessionId,
  base: string | undefined,
): {
  readonly isGenerating: boolean;
  readonly failure: string | undefined;
  readonly generate: (apply: (text: GitCommitMessageGenerateResponse) => void) => void;
} {
  const { controller, reading } = useActController(
    bridge,
    sessionId,
    () => new GenerateController({ label: "Git text generation" }),
  );
  return {
    isGenerating: reading.status === "sending",
    failure:
      reading.status === "refused"
        ? (reading.refusal.providerFailureDetail ?? reading.refusal.detail)
        : undefined,
    generate: (apply) => {
      void controller.act(
        async () => {
          const { signal } = controller;
          if (base === undefined)
            return unwrapDaemonReply(
              await callDaemon(bridge, "git.commitMessage.generate", { sessionId }, { signal }),
            );
          const { title, description, unreadPaths } = unwrapDaemonReply(
            await callDaemon(
              bridge,
              "git.changeRequest.text.generate",
              { sessionId, base },
              { signal },
            ),
          );
          return { subject: title, body: description, unreadPaths };
        },
        (text) => {
          if (!controller.isDisposed) apply(text);
          return { status: "generated" };
        },
      );
    },
  };
}

class GenerateController extends ActController<{ readonly status: "generated" }> {
  readonly #cancel = new AbortController();

  public get signal(): AbortSignal {
    return this.#cancel.signal;
  }

  public override dispose(): void {
    super.dispose();
    this.#cancel.abort();
  }
}
