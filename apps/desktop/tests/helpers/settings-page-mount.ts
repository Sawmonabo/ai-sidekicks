// Builds the context every settings-page suite hands its page, so a member added to
// `SettingsPageContext` is one compile error in one file.

import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import { SessionStoreRegistry } from "#renderer/store/session/registry.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { MainProcessState } from "#shared/daemon/status-topic.js";
import { UNREPORTED_MAIN_PROCESS_STATE } from "#renderer/store/window/main-process-state.js";
import type { SettingsPageContext } from "#renderer/features/settings/types.js";
import type { UpdateReadingBinding } from "#renderer/store/update/hooks/useUpdateReading.js";
import { offScreenRowLimit, openingPageLimit, readsNothing } from "./session/store/fixtures.js";
import { UPDATE_NOT_READ } from "./update-reading.js";

/**
 * What a case says about the window its page is mounted in, where it says anything.
 *
 * Named rather than positional: each member is a context axis most pages do not read, and a
 * positional tail would force placeholders for the earlier ones, one of which is a defaulted
 * value a reader could not tell from "this case meant `undefined`".
 */
export interface SettingsPageContextOverrides {
  readonly retainedSessionStore?: SessionStore | undefined;
  readonly mainProcessState?: MainProcessState | undefined;
  readonly selection?: string | undefined;
  readonly updateReading?: UpdateReadingBinding | undefined;
}

/**
 * The context a settings page is handed, over a bridge and a retained session.
 *
 * `retainedSessionId` is required, not an override, because `undefined` is the window that has
 * opened no session and a default would answer those cases with a session id. `mainProcessState`
 * defaults to the seeded unreported value, not a healthy one; a case rendering a degraded arm
 * names its own. `selection` defaults to absent, as when a page is reached from the settings
 * rail; a deep-link case names its own. `updateReading` defaults to a read that has not landed;
 * a case drawing the update block binds its own over an updater.
 */
export function settingsPageContextWith(
  bridge: PlatformBridge,
  retainedSessionId: string | undefined,
  overrides: SettingsPageContextOverrides = {},
): SettingsPageContext {
  return {
    bridge,
    hasServiceAnswered: true,
    navigation: { navigate: () => undefined },
    openPage: () => undefined,
    selection: overrides.selection,
    retainedSessionId,
    retainedSessionStore: overrides.retainedSessionStore,
    openSessions: new SessionStoreRegistry({
      openingPageLimit,
      offScreenRowLimit,
      read: readsNothing,
    }),
    mainProcessState: overrides.mainProcessState ?? UNREPORTED_MAIN_PROCESS_STATE,
    appearance: new AppearanceClient(bridge.window),
    updateReading: overrides.updateReading ?? UPDATE_NOT_READ,
  } satisfies SettingsPageContext;
}
