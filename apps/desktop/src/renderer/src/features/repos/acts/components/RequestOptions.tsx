import { useId, useState } from "react";
import type { RequestFields } from "../hooks/useShipDraft.js";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { BasePicker } from "./BasePicker.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Each list can be retried without disturbing the text or any existing selection. */
export function RequestOptions({
  bridge,
  sessionId,
  repoMountId,
  fields: { options, reviewerInput, labelInput },
  change,
}: {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly repoMountId: RepoMountId;
  readonly fields: RequestFields;
  readonly change: (fields: Partial<RequestFields>) => void;
}): React.JSX.Element {
  const reviewers = useChoices(
    bridge,
    sessionId,
    "reviewers",
    (signal) => callDaemon(bridge, "git.reviewer.list", { sessionId }, { signal }),
    (value) => value.reviewers.map((item) => item.login),
  );
  const labels = useChoices(
    bridge,
    sessionId,
    "labels",
    (signal) => callDaemon(bridge, "git.label.list", { sessionId }, { signal }),
    (value) => value.labels.map((item) => item.name),
  );
  return (
    <>
      <div className="meridian-ship__line">
        <BasePicker
          base={options.base}
          bridge={bridge}
          repoMountId={repoMountId}
          change={(base) => change({ options: { ...options, base } })}
        />
        <label>
          <input
            type="checkbox"
            checked={options.draft}
            onChange={(event) =>
              change({ options: { ...options, draft: event.currentTarget.checked } })
            }
          />{" "}
          Open as draft
        </label>
      </div>
      <Selections
        label="Reviewers"
        choices={reviewers.choices}
        selected={options.reviewers}
        typed={reviewerInput}
        type={(reviewerInput) => change({ reviewerInput })}
        change={(reviewers) => change({ options: { ...options, reviewers }, reviewerInput: "" })}
      />
      {reviewers.failure}
      <Selections
        label="Labels"
        choices={labels.choices}
        selected={options.labels}
        typed={labelInput}
        type={(labelInput) => change({ labelInput })}
        change={(labels) => change({ options: { ...options, labels }, labelInput: "" })}
      />
      {labels.failure}
    </>
  );
}

function useChoices<T>(
  bridge: PlatformBridge,
  id: string,
  name: string,
  read: (signal: AbortSignal) => Promise<DaemonReply<T>>,
  names: (value: T) => string[],
) {
  const [revision, refresh] = useState(0);
  const { value } = useSubjectRead<DaemonReply<T>, DaemonReply<T> | undefined>(
    bridge,
    id,
    (_key, signal) => read(signal),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );
  return {
    choices: value?.status === "served" ? names(value.value) : undefined,
    failure:
      value?.status === "refused" ? (
        <div className="meridian-ship__line">
          Couldn't load {name}
          <TryAgainButton onPress={() => refresh((current) => current + 1)} />
        </div>
      ) : null,
  };
}

function Selections({
  label,
  choices,
  selected,
  typed,
  type,
  change,
}: {
  readonly label: string;
  readonly choices: readonly string[] | undefined;
  readonly selected: readonly string[];
  readonly typed: string;
  readonly type: (text: string) => void;
  readonly change: (next: string[]) => void;
}): React.JSX.Element {
  const list = useId();
  function add(value: string): void {
    const item = value.trim();
    if (item !== "" && !selected.includes(item)) change([...selected, item]);
    else if (typed) type("");
  }
  return (
    <div className="meridian-ship__line">
      <label className="meridian-form__field">
        {label}
        <input
          className="meridian-form__input"
          list={list}
          value={typed}
          onChange={(event) => type(event.currentTarget.value)}
          onBlur={() => add(typed)}
          onKeyDown={(event) => {
            if (event.nativeEvent.isComposing) return;
            if (event.key === "Enter") {
              event.preventDefault();
              add(typed);
            } else if (event.key === "Backspace" && typed === "") change(selected.slice(0, -1));
          }}
        />
      </label>
      <datalist id={list}>
        {choices
          ?.filter((item) => !selected.includes(item))
          .map((item) => (
            <option key={item} value={item} />
          ))}
      </datalist>
      {selected.map((item) => (
        <button
          type="button"
          className="meridian-clickable-word"
          aria-label={`Remove ${item}`}
          key={item}
          onClick={() => change(selected.filter((value) => value !== item))}
        >
          {item} ×
        </button>
      ))}
    </div>
  );
}
