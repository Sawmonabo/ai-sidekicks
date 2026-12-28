import type { ReactNode } from "react";
import type { RouteNavigation } from "#renderer/components/RouteLink/RouteLink.js";

import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SettingsPageId } from "#renderer/routing/settings-page-ids.js";
import type { SessionStoreRegistry } from "#renderer/store/session/registry.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { UpdateReadingBinding } from "#renderer/store/update/hooks/useUpdateReading.js";
import type { MainProcessState } from "#shared/daemon/status-topic.js";
import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";

/**
 * One control a page declares findable, in the words the page draws for it.
 *
 * `id` is unique within its page: the third part of `#/settings/<page>/<control>` and the value
 * of the anchor the page body puts on the control, so a link and a search hit land on it.
 */
export interface SettingsControl {
  readonly id: string;
  /** The control's own label, exactly as drawn. */
  readonly label: string;
  /** The section head the control sits under; absent for a control under none. */
  readonly heading?: string;
  /** The one-line hint drawn with the control, where it has one. */
  readonly hint?: string;
}

/** Controls whose rows always draw the named details. */
export type SettingsControlWith<Details extends keyof SettingsControl> = SettingsControl &
  Required<Pick<SettingsControl, Details>>;

/**
 * Everything a settings page is handed.
 *
 * Pages can observe sessions already open in the app. They cannot open or retain a session.
 */
export interface SettingsPageContext {
  readonly bridge: PlatformBridge;
  /** A retained page can keep its drafts while its service is unavailable. */
  readonly hasServiceAnswered: boolean;
  /** The name in the signed directory, only when visiting another machine. */
  readonly remoteMachineName?: string | undefined;
  /** Follow a link to the session or workflow holding an update. */
  readonly navigation: RouteNavigation;
  /** Renderer-local page navigation — the deep-link grammar's other half. */
  readonly openPage: (pageId: SettingsPageId) => void;
  /**
   * What the address asked this page to be opened for, where it asked for anything.
   *
   * The third part of `#/settings/<page>/<selection>`, carried through untouched: a control the
   * frame lands on, or how a view elsewhere hands a page its subject
   * (`#/settings/providers/codex`). A bare string, never a narrowed one: `routing/` owns only the
   * grammar, and the page narrows it against its own vocabulary, fail-closed, so an unrecognized
   * selection is a page opened for nothing rather than one that refuses to open. It authorizes
   * and selects nothing on its own.
   */
  readonly selection: string | undefined;
  /**
   * The session this window most recently opened, or `undefined` where it has opened none.
   *
   * The frame store's retained id, not its route projection: every settings address is
   * `kind: "settings"` and names no session, so the projection is `undefined` on all of them
   * and a session-scoped page handed it would render its no-session arm forever. `undefined`
   * is still a real answer: a page that asked and was told nothing renders an honest empty state.
   */
  readonly retainedSessionId: string | undefined;
  /**
   * That session's store, where this window has it open.
   *
   * A session-scoped read needs a push signal or it goes stale silently, and the session's
   * event stream is the one the console already subscribes to, once, in the frame's subscriber.
   * Handing the store lets a page bind to that stream instead of opening a second
   * `daemon.subscribe`. It is the retained session's store only: `undefined` means this
   * window has that session closed, and a page reads that as one refresh signal fewer, not a
   * failure.
   */
  readonly retainedSessionStore: SessionStore | undefined;
  /** A routed control can name a session opened in a different window. */
  readonly openSessions: Pick<SessionStoreRegistry, "peek" | "subscribe">;
  /**
   * What this window has been told about the main process it is running against.
   *
   * Read from the window's own store, never re-read here: the frame opens one subscription
   * for it, and the frame's chip, the palette's read-only line and the Runtime page all
   * render the same value.
   */
  readonly mainProcessState: MainProcessState;
  /** The same appearance client that updates the open windows. */
  readonly appearance: AppearanceClient;
  /**
   * The app binds one subscription for every rail's Settings dot and the General page's
   * update block.
   */
  readonly updateReading: UpdateReadingBinding | undefined;
}

/** How the page table draws a page from its context, as a screen's and a pane's render do. */
export type SettingsPageRender = (context: SettingsPageContext) => ReactNode;
