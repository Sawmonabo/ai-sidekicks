// The palette keeps the label, commands and folder that were offered together at open.

import { isHTMLElement } from "@floating-ui/utils/dom";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import {
  followCommandWindow,
  readCommandWindow,
  withCommandSource,
} from "#renderer/registries/commands/command-window.js";
import { terminalTargets } from "#renderer/registries/commands/terminal.js";
import type { CommandDefinition, CommandFolder } from "#renderer/registries/commands/definition.js";
import type { CommandSearchResult } from "#renderer/registries/commands/ranking.js";
import { captureCommandResult } from "#renderer/registries/commands/refusal.js";
import type { CommandRegistry } from "#renderer/registries/commands/registry.js";
import type { WhenClauseContext } from "#renderer/registries/commands/when-clause/semantics.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** The command list, displayed context and windows to capture together at each opening. */
export interface PaletteScopeInput {
  readonly registry: CommandRegistry;
  readonly context: WhenClauseContext;
  readonly scopeLabel?: string | undefined;
  readonly folder?: CommandFolder | undefined;
  readonly frameStore?: WindowStore;
  /** A detached pane can send its commands to the window showing its session. */
  readonly commandFrame?: WindowStore | undefined;
}

/** One opening's commands and the context their chords and actions use. */
export interface LatchedPaletteScope {
  readonly opener: PaletteOpener;
  readonly scopeLabel: string | undefined;
  readonly context: WhenClauseContext;
  readonly subscribe: (listener: () => void) => () => void;
  readonly search: (query: string) => readonly CommandSearchResult[];
  readonly close: (result: CommandSearchResult | undefined) => void;
}

/** A withdrawn command cannot run, even if a new command has since claimed the same id. */
export function capturePaletteScope(
  { registry, context, scopeLabel, folder, frameStore, commandFrame }: PaletteScopeInput,
  document: Document,
  previousOpener: PaletteOpener | undefined,
): LatchedPaletteScope {
  const owner = readCommandWindow();
  const hostIsCurrent = captureSelectedView(frameStore);
  const destinationIsCurrent =
    commandFrame && commandFrame !== frameStore ? captureSelectedView(commandFrame) : undefined;
  const opener = previousOpener ?? {
    element: document.activeElement,
    withSource: terminalTargets.capture(document.activeElement),
    isCurrent: hostIsCurrent,
    hadModal: frameStore?.getState().isModalDialogOpen,
  };
  const element = opener.isCurrent() ? opener.element : null;
  const withTerminal = element ? opener.withSource : terminalTargets.capture(null);
  const withSource = <T>(action: () => T): T =>
    withCommandSource(element, () => withTerminal(action));
  const commands = withSource(() => registry.commandsFor(context));
  const search = registry.paletteSearch(commands);
  const targets = new Map<NonNullable<CommandDefinition["target"]>, string | undefined>();
  for (const { target } of commands) {
    if (target !== undefined) targets.set(target, target.id);
  }
  const stillHere = ({ target }: CommandDefinition): boolean =>
    target === undefined || (owner === readCommandWindow() && targets.get(target) === target.id);
  return {
    opener,
    scopeLabel,
    context,
    subscribe: (listener) => {
      const stops = Array.from(targets.keys(), (target) => target.subscribe(listener));
      const stopFollowing = targets.size ? followCommandWindow(listener) : undefined;
      return () => {
        stopFollowing?.();
        for (const stop of stops) stop();
      };
    },
    search: (query) => search(query).filter(({ command }) => stillHere(command)),
    close: (result) => {
      const frame = frameStore?.getState();
      if (
        owner !== readCommandWindow() ||
        !hostIsCurrent() ||
        frame?.isWindowFocused === false ||
        (frame?.isModalDialogOpen && !opener.hadModal)
      )
        return;
      // A detached pane can dispatch to another window. Only this popup's own
      // document gets focus back, and only if nobody else has taken it.
      const active = document.activeElement;
      if (active && active !== document.body && active !== element) return;
      if (active !== element && isHTMLElement(element) && isVisibleKeyTarget(element)) {
        element.focus({ preventScroll: true });
      }
      // Focus handlers can change the selected view synchronously.
      if (
        !result ||
        !hostIsCurrent() ||
        destinationIsCurrent?.() === false ||
        owner !== readCommandWindow()
      )
        return;
      // A console on a rail screen can still take global commands. A selected
      // session in that console must be the one named by the detached pane.
      const receivingSession = commandFrame?.activeSessionId;
      if (receivingSession !== undefined && receivingSession !== frameStore?.activeSessionId)
        return;
      const { command } = result;
      if (registry.get(command.id) !== command || !stillHere(command)) {
        return;
      }
      const report = captureCommandResult();
      const outcome = withSource(() => registry.invoke(command.id, context, folder));
      if (outcome.status === "ran") {
        report(outcome.command, outcome.completion, folder);
      }
    },
  };
}

interface PaletteOpener {
  readonly element: Element | null;
  readonly withSource: ReturnType<typeof terminalTargets.capture>;
  readonly isCurrent: () => boolean;
  readonly hadModal: boolean | undefined;
}

// A document can host several sessions. A resize keeps the view, a switch retires the press.
function captureSelectedView(store: WindowStore | undefined): () => boolean {
  const { routeWriteCount, layout } = store?.getState() ?? {};
  const view = layout?.views[layout.focused]?.id;
  const sessionId = store?.activeSessionId;
  return () => {
    const current = store?.getState();
    return (
      current?.routeWriteCount === routeWriteCount &&
      current?.layout.views[current.layout.focused]?.id === view &&
      store?.activeSessionId === sessionId
    );
  };
}
