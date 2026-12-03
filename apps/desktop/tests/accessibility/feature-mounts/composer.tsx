// Mount the working lead's composer on the app's event projection and settle its reads
// before inspecting its controls.

import { START_OF_LOG_POSITION } from "@ai-sidekicks/contracts/session/event-cursor";
import type { ReactElement } from "react";

import { renderSettled } from "../../helpers/app/harness.js";
import { WAITING_FOR_INPUT_SCENARIO } from "#fixtures/scenarios/waiting-for-input.js";
import {
  createFixtureBridge,
  type FixtureBridge,
} from "#renderer/services/platform/bridge.fixture.js";
import { FixtureBridgeProvider } from "../../helpers/app/frame-fixtures.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { settleScheduledRead } from "../../helpers/scheduled-read.js";
import { MAXIMUM_LIVE_DRAFT_COUNT } from "#renderer/store/persistence/caps.js";
import { DraftStore } from "#renderer/store/drafts.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { SessionStore } from "#renderer/store/session/store.js";
import { type ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import { MessageComposer } from "#renderer/features/composer/Composer.js";
import { COMPOSED_ENTITY_PROJECTORS } from "./projector-composition.js";
import { requireLabeledRegion, type MountedView } from "./queries.js";

/** A session store holding the scenario's beats through the lead entering its running state. */
function composerSessionStore(): SessionStore {
  const store = new SessionStore({
    sessionId: WAITING_FOR_INPUT_SCENARIO.sessionId,
    projectors: COMPOSED_ENTITY_PROJECTORS,
  });
  // The scenario numbers its beats from 0, so the store starts before the first.
  store.initialize({ shape: "project", cursor: START_OF_LOG_POSITION, entities: [] });
  const lastIndex = WAITING_FOR_INPUT_SCENARIO.beats.findLastIndex(
    (beat) => beat.event.kind === "agent.run.running",
  );
  if (lastIndex < 0) {
    throw new Error("the composer scenario has no running beat");
  }
  store.applyBatch(
    WAITING_FOR_INPUT_SCENARIO.beats
      .slice(0, lastIndex + 1)
      .map((beat) => beat.event as ProjectedSessionEvent),
  );
  return store;
}

/**
 * Mounts one view, lets its scheduled reads answer, and proves that they did.
 *
 * A seam rather than a step in each mount, so a view added later cannot forget to advance the
 * clock: `renderSettled` moves no clock, and every composition here arms a `RefreshScheduler` on
 * the scenario's frozen one. The absolute deadline is `settleScheduledRead`'s.
 */
async function mountViewSettled(
  fixture: FixtureBridge,
  element: ReactElement,
): Promise<HTMLElement> {
  const { container } = await renderSettled(
    <FixtureBridgeProvider fixture={fixture}>
      <LiveAnnouncerProvider clock={fixture.scenarioEngine.clock}>{element}</LiveAnnouncerProvider>
    </FixtureBridgeProvider>,
  );
  await settleScheduledRead(fixture.scenarioEngine.clock);
  requireNoReadInFlight(container);
  return container;
}

/**
 * Throws if anything in the mounted tree still reports a read in flight.
 *
 * Asks the question a screen reader does: the `not-loaded` absence is the only thing rendered
 * with `aria-busy`. With one up the accessibility tier would audit a skeleton before the controls
 * are offered.
 */
function requireNoReadInFlight(container: HTMLElement): void {
  const inFlight = [...container.querySelectorAll('[aria-busy="true"]')];
  if (inFlight.length === 0) {
    return;
  }
  throw new Error(
    `${String(inFlight.length)} read(s) were still in flight after the view settled: ${inFlight
      .map((element) => element.textContent ?? element.className)
      .join(" | ")}`,
  );
}

/** Mount the composer addressed to a working lead and wait for its controls. */
export async function mountComposerOnRunningLead(): Promise<MountedView> {
  const fixture = createFixtureBridge({ scenario: WAITING_FOR_INPUT_SCENARIO });
  const { bridge } = fixture;
  const container = await mountViewSettled(
    fixture,
    <MessageComposer
      sessionStore={composerSessionStore()}
      bridge={bridge}
      draftStore={new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT })}
      frameStore={new WindowStore()}
      route={{ kind: "session", sessionId: WAITING_FOR_INPUT_SCENARIO.sessionId }}
    />,
  );
  return { element: requireLabeledRegion(container, "Message composer"), bridge };
}
