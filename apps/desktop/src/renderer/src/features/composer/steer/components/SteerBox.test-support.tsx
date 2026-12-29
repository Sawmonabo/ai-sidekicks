// Shared scaffolding for the steer form suites: one form mounted for one child over stub
// calls.

import { useMemo, useState } from "react";
import { ComposerHeldDraft } from "../../held-draft/holder.js";
import { steerDraftKey } from "../../draft-line/draft-key.js";
import { act, render, within } from "@testing-library/react";
import type { AgentQueueItemCreateResponse } from "@ai-sidekicks/contracts/run/queue";
import { type RecordedDaemonCall } from "#test/helpers/fixture/bridge.js";
import { SteerBox } from "./SteerBox.js";
import { inertBridge } from "../../Composer.test-support.js";
import type { RunControlCalls } from "../../run/controls/services/dispatch.js";
import { SESSION_ID } from "../../run/controls/commands.test-support.js";
import { SessionStore } from "#renderer/store/session/store.js";
import { ManualClock } from "#renderer/lib/clock.js";
import { DraftStore } from "#renderer/store/drafts.js";
import { MAXIMUM_LIVE_DRAFT_COUNT } from "#renderer/store/persistence/caps.js";
import { useRunControlDispatch } from "../../run/controls/hooks/useRunControlDispatch.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";

/** The agent every mounted box steers. */
export const STEERED_AGENT_NAME = "builder";

/** The handle of the child every mounted box steers. */
export const STEERED_CHILD_HANDLE = "agent-builder-1";

/** What the stub answers one queued message with. */
export type ScriptedAnswer = () => unknown;

/** The daemon's answer to a child's steer: on the child's queue. */
export const QUEUED_STEER_RESPONSE = {
  queueItemId: "d5f2c3e4-6071-4182-ac93-1e4f50617283",
  state: "queued",
  createdAt: "2026-09-02T09:00:00.000Z",
} as AgentQueueItemCreateResponse;

/** The queued settlement every case that is not about settlement rides on. */
export const QUEUED_STEER: ScriptedAnswer = () => QUEUED_STEER_RESPONSE;

/**
 * The calls the run control dispatch is given, recording each steer into the case's own array.
 * Only `childSteer` answers; no case here presses pause, resume or interrupt.
 */
export function steerCalls(calls: RecordedDaemonCall[], answer: ScriptedAnswer): RunControlCalls {
  const unused = (): Promise<never> =>
    Promise.reject(new Error("the steer box calls only childSteer"));
  return {
    pause: unused,
    resume: unused,
    intervene: unused,
    childSteer: async (request) => {
      calls.push({ method: "agent.childRun.steer", params: request });
      return answer() as AgentQueueItemCreateResponse;
    },
  };
}

/**
 * The steer form for `childHandle` (by default the steered child) over a run control dispatch fed
 * by the stub calls.
 */
export function SteerBoxHarness(props: {
  readonly calls: RecordedDaemonCall[];
  readonly answer: ScriptedAnswer;
  readonly childHandle?: string;
}): React.JSX.Element {
  // Pinned: the dispatch state keys its holders on the bridge, so a rebuilt stub would be a
  // new transport every render.
  const [bridge] = useState(inertBridge);
  const [sessionStore] = useState(() => new SessionStore({ sessionId: SESSION_ID }));
  const [clock] = useState(() => new ManualClock(0));
  const [draftStore] = useState(
    () => new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT }),
  );
  const [runControlCalls] = useState(() => steerCalls(props.calls, props.answer));
  const dispatchState = useRunControlDispatch(bridge, runControlCalls);
  const childHandle = props.childHandle ?? STEERED_CHILD_HANDLE;
  const heldDraft = useMemo(
    () => new ComposerHeldDraft({ draftStore, draftKey: steerDraftKey(SESSION_ID, childHandle) }),
    [childHandle, draftStore],
  );
  return (
    <SteerBox
      canSteer
      bridge={bridge}
      heldDraft={heldDraft}
      sessionStore={sessionStore}
      clock={clock}
      childHandle={childHandle}
      agentName={STEERED_AGENT_NAME}
      dispatcher={dispatchState.dispatcher}
      draftStore={draftStore}
    />
  );
}

/** Render the harness with the case's answer, returning what it recorded. */
export function renderSteerBox(answer: ScriptedAnswer = QUEUED_STEER): {
  container: HTMLElement;
  calls: RecordedDaemonCall[];
} {
  const calls: RecordedDaemonCall[] = [];
  const { container } = render(<SteerBoxHarness calls={calls} answer={answer} />, {
    wrapper: LiveAnnouncerProvider,
  });
  return { container, calls };
}

/** The box's text field, found by the name it is drawn under. */
export function steerField(container: HTMLElement): HTMLElement {
  return within(container).getByRole("textbox", { name: `Steer ${STEERED_AGENT_NAME}` });
}

/** The steer box's body text; throws if the box drew no body field. */
export function bodyValue(container: HTMLElement): string {
  const body = steerField(container);
  if (!(body instanceof HTMLTextAreaElement)) {
    throw new Error("the composer drew no body field");
  }
  return body.value;
}

/** Types into a field through the native setter so React sees the input event. */
export function typeInto(element: Element | null, value: string): void {
  if (!(element instanceof HTMLInputElement) && !(element instanceof HTMLTextAreaElement)) {
    throw new Error("the composer drew no field to type into");
  }
  act(() => {
    const setter = Object.getOwnPropertyDescriptor(
      element instanceof HTMLInputElement
        ? HTMLInputElement.prototype
        : HTMLTextAreaElement.prototype,
      "value",
    )?.set;
    setter?.call(element, value);
    element.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

/**
 * Presses confirm. Awaited because a confirm that reaches the wire settles after the click
 * returns; an unawaited act() would leave that update outside React's boundary.
 */
export async function submit(container: HTMLElement): Promise<void> {
  const confirm = within(container).getByRole("button", { name: "Send" });
  await act(async () => {
    confirm.click();
  });
}
