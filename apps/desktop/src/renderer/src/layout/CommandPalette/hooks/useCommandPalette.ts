// The palette's state and effects, so the component only renders: the scope capture, dormancy
// while closed and the clear after the commit.

import type { Combobox } from "@base-ui/react/combobox";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
} from "react";

import { useFuzzyMatcher } from "#renderer/hooks/useFuzzyMatcher.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { RowWindow } from "#renderer/hooks/useRowWindow.js";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { CommandSearchResult } from "#renderer/registries/commands/ranking.js";
import { type KeybindingTable } from "#renderer/registries/keybindings/table.js";
import type { WhenClauseContext } from "#renderer/registries/commands/when-clause/semantics.js";
import {
  groupResults,
  paletteRowsFromGroups,
  type CommandResultGroup,
  type PaletteListRow,
} from "../group-results.js";
import { capturePaletteScope, type LatchedPaletteScope, type PaletteScopeInput } from "../latch.js";

/** What the mount hands the palette overlay: the registry, the live context, and the acts. */
export interface CommandPaletteProps extends PaletteScopeInput {
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
  /** Which system's keyboard to print chords in. Passed in so a fixture can pin it. */
  readonly convention: KeyboardConvention;
  /** Supplies each row's chord. Omit and rows print no chord rather than a wrong one. */
  readonly bindings?: KeybindingTable;
  /** Where popups portal. The frame's overlay root; `undefined` is its own window's body. */
  readonly overlayContainer?: HTMLElement | null;
}

/** What the render reads; every field is settled before the component's first JSX line. */
export interface CommandPaletteState {
  readonly query: string;
  readonly setQuery: (query: string) => void;
  readonly groups: readonly CommandResultGroup[];
  readonly rows: readonly PaletteListRow[];
  readonly rowWindowRef: React.RefObject<RowWindow | null>;
  readonly results: readonly CommandSearchResult[];
  readonly capturedScopeLabel: string | undefined;
  readonly capturedContext: WhenClauseContext;
  readonly inputRef: React.RefObject<HTMLInputElement | null>;
  readonly finalFocus: () => false;
  readonly runResult: (result: CommandSearchResult) => void;
  readonly highlightResult: (
    highlighted: CommandSearchResult | undefined,
    details: Combobox.Root.HighlightEventDetails,
  ) => void;
  readonly resultCountLabel: string;
}

/** Owns the palette's state, effects and derivations; the component only renders the result. */
export function useCommandPalette(props: CommandPaletteProps): CommandPaletteState {
  const { context, open, onOpenChange } = props;
  const owner = useOwnerWindow().document;

  const [query, setQuery] = useState("");
  const inputRef = useRef<HTMLInputElement | null>(null);
  const rowWindowRef = useRef<RowWindow | null>(null);

  // A reopen during the fade keeps the original opener, but needs a fresh command list.
  const [wasOpen, setWasOpen] = useState(false);
  const [scope, setScope] = useState<LatchedPaletteScope>();
  if (open !== wasOpen) {
    setWasOpen(open);
    if (open) setScope(capturePaletteScope(props, owner, scope?.opener));
  }
  const [revision, refresh] = useReducer((value: number) => value + 1, 0);
  useEffect(() => (open ? scope?.subscribe(refresh) : undefined), [open, scope]);
  const matcher = useFuzzyMatcher(query, open);
  const results = useMemo(
    () => (open && scope ? scope.search(query) : NO_RESULTS),
    [open, scope, query, matcher, revision],
  );
  const groups = useMemo(() => groupResults(results), [results]);
  const { rows, rowIndexByItemIndex } = useMemo(() => paletteRowsFromGroups(groups), [groups]);

  // Clear the query on close, in an effect: selecting an item makes the combobox fill the input
  // with its label (single selection, input outside a `Combobox.Popup`), and a clear from the click
  // handler would race that write. An effect runs after the commit, so the palette reopens empty.
  useEffect(() => {
    if (!open) {
      setQuery("");
    }
  }, [open]);

  const selected = useRef<CommandSearchResult | undefined>(undefined);
  const closing = useRef<LatchedPaletteScope | undefined>(undefined);
  useLayoutEffect(() => {
    if (open) selected.current = undefined;
    else closing.current = scope;
    return () => {
      closing.current = undefined;
    };
  }, [open, scope]);

  // Dialog asks for final focus during unmount. Let the frame release inert in that commit,
  // then hand back the opener before any command takes focus or closes its pane.
  const finalFocus = useCallback((): false => {
    queueMicrotask(() => {
      if (!scope || closing.current !== scope || inputRef.current) return;
      closing.current = undefined;
      const result = selected.current;
      selected.current = undefined;
      setScope((current) => (current === scope ? undefined : current));
      scope.close(result);
    });
    return false;
  }, [scope]);

  const runResult = useCallback(
    (result: CommandSearchResult): void => {
      if (!open || result.command.disabledReason !== undefined) return;
      selected.current = result;
      onOpenChange(false);
    },
    [onOpenChange, open],
  );

  // Warm the highlighted row, not the hover: the highlight is where intent is legible before the
  // act. The root highlights a `CommandSearchResult` (an element of a group's `items`), not the
  // string `Combobox.Item` carries as its `value`. `preload` is optional; most commands lack it.
  const highlightResult = useCallback(
    (
      highlighted: CommandSearchResult | undefined,
      details: Combobox.Root.HighlightEventDetails,
    ): void => {
      if (highlighted === undefined) {
        return;
      }
      highlighted.command.preload?.();
      // A pointer highlight is already on screen. A keyboard or query highlight may sit outside
      // the window, where no row is drawn for the combobox to scroll to, so the window scrolls.
      if (details.reason === "pointer") {
        return;
      }
      // The first match scrolls to the top so its category heading shows too.
      const rowIndex = details.index === 0 ? 0 : rowIndexByItemIndex[details.index];
      if (rowIndex === undefined) {
        return;
      }
      // After the commit: a query highlight arrives before the window has taken the new rows.
      queueMicrotask(() => {
        rowWindowRef.current?.revealRow(rowIndex);
      });
    },
    [rowIndexByItemIndex],
  );

  const resultCountLabel =
    results.length === 1 ? "1 command" : `${formatCount(results.length)} commands`;

  return {
    query,
    setQuery,
    groups,
    rows,
    rowWindowRef,
    results,
    capturedScopeLabel: scope?.scopeLabel,
    capturedContext: scope?.context ?? context,
    inputRef,
    finalFocus,
    runResult,
    highlightResult,
    resultCountLabel,
  };
}

/** What a closed palette's search returns: one frozen array, so the grouping memo never reruns. */
const NO_RESULTS: readonly CommandSearchResult[] = Object.freeze([]);
