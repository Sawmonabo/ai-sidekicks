// What every session screen suite needs to mount one: the session, the registry, and the
// shape `AppFrame` mounts the screen in. One home, since every suite renders the same
// component against the same fixture session.

import { render } from "@testing-library/react";
import { expect } from "vitest";

import { MAXIMUM_LIVE_DRAFT_COUNT } from "#renderer/store/persistence/caps.js";
import { FixtureBridgeProvider } from "#test/helpers/app/frame-fixtures.js";
import {
  createFixtureBridge,
  type FixtureBridge,
} from "#renderer/services/platform/bridge.fixture.js";
import { withDaemonSubscribe } from "#test/helpers/fixture/bridge.js";
import {
  FIX_LOGIN_SESSION_ID,
  SESSION_LIST_OPENING_NOTICES,
  TOKEN_EXPIRY_SESSION_ID,
} from "#fixtures/data/session-list.js";
import { TERMINAL_LEASE_SCENARIO } from "#fixtures/scenarios/terminal-lease.js";
import { TRANSCRIPT_STATES_SCENARIO } from "#fixtures/scenarios/transcript-states.js";
import type { Scenario } from "#fixtures/scenario.js";
import type { StoredRecord } from "#renderer/store/persistence/adapter.js";
import { WindowAttentionContext } from "#renderer/store/attention/hooks/useAttention.js";
import { sessionListEntry } from "#renderer/store/session/directory/state.test-support.js";
import { SessionStoreRegistry } from "#renderer/store/session/registry.js";
import {
  openingPageLimit,
  offScreenRowLimit,
  readsNothing,
} from "#test/helpers/session/store/fixtures.js";
import { DraftStore } from "#renderer/store/drafts.js";
import { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { MemoryPersistenceAdapter } from "#renderer/store/persistence/memory-adapter.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { SessionStore } from "#renderer/store/session/store.js";
import { PaneRegistry } from "#renderer/registries/panes/registry.js";
import { PaneLayoutStore } from "./pane-layout/store.js";
import { PANE_LAYOUT_RECORD_KEY } from "./pane-layout/persistence.js";
import { SessionScreen } from "./SessionScreen.js";

/** The fixture session's id. */
export const SESSION_ID: string = FIX_LOGIN_SESSION_ID;

/** The fixture scenario the screen is mounted against. */
export const SCENARIO: Scenario = {
  id: "session-screen",
  label: "Session screen",
  purpose: "Drives the session screen's composition.",
  sessionId: SESSION_ID,
  startedAtIso: "2026-01-01T09:00:00.000Z",
  beats: [],
  openingNotices: SESSION_LIST_OPENING_NOTICES,
  shells: TERMINAL_LEASE_SCENARIO.shells ?? [],
  replies: [],
  ...(TRANSCRIPT_STATES_SCENARIO.comparison && {
    comparison: TRANSCRIPT_STATES_SCENARIO.comparison,
  }),
};

/** One session the session screen can be pointed at, with the store it renders. */
export interface SessionWithStore {
  readonly sessionId: string;
  readonly store: SessionStore;
}

/** The arrangement's Preview had a discovered server in either session. */
export function sessionScreenFixture(): FixtureBridge {
  const fixture = createFixtureBridge({ scenario: SCENARIO });
  const bridge = withDaemonSubscribe(fixture.bridge, (pass, deliver, _request, _end, event) => {
    if (event !== "preview.devServer.subscribe") return pass();
    deliver([{ port: 3000, framework: null, name: null, startedHere: true }]);
    return () => undefined;
  });
  return { ...fixture, bridge };
}

/**
 * A registry whose bodies say which kind they are and what they were opened over, so a pane and
 * its address are identifiable. The transcript's body is the conversation's.
 */
export function testRegistry(): PaneRegistry {
  const registry = new PaneRegistry();
  for (const kind of ["transcript", "terminal", "diff", "browser"] as const) {
    registry.register({
      kind,
      owner: "session-screen-test",
      render: (context) => (
        <TestPaneBody kind={kind} entity={"entity" in context ? context.entity : undefined} />
      ),
    });
  }
  return registry;
}

/**
 * One opened session store, so every suite spells "an opened session" the same way.
 */
export function sessionStore(sessionId: string = SESSION_ID): SessionStore {
  const store = new SessionStore({ sessionId });
  store.initialize({ shape: "project", cursor: 0, entities: [] });
  return store;
}

/** A body that says which kind it is and its entity, so a pane is identifiable on screen. */
function TestPaneBody(props: {
  readonly kind: string;
  readonly entity: unknown;
}): React.JSX.Element {
  return (
    <p data-body={props.kind} data-entity={JSON.stringify(props.entity)}>
      {props.kind} body
    </p>
  );
}

/** A second session's id. */
export const SESSION_B_ID: string = TOKEN_EXPIRY_SESSION_ID;

/** One gate a test opens and closes. Open by default, so nothing waits by accident. */
class SettlementGate {
  #held: Promise<void> | undefined;
  #open: (() => void) | undefined;

  public close(): void {
    this.#held = new Promise<void>((resolve) => {
      this.#open = resolve;
    });
  }

  public open(): void {
    this.#open?.();
    this.#open = undefined;
    this.#held = undefined;
  }

  public async passed(): Promise<void> {
    await this.#held;
  }
}

/**
 * The memory adapter, plus a gate a test closes and a ledger of what was asked. The gate holds
 * a write open, which puts a second arrangement in the writer's pending request (the state a
 * resize drag spends its time in, where the partition it files under can disagree with the
 * one that asked). The ledger records the partition every write named, so the assertion is
 * about where an arrangement was filed and not which record was written last.
 */
export class GatedPersistenceAdapter extends MemoryPersistenceAdapter {
  readonly asked: { readonly partition: string; readonly value: unknown }[] = [];
  #writeGate = new SettlementGate();
  #readGate = new SettlementGate();

  public holdWrites(): void {
    this.#writeGate.close();
  }

  public releaseWrites(): void {
    this.#writeGate.open();
  }

  /** Holds the arriving session's restore open, so the ordering is decided here. */
  public holdReads(): void {
    this.#readGate.close();
  }

  public releaseReads(): void {
    this.#readGate.open();
  }

  public override async read(partition: string, key: string): Promise<StoredRecord | undefined> {
    await this.#readGate.passed();
    return super.read(partition, key);
  }

  public override async write(record: StoredRecord): Promise<void> {
    this.asked.push({ partition: record.partition, value: record.value });
    await this.#writeGate.passed();
    await super.write(record);
  }
}

/**
 * The session screen under the window's providers, where `AppFrame` mounts it. The pane
 * layout reads `useAnnounce`, which throws outside the provider by design, so this wrapper is
 * the production mount shape.
 */
export function renderSessionScreen(
  uiStateStore: UiStateStore,
  store?: SessionStore,
): { readonly container: HTMLElement; readonly uiStateStore: UiStateStore } {
  const { container } = render(
    workspaceFor({ sessionId: SESSION_ID, store: store ?? sessionStore() }, uiStateStore),
  );
  return { container, uiStateStore };
}

/** One in-memory `UiStateStore`, the one home for this role. */
export function memoryStore(): UiStateStore {
  return new UiStateStore({ adapter: new MemoryPersistenceAdapter() });
}

/** A second session, with a store of its own — never the first one's. */
export function otherSession(): SessionWithStore {
  const store = new SessionStore({ sessionId: SESSION_B_ID });
  store.initialize({ shape: "project", cursor: 0, entities: [] });
  return { sessionId: SESSION_B_ID, store };
}

/**
 * The session screen for one session, in the shape `AppFrame` mounts it. The provider carries
 * the same bridge the screen is handed, as the frame does: one window, one transport.
 */
export function workspaceFor(
  session: SessionWithStore,
  uiStateStore: UiStateStore,
  fixture: FixtureBridge = sessionScreenFixture(),
  frameStore: WindowStore = new WindowStore({
    initialRoute: { kind: "session", sessionId: session.sessionId },
  }),
  paneRegistry: PaneRegistry = testRegistry(),
): React.JSX.Element {
  return (
    <FixtureBridgeProvider fixture={fixture}>
      <LiveAnnouncerProvider>
        <WindowAttentionContext
          value={{
            directory: { status: "served", sessions: [sessionListEntry(session)], chatCount: 0 },
            reading: { phase: "reading" },
            recheckDirectory: () => undefined,
          }}
        >
          <SessionScreen
            bridge={fixture.bridge}
            frameStore={frameStore}
            sessionStore={session.store}
            sessionStoreRegistry={
              new SessionStoreRegistry({ openingPageLimit, offScreenRowLimit, read: readsNothing })
            }
            uiStateStore={uiStateStore}
            draftStore={new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT })}
            route={{ kind: "session", sessionId: session.sessionId }}
            paneRegistry={paneRegistry}
          />
        </WindowAttentionContext>
      </LiveAnnouncerProvider>
    </FixtureBridgeProvider>
  );
}

/** A saved arrangement for one session, written by the grammar that reads it back. */
export async function saveLayout(
  store: UiStateStore,
  partition: string,
  kinds: readonly ("terminal" | "browser" | "agents")[],
): Promise<void> {
  const layout = new PaneLayoutStore();
  for (const kind of kinds) {
    layout.open({ kind });
  }
  const result = await store.write(
    partition,
    PANE_LAYOUT_RECORD_KEY,
    "layout",
    layout.toSnapshot(),
  );
  expect(result.outcome).toBe("written");
}
