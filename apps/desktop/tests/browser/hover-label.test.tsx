// Verify that a hover label reached by keyboard can be read and dismissed, that a pointer-only
// label leaves Escape to Find, and that a touch hold does not activate its control.

import { act, cleanup, isInaccessible, render, waitFor } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { userEvent } from "vitest/browser";

import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WindowHoverLabel } from "#renderer/components/HoverLabel/WindowHoverLabel.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { FindBox } from "#renderer/components/FindBox/FindBox.js";
import { registerTranscriptCommands } from "#renderer/features/transcript/contributions/commands.js";
import { commandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { useFindKeybindings } from "#renderer/registries/keybindings/hooks/useFindKeybindings.js";
import { findInTranscript } from "#renderer/features/transcript/find/matcher.js";

afterEach(() => {
  cleanup();
});

it("shows on keyboard focus and lets the next Escape reach the page", async () => {
  let pageEscapes = 0;
  const { getByRole } = render(
    <div
      style={{ display: "flex", flexDirection: "column", gap: "64px", padding: "64px" }}
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          pageEscapes += 1;
        }
      }}
    >
      <button type="button">Before</button>
      <HoverLabel text="Color scheme" textRole="name">
        <button type="button">◐</button>
      </HoverLabel>
      <button type="button">After</button>
      <WindowHoverLabel />
    </div>,
  );
  const control = getByRole("button", { name: "Color scheme" });

  act(() => {
    getByRole("button", { name: "Before" }).focus();
  });
  await act(async () => {
    await userEvent.tab();
  });
  expect(document.activeElement).toBe(control);
  await waitFor(() => {
    expect(shownLabel()?.textContent).toBe("Color scheme");
  });
  // The words are the control's name already, so the drawn label is never read a second time.
  expect(isInaccessible(shownLabel()!)).toBe(true);
  // A press on the label leaves focus on the control.
  await act(async () => {
    await userEvent.click(shownLabel()!);
  });
  expect(document.activeElement).toBe(control);

  // Dispatched by hand so its return value says whether the default survived.
  let isDefaultKept = true;
  act(() => {
    isDefaultKept = control.dispatchEvent(
      new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }),
    );
  });
  await waitFor(() => {
    expect(shownLabel()).toBeNull();
  });
  expect(document.activeElement).toBe(control);
  expect(pageEscapes, "the Escape that put the label away reached the page").toBe(0);
  expect(isDefaultKept, "the Escape that put the label away kept its default").toBe(false);
  // The next Escape is the page's.
  await act(async () => {
    await userEvent.keyboard("{Escape}");
  });
  expect(pageEscapes).toBe(1);
});

it("closes the Find field and a label the pointer alone opened on one Escape", async () => {
  registerTranscriptCommands(commandContributionRegistry);
  let closeCount = 0;
  const { getByRole } = render(
    <LiveAnnouncerProvider>
      <div style={{ display: "flex", flexDirection: "column", gap: "64px", padding: "64px" }}>
        <TestFindBox
          onClose={() => {
            closeCount += 1;
          }}
        />
        <HoverLabel text="Label A" textRole="description">
          <button type="button">A</button>
        </HoverLabel>
        <WindowHoverLabel />
      </div>
    </LiveAnnouncerProvider>,
  );
  const field = getByRole("searchbox");
  act(() => {
    field.focus();
  });
  await act(async () => {
    await userEvent.hover(getByRole("button", { name: "A" }));
  });
  await waitFor(() => {
    expect(shownLabel()?.textContent).toBe("Label A");
  });
  expect(document.activeElement).toBe(field);

  await act(async () => {
    await userEvent.keyboard("{Escape}");
  });

  await waitFor(() => {
    expect(shownLabel()).toBeNull();
  });
  expect(closeCount, "the Escape that put the hovered label away left Find open").toBe(1);
});

it("opens a grayed control's label on a press and a live one's on a held touch, running neither", async () => {
  let grayedPresses = 0;
  let livePresses = 0;
  const { getByRole } = render(
    <div style={{ display: "flex", gap: "64px", padding: "64px" }}>
      <HoverLabel text="Reload this page" textRole="description">
        <button
          type="button"
          onClick={() => {
            livePresses += 1;
          }}
        >
          Reload
        </button>
      </HoverLabel>
      <HoverLabel text="No earlier page to go back to" textRole="description">
        <button
          type="button"
          aria-disabled="true"
          onClick={() => {
            grayedPresses += 1;
          }}
        >
          Back
        </button>
      </HoverLabel>
      <WindowHoverLabel />
    </div>,
  );
  const grayed = getByRole("button", { name: "Back" });
  // A press with no hover before it, as a tap lands, so only the press can open the label.
  act(() => {
    grayed.click();
  });
  await waitFor(() => {
    expect(shownLabel()?.textContent).toBe("No earlier page to go back to");
  });
  await act(async () => {
    grayed.focus();
    await userEvent.keyboard("{Enter}");
    await userEvent.keyboard(" ");
  });
  expect(grayedPresses, "a press on the grayed control reached it").toBe(0);

  const live = getByRole("button", { name: "Reload" });
  // A touch held still past the hold, then lifted: the label opens and the lift runs nothing.
  await act(async () => {
    touch(live, "pointerdown");
    await new Promise((resolve) => setTimeout(resolve, HOLD_WAIT_MS));
    touch(live, "pointerup");
    live.click();
  });
  await waitFor(() => {
    expect(shownLabel()?.textContent).toBe("Reload this page");
  });
  expect(livePresses, "the lift that ended the hold ran the control").toBe(0);
  // A quick tap on the same control still acts.
  act(() => {
    touch(live, "pointerdown");
    touch(live, "pointerup");
    live.click();
  });
  expect(livePresses).toBe(1);
});

/** Longer than the hold that opens a label on a touch held still. */
const HOLD_WAIT_MS = 700;

// A touch on the middle of `element`, as the browser raises it, with no hover before it.
function touch(element: HTMLElement, type: "pointerdown" | "pointerup"): void {
  const box = element.getBoundingClientRect();
  element.dispatchEvent(
    new PointerEvent(type, {
      pointerType: "touch",
      bubbles: true,
      cancelable: true,
      clientX: box.left + box.width / 2,
      clientY: box.top + box.height / 2,
    }),
  );
}

function shownLabel(): HTMLElement | null {
  return document.querySelector<HTMLElement>(".meridian-hover-label");
}

function TestFindBox(props: { readonly onClose: () => void }): React.JSX.Element {
  const onStep = (): void => undefined;
  const onKeyDown = useFindKeybindings(onStep, props.onClose);
  return (
    <FindBox
      query=""
      result={findInTranscript([], "", new Map(), new Set())}
      areRowsShown
      currentMatchIndex={-1}
      openRequestCount={1}
      onKeyDown={onKeyDown}
      onQueryChange={() => undefined}
      onStep={onStep}
      onClose={props.onClose}
    />
  );
}
