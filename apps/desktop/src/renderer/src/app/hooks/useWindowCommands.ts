// One window's palette and chord table over the app's commands. The table listens on the window's
// own document, since a key pressed in one window reaches only that window, and reads the window's
// own `when` context; the commands are registered once for the app (`useAppCommands.ts`).

import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";

import { plainSessionFolder } from "#renderer/features/repos/index.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { type WindowWhenClauseContext } from "#renderer/registries/commands/when-clause/vocabulary.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { useKeybindingSnapshot } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { KeybindingTable } from "#renderer/registries/keybindings/table.js";
import type { CommandPaletteProps } from "#renderer/layout/CommandPalette/hooks/useCommandPalette.js";
import { useTranscriptHoldsRunGroup } from "#renderer/features/transcript/index.js";
import { PREVIEW_SELECTOR } from "#renderer/features/preview/index.js";
import { useIsFocusInPane } from "#renderer/features/sessions/index.js";
import {
  requestComposerFocus,
  useCanMoveToBackground,
  useSidekicksBadgeVisible,
} from "#renderer/features/composer/index.js";

/** What one window's palette and chords are built against. */
export interface WindowCommandsInput {
  readonly route: AppRoute;
  /**
   * The session retained across navigation. An unsent draft has no session to act on.
   */
  readonly lastOpenedSessionId: string | undefined;
  /** The window the chords are pressed in. */
  readonly ownerWindow: Window;
  readonly bridge: PlatformBridge;
  /** Whether the window takes chords; not under the boot cover, where the console is inert. */
  readonly canTakeChords: boolean;
  readonly cycleAccounts: (event: KeyboardEvent) => boolean;
  /** Align the receiving view before a new palette opens. */
  readonly preparePalette: () => void;
}

/** One window's palette props and its reading of the chords bound now. */
export interface WindowCommands {
  /** The same scope when a native page in this window holds focus. */
  readonly previewContext: WindowWhenClauseContext | undefined;
  /** The palette's props: its `when` context, its bindings, its open state and folder. */
  readonly palette: Pick<
    CommandPaletteProps,
    "context" | "bindings" | "folder" | "open" | "onOpenChange"
  >;
  /**
   * The chord a command holds now, as its Keyboard row shows it, or `undefined` while it holds
   * none. Read off the override store's snapshot, so it is current in the render a rebinding
   * causes.
   */
  readonly readBoundChord: (commandId: string) => string | undefined;
}

/**
 * Install this window's chord table and return its palette's props and its reading of the chords
 * bound now.
 */
export function useWindowCommands(input: WindowCommandsInput): WindowCommands {
  const { route, lastOpenedSessionId, ownerWindow, bridge, canTakeChords } = input;
  const [paletteOpen, setPaletteOpen] = useState(false);
  const folder = useMemo(
    () =>
      paletteOpen && route.kind === "session"
        ? plainSessionFolder(bridge, route.sessionId)
        : undefined,
    [bridge, paletteOpen, route],
  );

  // Whether this window's transcript holds a run group, so the fold rows are offered only where
  // there is a run to fold.
  const transcriptHoldsRunGroup = useTranscriptHoldsRunGroup(ownerWindow.document);
  // Whether focus is in a pane, so the pane moves' chords answer only there.
  const previewFocused = useIsFocusInPane(ownerWindow.document, PREVIEW_SELECTOR);
  const paneFocused = useIsFocusInPane(ownerWindow.document);
  // Whether a running command can move, so Ctrl+B is bound only then.
  const commandCanMoveToBackground = useCanMoveToBackground();
  const sidekicksBadgeVisible = useSidekicksBadgeVisible(
    ownerWindow.document,
    route.kind === "session" ? route.sessionId : undefined,
  );

  // Derived from the route, so the palette cannot disagree with the rail about where it is.
  const windowContext = useMemo(
    () => ({
      sessionActive: route.kind !== "draft" && lastOpenedSessionId !== undefined,
      onSessions: route.kind === "sessions",
      onSession: route.kind === "session",
      onWorkflows: route.kind === "workflows",
      onSettings: route.kind === "settings",
      transcriptHoldsRunGroup,
      commandCanMoveToBackground,
      sidekicksBadgeVisible,
      canInitializeGit: folder !== undefined,
    }),
    [
      route,
      lastOpenedSessionId,
      transcriptHoldsRunGroup,
      commandCanMoveToBackground,
      sidekicksBadgeVisible,
      folder,
    ],
  );

  const whenContext = useMemo<WindowWhenClauseContext>(
    () => ({ ...windowContext, paneFocused, previewFocused }),
    [windowContext, paneFocused, previewFocused],
  );
  // A native page holds focus in a separate WebContents. Its shortcut can reach the pane
  // immediately after focus transfers, before the console has rendered the focus change.
  const previewContext = useMemo<WindowWhenClauseContext>(
    () => ({ ...windowContext, paneFocused: true, previewFocused: true }),
    [windowContext],
  );
  const whenContextRef = useRef({ whenContext, previewContext });
  whenContextRef.current = { whenContext, previewContext };

  // The shipped chords with this person's overrides, and whether a recording suspends them.
  const keybindingSnapshot = useKeybindingSnapshot(keybindingOverrides);

  const cycle = useRef(input.cycleAccounts);
  cycle.current = input.cycleAccounts;
  const preparePalette = useLatestRef(paletteOpen ? undefined : input.preparePalette);
  // Draw each palette hint from the same table the layout effect installs for this render.
  const keyBindings = useMemo(() => {
    const table = new KeybindingTable({
      registry: commandRegistry,
      readContext: () =>
        ownerWindow.document.activeElement?.closest(PREVIEW_SELECTOR)
          ? whenContextRef.current.previewContext
          : whenContextRef.current.whenContext,
      onWindowKey: (commandId, event) => {
        if (commandId === "app.cycleAccounts") return cycle.current(event);
        if (commandId !== "app.palette") return false;
        preparePalette.current?.();
        setPaletteOpen((open) => !open);
        return true;
      },
    });
    table.setBindings(keybindingSnapshot.bindings);
    return table;
  }, [ownerWindow, keybindingSnapshot.bindings, preparePalette]);

  // Absent while a chord is recorded: it listens in the capture phase, so recording `$mod+b`
  // would navigate to Sessions instead of binding it. Absent under the boot cover too, so no
  // chord reaches the inert console behind it.
  useLayoutEffect(() => {
    if (!canTakeChords || keybindingSnapshot.recording) {
      return undefined;
    }
    return keyBindings.install(
      ownerWindow,
      route.kind === "session" && !paletteOpen
        ? (event) => requestComposerFocus({ sessionId: route.sessionId, event })
        : undefined,
    );
  }, [keyBindings, keybindingSnapshot.recording, ownerWindow, canTakeChords, route, paletteOpen]);

  // A local hint can sit outside the scope that takes its key, such as Find with no query.
  const readBoundChord = useCallback(
    (commandId: string) =>
      keybindingSnapshot.bindings.find((binding) => binding.commandId === commandId)?.chord,
    [keybindingSnapshot.bindings],
  );

  return {
    previewContext: canTakeChords && !keybindingSnapshot.recording ? previewContext : undefined,
    palette: {
      context: whenContext,
      bindings: keyBindings,
      folder,
      open: paletteOpen,
      onOpenChange: setPaletteOpen,
    },
    readBoundChord,
  };
}
