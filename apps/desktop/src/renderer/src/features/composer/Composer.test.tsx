// The palette's `Run a workflow` over a line holding unsent words asks above the draft, and only
// the answer decides whether the words go: the composer draws the question, never drops it.

import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { commandRegistry } from "#renderer/registries/commands/registry.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { DraftStore } from "#renderer/store/drafts.js";
import { MAXIMUM_LIVE_DRAFT_COUNT } from "#renderer/store/persistence/caps.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { readComposerCommands } from "./command-list/registry-view.js";
import { WORKFLOW_COMMAND_ROOT } from "./command-list/workflow/grammar.js";
import { MessageComposer } from "./Composer.js";
import { EMPTY_SESSION_SCENARIO } from "#fixtures/scenarios/empty-session.js";
import { createFixture } from "#test/helpers/fixture/bridge.js";
import { openSessionStore } from "./draft-line/components/DraftLine.test-support.js";
import { SESSION_ID } from "./draft-line/send/router.test-support.js";
import { bridgeWrapper, withAnnouncer } from "#test/helpers/app/frame-fixtures.js";

const SESSION_ROUTE: AppRoute = { kind: "session", sessionId: SESSION_ID };

afterEach(() => {
  commandRegistry.unregister(WORKFLOW_COMMAND_ROOT);
});

function mountComposerLine(): HTMLTextAreaElement {
  const draftStore = new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT });
  const { bridge } = createFixture(EMPTY_SESSION_SCENARIO);
  const { container } = render(
    <MessageComposer
      sessionStore={openSessionStore()}
      bridge={bridge}
      draftStore={draftStore}
      frameStore={new WindowStore()}
      route={SESSION_ROUTE}
    />,
    { wrapper: withAnnouncer(bridgeWrapper(bridge)) },
  );
  const line = container.querySelector("textarea");
  if (!(line instanceof HTMLTextAreaElement)) {
    throw new Error("the composer drew no draft line");
  }
  return line;
}

describe("the palette's workflow entry over unsent words", () => {
  it("protects the text typed just before the command until replacement is confirmed", () => {
    const line = mountComposerLine();
    act(() => {
      fireEvent.change(line, { target: { value: "ship the parser fix" } });
      readComposerCommands(SESSION_ROUTE).invoke(WORKFLOW_COMMAND_ROOT);
    });
    const question = screen.getByRole("group", { name: "Replace the draft" });
    expect(line.value).toBe("ship the parser fix");
    fireEvent.click(within(question).getByRole("button", { name: "Cancel" }));
    expect(line.value).toBe("ship the parser fix");
    expect(screen.queryByRole("group", { name: "Replace the draft" })).toBeNull();

    act(() => {
      readComposerCommands(SESSION_ROUTE).invoke(WORKFLOW_COMMAND_ROOT);
    });
    const reopened = screen.getByRole("group", { name: "Replace the draft" });
    fireEvent.click(within(reopened).getByRole("button", { name: "Replace" }));
    expect(line.value).toBe("/workflow run ");
    expect(screen.queryByRole("group", { name: "Replace the draft" })).toBeNull();
  });
});
