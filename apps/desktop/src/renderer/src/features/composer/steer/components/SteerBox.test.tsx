// The steer form: a body typed for one child is never sent to or cleared by another, each steer
// leaves the box at its press and reaches the child's queue in press order, a refused steer's words
// come back, and it reaches the child's queue as typed.

import { useLayoutEffect } from "react";
import { act, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import {
  QUEUED_STEER,
  QUEUED_STEER_RESPONSE,
  bodyValue,
  renderSteerBox,
  STEERED_AGENT_NAME,
  STEERED_CHILD_HANDLE,
  SteerBoxHarness,
  steerField,
  submit,
  typeInto,
} from "./SteerBox.test-support.js";
import { SESSION_ID } from "../../run/controls/commands.test-support.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";

describe("the form is keyed by the child it steers", () => {
  /** A second child of the same session, which the box can be turned to. */
  const OTHER_CHILD_HANDLE = "agent-reviewer-2";

  /**
   * What the DOM held at commit time, read in a layout effect: the frame is written and no
   * passive effect has run, so this is what a person could see and press before any reset
   * done in `useEffect`.
   */
  function CommitProbe(props: { readonly record: (body: string) => void }): null {
    const { record } = props;
    useLayoutEffect(() => {
      const body = screen.queryByRole("textbox", { name: `Steer ${STEERED_AGENT_NAME}` });
      record(body instanceof HTMLTextAreaElement ? body.value : "<the form drew no body>");
    });
    return null;
  }

  /** The unkeyed box over a child the case can change, so its own reset has to hold. */
  function TargetSwitchHarness(props: {
    readonly childHandle: string;
    readonly onCommit?: (body: string) => void;
  }): React.JSX.Element {
    const { onCommit } = props;
    return (
      <>
        <SteerBoxHarness calls={[]} answer={QUEUED_STEER} childHandle={props.childHandle} />
        {onCommit === undefined ? null : <CommitProbe record={onCommit} />}
      </>
    );
  }

  it("shows the new child's own empty form in the commit that re-addresses", async () => {
    // The commit itself, not the settled state after it: a reset done in a passive effect is
    // one commit late, and a submit in that commit would send one child's text to the other.
    const committed: string[] = [];
    const { container, rerender } = render(
      <TargetSwitchHarness
        childHandle={STEERED_CHILD_HANDLE}
        onCommit={(body) => committed.push(body)}
      />,
      { wrapper: LiveAnnouncerProvider },
    );
    typeInto(steerField(container), "stop and re-read the diff");
    expect(bodyValue(container)).toBe("stop and re-read the diff");

    committed.length = 0;
    await act(async () => {
      rerender(
        <TargetSwitchHarness
          childHandle={OTHER_CHILD_HANDLE}
          onCommit={(body) => committed.push(body)}
        />,
      );
    });
    expect(committed[0]).toBe("");
    rerender(<TargetSwitchHarness childHandle={STEERED_CHILD_HANDLE} />);
    expect(bodyValue(container)).toBe("stop and re-read the diff");
  });

  it("negative control: a re-render for the same child keeps what was typed", () => {
    // Without this the case above would pass over a form that cleared itself every render.
    const { container, rerender } = render(
      <TargetSwitchHarness childHandle={STEERED_CHILD_HANDLE} />,
      { wrapper: LiveAnnouncerProvider },
    );
    typeInto(steerField(container), "stop and re-read the diff");
    act(() => {
      rerender(<TargetSwitchHarness childHandle={STEERED_CHILD_HANDLE} />);
    });
    expect(bodyValue(container)).toBe("stop and re-read the diff");
  });
});

describe("each steer leaves the box at its press", () => {
  it("sends a second steer pressed before the first lands, after it, emptying the box each time", async () => {
    // A latch on the child's steer refused the second press and kept its words in the box.
    let releaseFirst: (answer: unknown) => void = () => undefined;
    let answers = 0;
    const { container, calls } = renderSteerBox(() => {
      answers += 1;
      return answers === 1
        ? new Promise((resolve) => {
            releaseFirst = resolve;
          })
        : QUEUED_STEER_RESPONSE;
    });
    typeInto(steerField(container), "stop editing that file");
    await submit(container);
    expect(bodyValue(container)).toBe("");
    typeInto(steerField(container), "and the test file");
    await submit(container);
    expect(bodyValue(container)).toBe("");
    // The second leaves once the first has settled, so the queue takes them in press order.
    expect(calls).toHaveLength(1);

    await act(async () => {
      releaseFirst(QUEUED_STEER_RESPONSE);
      await crossMacrotaskBoundary();
    });
    expect(calls).toHaveLength(2);
    expect(calls[0]?.params).toMatchObject({ content: "stop editing that file" });
    expect(calls[1]?.params).toMatchObject({ content: "and the test file" });
  });
});

describe("a steer the service refuses outright", () => {
  it("puts its words back and reads Send failed with the code's words", async () => {
    const refusal = {
      code: "agent.childRun.controlRefused",
      message: "The child has ended.",
    };
    const { container } = renderSteerBox(vi.fn().mockRejectedValue(refusal));
    typeInto(steerField(container), "stop editing that file");
    await submit(container);
    await act(async () => {
      await crossMacrotaskBoundary();
    });
    expect(bodyValue(container)).toBe("stop editing that file");
    const line = container.querySelector(".meridian-refusal")?.textContent;
    expect(line).toContain("Send failed · Sidekick child run control refused");
    expect(line).not.toContain("The child has ended.");
  });
});

describe("what reaches the wire", () => {
  it("sends a typed steer to the child byte-identical, in the run's session", async () => {
    // A trim before the wire would cost a pasted block the shape that was the reason for
    // pasting it.
    const indented = "  if (ready) {\n    ship();\n  }\n\n";
    const { container, calls } = renderSteerBox();
    typeInto(steerField(container), indented);
    await submit(container);
    expect(calls).toHaveLength(1);
    expect(calls[0]?.method).toBe("agent.childRun.steer");
    expect(calls[0]?.params).toMatchObject({
      sessionId: SESSION_ID,
      childHandle: STEERED_CHILD_HANDLE,
      content: indented,
    });
  });
});
