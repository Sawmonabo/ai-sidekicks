import type { ProviderPromptOrigin } from "@ai-sidekicks/contracts/provider/driver/commands";
import type { SessionServerPrompt } from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useCallback, useEffect, useRef, useState } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Read a selected prompt only after its inputs are known, without sending a message. */
export function ServerPrompt(props: {
  readonly sessionId: SessionId;
  readonly bridge: PlatformBridge;
  readonly prompt: SessionServerPrompt;
  readonly origin: ProviderPromptOrigin;
  readonly insert: (text: string) => void;
  readonly cancel: () => void;
}): React.JSX.Element {
  const { sessionId, bridge, prompt, origin, insert, cancel } = props;
  const [failure, setFailure] = useState<Refusal>();
  const [busy, setBusy] = useState(false);
  const active = useRef<AbortController | undefined>(undefined);
  const read = useCallback(
    async (values: Record<string, string>) => {
      active.current?.abort();
      const request = new AbortController();
      active.current = request;
      setBusy(true);
      setFailure(undefined);
      const result = await callDaemon(
        bridge,
        "session.mcpPrompt.read",
        {
          sessionId,
          origin,
          serverName: prompt.serverName,
          name: prompt.name,
          arguments: values,
        },
        { signal: request.signal },
      );
      if (request.signal.aborted) return;
      setBusy(false);
      if (result.status === "refused") setFailure(result.refusal);
      else insert(result.value.text);
    },
    [bridge, sessionId, prompt, origin, insert],
  );
  useEffect(() => {
    if (prompt.arguments.length === 0) void read({});
    return () => active.current?.abort();
  }, [prompt, read]);
  return (
    <form
      className="meridian-command-discovery"
      onSubmit={(event) => {
        event.preventDefault();
        const values = Object.fromEntries(
          [...new FormData(event.currentTarget).entries()].filter(
            (pair): pair is [string, string] => typeof pair[1] === "string" && pair[1] !== "",
          ),
        );
        void read(values);
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.preventDefault();
          event.stopPropagation();
          cancel();
        }
      }}
    >
      <strong>{prompt.title ?? prompt.name}</strong>
      {prompt.arguments.map((argument) => (
        <label key={argument.name}>
          {argument.name}
          <input
            name={argument.name}
            placeholder={argument.description}
            required={argument.required}
            disabled={busy}
          />
        </label>
      ))}
      {failure === undefined ? null : <InlineRefusal {...failure} />}
      <div className="meridian-command-discovery__state">
        <button type="submit" disabled={busy} className="meridian-action-button">
          {failure === undefined ? "Insert prompt" : "Try again"}
        </button>
        <button type="button" onClick={cancel} className="meridian-disclosure-trigger">
          Cancel
        </button>
      </div>
    </form>
  );
}
