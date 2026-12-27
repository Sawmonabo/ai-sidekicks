import { useContext, useRef } from "react";
import type { RunSafetyBufferingUpdatedPayload } from "@ai-sidekicks/contracts/session/controls/events";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { ComposerLeadContext } from "#renderer/features/composer/chips/hooks/useComposerLead.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { modelForBinding } from "#renderer/lib/provider-binding/driver-catalog.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { readTurnInput } from "#renderer/services/daemon/session/turn-input.js";
import type { RunControlCommandRun } from "../contributions/commands.js";
import { inFlightKeyFor } from "../keys.js";
import type { RunControlDispatchState } from "./useRunControlDispatch.js";

/** A question belongs to one live offer. The daemon checks the same turn again before stopping it. */
export function useFasterModelRetry({
  bridge,
  sessionStore,
  dispatchState,
  run,
  hold,
  beginFeedback,
}: Pick<ComposerProps, "bridge" | "sessionStore"> & {
  readonly dispatchState: RunControlDispatchState;
  readonly run: RunControlCommandRun | undefined;
  readonly hold: RunSafetyBufferingUpdatedPayload | undefined;
  readonly beginFeedback: () => (failure: string) => void;
}): { readonly action?: React.JSX.Element; readonly confirmation?: React.JSX.Element } {
  const lead = useContext(ComposerLeadContext);
  const model = hold?.fasterModel;
  const key = hold && model && structuralKey([hold.runId, hold.turnId, model]);
  const active = useLatestRef(key);
  const { value: confirming, publish } = useSubjectScopedState<boolean>(bridge, key, () => false);
  const restore = useRef(false);
  if (!hold || !run || !model) return {};
  const busy = dispatchState.inFlightKeys.has(inFlightKeyFor(run, "fasterModelRetry"));
  if (!confirming)
    return {
      action: (
        <TryAgainButton
          word="Retry with a faster model"
          ref={(button) => {
            if (button && restore.current) {
              restore.current = false;
              button.focus();
            }
          }}
          description="If you'd rather not wait, retry with a faster model. It may be less capable of handling complex requests."
          disabled={busy}
          onPress={() => publish(true)}
        />
      ),
    };
  const name =
    modelForBinding(lead?.controls.catalog, lead?.lead?.binding.providerName, model, undefined)
      ?.name ?? model;
  const retry = (): void => {
    const admission = dispatchState.dispatch(run, "fasterModelRetry", async (dispatcher) => {
      const target = {
        runId: hold.runId,
        expectedRunVersion: dispatcher.comparandFor(run.runId, run.runVersion),
      };
      const input = await readTurnInput(bridge, sessionStore, target);
      if (active.current !== key) return;
      if (!input) throw new Error("The turn is no longer available.");
      const outcome = await dispatcher.retryWithFasterModel(target, hold.turnId, model);
      if (outcome.kind === "settled" && outcome.response.state === "failed") {
        // The intervention's own durable failure is the only transcript row.
        await sessionStore.composerRequests.returnToDraft(input);
        return;
      }
      return outcome;
    });
    if (!admission.admitted) return;
    publish(false);
    const report = beginFeedback();
    void admission.settled.catch((error: unknown) =>
      report(refusedActWords("retry with a faster model", coerceToRefusal(error, "run-control"))),
    );
  };
  return {
    confirmation: (
      <RetryQuestion
        name={name}
        retry={retry}
        cancel={() => {
          restore.current = true;
          publish(false);
        }}
      />
    ),
  };
}

function RetryQuestion({
  name,
  retry,
  cancel,
}: {
  readonly name: string;
  readonly retry: () => void;
  readonly cancel: () => void;
}): React.JSX.Element {
  const confirm = useInlineConfirm(cancel, "last-button");
  const question = `Stop and retry on ${name}?`;
  return (
    <div {...confirm} className="meridian-working-line" role="group" aria-label={question}>
      <span>{question}</span>
      <HoverLabel
        text="This will stop the current attempt and retry in a new thread. Any file changes or other actions already taken will remain."
        textRole="description"
      >
        <button type="button" className="meridian-clickable-word" onClick={retry}>
          Stop and retry
        </button>
      </HoverLabel>
      <button type="button" className="meridian-clickable-word" onClick={cancel}>
        Keep waiting
      </button>
    </div>
  );
}
