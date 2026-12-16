import { useEffect, useId, useState } from "react";
import {
  CLOUD_ENVIRONMENT_LABEL_MAX_LEN,
  CLOUD_TASK_ATTEMPTS_MAX,
} from "@ai-sidekicks/contracts/cloud";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useLeadProviderName } from "#renderer/services/daemon/session/hooks/useLeadProviderName.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { CloudMessage, CloudSubmission } from "./hooks/useCloudMessage.js";
import "./CloudMessageOptions.css";

/** One cloud submission. Only providers that run attempts need an environment and a count. */
export function CloudMessageOptions(props: CloudMessageOptionsProps): React.JSX.Element {
  const { sessionStore, options, busy, cancel } = props;
  const provider = useLeadProviderName(sessionStore);
  return (
    <div className="meridian-cloud-options" aria-busy={busy}>
      <div className="meridian-cloud-options__line">
        <AnnouncedLine
          element="span"
          politeness="polite"
          words={
            provider === undefined
              ? "Next message runs in the cloud"
              : `Next message runs in ${provider}'s cloud`
          }
        />
        <button type="button" className="meridian-clickable-word" disabled={busy} onClick={cancel}>
          Cancel
        </button>
      </div>
      {options.kind === "task" ? <EnvironmentOptions {...props} /> : null}
      {props.hasFiles ? <div>Only the words go to the cloud. Files stay in the draft.</div> : null}
    </div>
  );
}

interface CloudMessageOptionsProps
  extends
    Pick<ComposerProps, "bridge" | "sessionStore">,
    Pick<CloudSubmission, "setOptions" | "cancel" | "busy"> {
  readonly options: CloudMessage;
  readonly hasFiles: boolean;
}

function EnvironmentOptions({
  sessionStore,
  bridge,
  options,
  setOptions,
  busy,
}: CloudMessageOptionsProps): React.JSX.Element {
  const labels = useId();
  const [choices, setChoices] = useState<readonly string[]>([]);
  const [failure, setFailure] = useState<string>();
  useEffect(() => {
    const controller = new AbortController();
    void callDaemon(
      bridge,
      "cloud.environment.list",
      {
        sessionId: heldIdAsWireId(sessionStore.sessionId),
      },
      { signal: controller.signal },
    ).then((reply) => {
      if (controller.signal.aborted) {
        return;
      }
      if (reply.status === "refused") {
        setFailure(reply.refusal.detail);
        return;
      }
      const { labels, projectLabel } = reply.value;
      setChoices(labels);
      if (projectLabel !== null) {
        setOptions((current) =>
          current?.kind === "task" && current.environment === undefined
            ? { ...current, environment: projectLabel }
            : current,
        );
      }
    });
    return () => controller.abort();
  }, [bridge, sessionStore, setOptions]);
  return (
    <div className="meridian-cloud-options__line">
      <label>
        Cloud environment{" "}
        <input
          type="text"
          list={labels}
          value={options.environment ?? ""}
          disabled={busy}
          maxLength={CLOUD_ENVIRONMENT_LABEL_MAX_LEN}
          onChange={(event) => setOptions({ ...options, environment: event.currentTarget.value })}
        />
        <datalist id={labels}>
          {choices.map((label) => (
            <option key={label} value={label} />
          ))}
        </datalist>
      </label>
      <label>
        Attempts{" "}
        <select
          value={options.attempts}
          disabled={busy}
          onChange={(event) =>
            setOptions({ ...options, attempts: Number(event.currentTarget.value) })
          }
        >
          {Array.from({ length: CLOUD_TASK_ATTEMPTS_MAX }, (_, index) => (
            <option key={index + 1} value={index + 1}>
              {index + 1}
            </option>
          ))}
        </select>
      </label>
      {failure === undefined ? null : (
        <AnnouncedLine element="div" politeness="assertive" words={failure} />
      )}
    </div>
  );
}
