import { useId, type ReactNode } from "react";
import { DEFAULT_WORKFLOW_LISTENER_PORT } from "@ai-sidekicks/contracts/daemon/config";
import type { WorkflowWebhookListenerReadResponse } from "@ai-sidekicks/contracts/workflow/definition/builder";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { PreferenceRow } from "../../components/PreferenceRow.js";
import { RUNTIME_CONTROLS } from "./controls.js";
import type { RuntimeConfig } from "./hooks/useRuntimeResource.js";
import { useWorkflowPort } from "./hooks/useWorkflowPort.js";

/** Edits the loopback port shared by webhook triggers and reports the actual bind result. */
export function WorkflowPort({ config }: { readonly config: RuntimeConfig }): ReactNode {
  const field = useWorkflowPort(config);
  const { listener, refusal, retry } = field.status;
  const id = useId();
  const issue = useId();
  const committed = listener?.port ?? config.value?.workflowListenerPort;
  const message = field.isInvalid
    ? "That is not a port number."
    : !field.failure && field.draft === undefined && listener
      ? portIssue(listener)
      : undefined;

  return (
    <section className="meridian-settings-page__block">
      <PreferenceRow
        control={RUNTIME_CONTROLS.workflowPort}
        controlElementId={id}
        descriptionLines={[
          "A workflow started by a web request listens here. Changing the port changes every one of those addresses.",
        ]}
        changedFromDefault={
          committed === undefined || committed === DEFAULT_WORKFLOW_LISTENER_PORT
            ? undefined
            : { defaultDescription: `${DEFAULT_WORKFLOW_LISTENER_PORT} by default` }
        }
        renderControl={(help) => (
          <div className="meridian-settings-row__limit">
            <input
              className="meridian-form__input"
              id={id}
              type="number"
              inputMode="numeric"
              aria-describedby={message ? [help, issue].join(" ") : help}
              aria-invalid={field.isInvalid}
              min={1}
              max={65535}
              step={1}
              required
              disabled={field.disabled}
              value={field.value}
              onChange={(event) => field.edit(event.currentTarget.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  if (field.draft === undefined) field.commit(event.currentTarget);
                  else event.currentTarget.blur();
                } else if (event.key === "Escape") {
                  event.preventDefault();
                  field.edit();
                }
              }}
              onBlur={(event) => {
                if (field.draft !== undefined) field.commit(event.currentTarget);
              }}
            />
          </div>
        )}
      />
      {message && (
        <AnnouncedLine
          element="p"
          id={issue}
          className="meridian-settings-page__state meridian-settings-page__state--failed"
          words={message}
          politeness="assertive"
        />
      )}
      {field.failure && (
        <InlineRefusal
          code={field.failure.code}
          detail={refusedActWords("change port", field.failure)}
          isQuiet={!field.retrySave}
          attempt={field.failure}
          onTryAgain={field.retrySave}
        />
      )}
      {refusal && (
        <InlineRefusal
          isQuiet
          code={refusal.code}
          detail="Couldn't load webhook status"
          onTryAgain={retry}
        />
      )}
    </section>
  );
}

function portIssue(listener: WorkflowWebhookListenerReadResponse): string | undefined {
  switch (listener.state) {
    case "listening":
      return undefined;
    case "portTaken":
      return `Port ${listener.port} is already taken, so nothing is listening. Pick another port.`;
    case "unavailable":
      return `Couldn't listen on port ${listener.port}. Pick another port.`;
  }
}
