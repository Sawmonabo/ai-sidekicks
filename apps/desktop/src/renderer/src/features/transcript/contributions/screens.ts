// The session screen's registration: the session header, the pane layout and the
// composer, in the session screen component the composition root hands in.

import { createElement, type ComponentType, type ReactNode } from "react";

import { type ScreenContext } from "#renderer/registries/screens/context.js";
import { type ScreenRegistry } from "#renderer/registries/screens/registry.js";
import { SessionScreenContainer } from "../SessionScreenContainer.js";

/**
 * What the composition root supplies this feature. The session screen's body belongs to another
 * feature and no feature imports another, so it arrives as a component the root names; a
 * component rather than an element because the screen context exists only when the screen renders.
 */
export interface TranscriptComposition {
  readonly sessionScreen: ComponentType<ScreenContext>;
}

/**
 * Claim the session screen. Takes the registry so a test composes into one it owns; the
 * transcript's commands are registered separately by `registerTranscriptCommands`.
 */
export function registerTranscriptScreens(
  registry: ScreenRegistry,
  composition: TranscriptComposition,
): void {
  registry.register({
    name: "session",
    owner: TRANSCRIPT_OWNER,
    render: (context) => mountSessionScreen(context, composition.sessionScreen),
  });
}

/**
 * The owner string every transcript claim carries. The screen registry's duplicate policy is
 * owner-scoped, so one spelling replaces on re-registration and a hot reload never collides.
 */
export const TRANSCRIPT_OWNER = "transcript";

/**
 * Mount the session screen: the session header, the pane layout, and the composer. The router keys
 * the mounted screen on its session, so moving to another session mounts the screen anew and none
 * of one session's state (the pane layout's arrangement, the panes in windows of their own) is
 * carried into the next.
 */
function mountSessionScreen(
  context: ScreenContext,
  SessionScreenBody: ComponentType<ScreenContext>,
): ReactNode {
  return createElement(SessionScreenContainer, null, createElement(SessionScreenBody, context));
}
