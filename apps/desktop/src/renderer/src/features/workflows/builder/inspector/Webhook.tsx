import { refusedActWords } from "#renderer/lib/code-words.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useState } from "react";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { ActionButton } from "../../components/ActionButton.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import { useWorkflowQuery } from "../../hooks/useWorkflowQuery.js";
import type { Inspection } from "./context.js";

/** One-time token delivery stays inside this panel, outside the document and its draft. */
export function Webhook({ inspection }: { readonly inspection: Inspection }): React.JSX.Element {
  const { saved, setting } = inspection.editing;
  const { bridge } = inspection.location.sources;
  const locale = useClockLocale();
  const [confirm, setConfirm] = useState(false);
  const [token, setToken] = useState<string>();
  const copy = useClipboardCopy(() => ({ text: token ?? "" }));
  const listener = useWorkflowQuery(bridge, "webhook-listener", async (signal) =>
    unwrapDaemonReply(await callDaemon(bridge, "workflow.webhookListener.read", {}, { signal })),
  );
  const rotate = useWorkflowCall(
    async (definitionId: NonNullable<typeof saved>["id"]) => {
      const result = await callDaemon(bridge, "workflow.webhookToken.rotate", { definitionId });
      if (result.status === "refused") return result;
      setToken(result.value.token);
      return { status: "served" as const, value: result.value.createdAt };
    },
    (created) => {
      setConfirm(false);
      setting({ webhookTokenCreatedAt: created });
    },
  );
  if (saved === undefined) return <small>Save the workflow to create its webhook token.</small>;
  const fire = saved.webhookLastFire;
  return (
    <fieldset>
      <legend>Webhook</legend>
      {listener.state.kind === "loaded" &&
        (listener.state.value.state === "portTaken" ? (
          <p role="alert">
            Port {listener.state.value.port} is taken. Choose another port in Settings.
          </p>
        ) : (
          <code>
            POST http://127.0.0.1:{listener.state.value.port}/hooks/{saved.id}
          </code>
        ))}
      {listener.state.kind === "failed" && (
        <p role="alert">
          {refusedActWords("read the webhook status", listener.state.refusal)}
          <ActionButton onClick={listener.retry}>Try again</ActionButton>
        </p>
      )}
      {fire !== undefined && (
        <small>
          Last fire · {formatZonedDateTime(fire.at, locale)} · {fire.outcome}
        </small>
      )}
      {saved.webhookTokenCreatedAt !== undefined && (
        <small>Token created {formatZonedDateTime(saved.webhookTokenCreatedAt, locale)}</small>
      )}
      {saved.webhookTokenLastUsedAt !== undefined && (
        <small>Last used {formatZonedDateTime(saved.webhookTokenLastUsedAt, locale)}</small>
      )}
      {token !== undefined && (
        <div className="meridian-workflow-fields">
          Copy this bearer token now. It will only appear once.
          <input
            type="password"
            aria-label="Bearer token"
            value={token}
            readOnly
            onFocus={(event) => {
              event.target.select();
            }}
          />
          <CopyButton clipboardCopy={copy} label="Copy bearer token" />
          <ActionButton
            onClick={() => {
              setToken(undefined);
            }}
          >
            Done
          </ActionButton>
        </div>
      )}
      {confirm && (
        <p>
          The old token will stop working.{" "}
          <ActionButton
            onClick={() => {
              setConfirm(false);
            }}
          >
            Cancel
          </ActionButton>
        </p>
      )}
      <ActionButton
        disabled={rotate.state.kind === "sending"}
        onClick={() => {
          if (saved.webhookTokenCreatedAt !== undefined && !confirm) setConfirm(true);
          else rotate.take(saved.id);
        }}
      >
        {saved.webhookTokenCreatedAt === undefined ? "Create token" : "Rotate token"}
      </ActionButton>
      {rotate.state.kind === "refused" && (
        <p role="alert">{refusedActWords("rotate the token", rotate.state.refusal)}</p>
      )}
    </fieldset>
  );
}
