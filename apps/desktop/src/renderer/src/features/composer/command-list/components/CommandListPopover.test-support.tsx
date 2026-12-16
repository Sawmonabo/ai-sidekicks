// Shared scaffolding for the command list suites: one real composer over the real store, fed
// the composer scenario's beats through the registered run projectors.

import { START_OF_LOG_POSITION } from "@ai-sidekicks/contracts/session/id";
import { act, fireEvent, render } from "@testing-library/react";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { WAITING_FOR_INPUT_SCENARIO } from "#fixtures/scenarios/waiting-for-input.js";
import { RUN_LIFECYCLE_PROJECTORS } from "#renderer/store/session/events/run/lifecycle-projector.js";
import { MAXIMUM_LIVE_DRAFT_COUNT } from "#renderer/store/persistence/caps.js";
import { DraftStore } from "#renderer/store/drafts.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { SessionStore } from "#renderer/store/session/store.js";
import { type ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import { MessageComposer } from "../../Composer.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { PlatformBridgeProvider } from "#renderer/services/platform/PlatformBridgeProvider.js";
import { ServedProviderSections } from "#renderer/store/providers/ServedProviderSections.test-support.js";

/** A mounted composer and the handles a case drives it through. */
export interface MountedComposer {
  readonly container: HTMLElement;
  readonly line: HTMLTextAreaElement;
}

/** A session store initialized with the composer scenario's beats. */
export function composerSessionStore(): SessionStore {
  const store = new SessionStore({
    sessionId: WAITING_FOR_INPUT_SCENARIO.sessionId,
    projectors: RUN_LIFECYCLE_PROJECTORS,
  });
  // The scenario numbers its beats from 0, so the store starts before the first.
  store.initialize({ shape: "project", cursor: START_OF_LOG_POSITION, entities: [] });
  store.applyBatch(
    WAITING_FOR_INPUT_SCENARIO.beats.map((beat) => beat.event as ProjectedSessionEvent),
  );
  return store;
}

/** Mount the real composer over the given bridge and return the handles a case needs. */
export async function mountComposer(options: {
  readonly bridge: PlatformBridge;
}): Promise<MountedComposer> {
  const sessionStore = composerSessionStore();
  const draftStore = new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT });
  const frameStore = new WindowStore();
  const route = { kind: "session", sessionId: WAITING_FOR_INPUT_SCENARIO.sessionId } as const;
  let rendered: ReturnType<typeof render> | undefined;
  await act(async () => {
    rendered = render(
      <PlatformBridgeProvider bridge={options.bridge}>
        <ServedProviderSections>
          <LiveAnnouncerProvider>
            <MessageComposer
              sessionStore={sessionStore}
              bridge={options.bridge}
              draftStore={draftStore}
              frameStore={frameStore}
              route={route}
            />
          </LiveAnnouncerProvider>
        </ServedProviderSections>
      </PlatformBridgeProvider>,
    );
    await crossMacrotaskBoundary();
  });
  if (rendered === undefined) {
    throw new Error("the composer did not mount");
  }
  const mounted = rendered;
  const line = mounted.container.querySelector("textarea");
  if (!(line instanceof HTMLTextAreaElement)) {
    throw new Error("the composer rendered no message line to watch");
  }
  return {
    container: mounted.container,
    line,
  };
}

/** Type text into the message line and let the input settle. */
export async function typeIntoLine(line: HTMLTextAreaElement, text: string): Promise<void> {
  await act(async () => {
    fireEvent.input(line, { target: { value: text } });
    await crossMacrotaskBoundary();
  });
}

/** The names of the rows the open list renders. */
export function optionNames(container: HTMLElement): readonly string[] {
  return [...container.querySelectorAll('[role="option"] .meridian-command-discovery__name')].map(
    (element) => element.textContent ?? "",
  );
}

/** Move through the open list with focus still on the composing line. */
export async function stepIntoList(mounted: MountedComposer): Promise<HTMLElement> {
  mounted.line.focus();
  await act(async () => {
    fireEvent.keyDown(mounted.line, { key: "ArrowDown" });
    await crossMacrotaskBoundary();
  });
  const list = mounted.container.querySelector('[role="listbox"]');
  if (!(list instanceof HTMLElement)) {
    throw new Error("the command list rendered no listbox");
  }
  if (mounted.line.ownerDocument.activeElement !== mounted.line)
    throw new Error("focus left the composer");
  return list;
}

/** Press one key on the list from the composing line and let the act settle. */
export async function pressOnList(list: HTMLElement, key: string): Promise<void> {
  await act(async () => {
    const line = list.closest(".meridian-composer")?.querySelector("textarea");
    if (!line) throw new Error("no line");
    fireEvent.keyDown(line, { key });
    await crossMacrotaskBoundary();
  });
}

/** The row `aria-activedescendant` names, resolved through the document. */
export function activeRow(container: HTMLElement, list: HTMLElement): HTMLElement | null {
  const activeId = list.getAttribute("aria-activedescendant");
  return activeId === null ? null : container.querySelector(`#${CSS.escape(activeId)}`);
}
