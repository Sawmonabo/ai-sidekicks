import { useEffect, useId, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import {
  type CloudEnvironment,
  CLOUD_ENVIRONMENT_LABEL_MAX_LEN,
  CLOUD_TASK_ATTEMPTS_MAX,
} from "@ai-sidekicks/contracts/cloud";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { historicalProviderName } from "#renderer/store/providers/name.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { CloudMessage, CloudSubmission } from "./hooks/useCloudMessage.js";
import "./CloudMessageOptions.css";

/** One cloud submission. Only providers that run attempts need an environment and a count. */
export function CloudMessageOptions(props: CloudMessageOptionsProps): React.JSX.Element {
  const { options, busy, cancel } = props;
  const provider = historicalProviderName(useProviderSections(), options.target.provider);
  return (
    <div className="meridian-cloud-options" aria-busy={busy}>
      <div className="meridian-cloud-options__line">
        <AnnouncedLine
          element="span"
          politeness="polite"
          words={`Next message runs in ${provider}'s cloud`}
        />
        <button type="button" className="meridian-clickable-word" disabled={busy} onClick={cancel}>
          Cancel
        </button>
      </div>
      {options.target.kind === "task" ? <EnvironmentOptions {...props} /> : null}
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

// A datalist returns its displayed value. Use the native id when one label would
// otherwise select two different environments.
function environmentChoices(
  environments: readonly CloudEnvironment[],
): ReadonlyMap<string, CloudEnvironment> {
  const ids = new Map<string, Set<string>>();
  for (const { label, id } of environments) {
    if (id === undefined) continue;
    const matching = ids.get(label) ?? new Set<string>();
    matching.add(id);
    ids.set(label, matching);
  }
  const choices = new Map<string, CloudEnvironment>();
  for (const entry of environments) {
    const matches = ids.get(entry.label)?.size ?? 0;
    if (entry.id === undefined && matches > 0) continue;
    choices.set(matches > 1 && entry.id !== undefined ? entry.id : entry.label, entry);
  }
  return choices;
}

function choiceValue(
  choices: ReadonlyMap<string, CloudEnvironment>,
  choice: CloudEnvironment,
): string {
  return choice.id !== undefined && choices.get(choice.label)?.id !== choice.id
    ? choice.id
    : choice.label;
}

function EnvironmentOptions({
  sessionStore,
  bridge,
  options,
  setOptions,
  busy,
}: CloudMessageOptionsProps): React.JSX.Element {
  const labels = useId();
  const [choices, setChoices] = useState<ReadonlyMap<string, CloudEnvironment>>(new Map());
  const [failure, setFailure] = useState<string>();
  useEffect(() => {
    const controller = new AbortController();
    void callDaemon(
      bridge,
      "cloud.environment.list",
      {
        sessionId: heldIdAsWireId<SessionId>(sessionStore.sessionId),
        target: options.target,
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
      const { environments, projectEnvironment } = reply.value;
      setChoices(environmentChoices(environments));
      if (projectEnvironment !== null) {
        setOptions((current) =>
          current?.target === options.target && current.environment === undefined
            ? { ...current, environment: projectEnvironment }
            : current,
        );
      }
    });
    return () => controller.abort();
  }, [bridge, options.target, sessionStore, setOptions]);
  return (
    <div className="meridian-cloud-options__line">
      <label>
        Cloud environment{" "}
        <input
          type="text"
          list={labels}
          value={options.environment === undefined ? "" : choiceValue(choices, options.environment)}
          disabled={busy}
          maxLength={CLOUD_ENVIRONMENT_LABEL_MAX_LEN}
          onChange={(event) => {
            const label = event.currentTarget.value;
            setOptions({ ...options, environment: choices.get(label) ?? { label } });
          }}
        />
        <datalist id={labels}>
          {Array.from(choices, ([value, choice]) => (
            <option key={value} value={value} label={choice.label} />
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
