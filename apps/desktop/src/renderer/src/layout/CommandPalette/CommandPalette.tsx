// The inline combobox follows the dialog. During the exit animation only the window's
// palette shortcut can reopen it, so typing cannot cancel a command already chosen.
// Combobox owns the roles, active descendant and keyboard navigation; Dialog owns the focus trap,
// Escape, outside press and portal.
//
// Three deviations from the library defaults:
//   - `modal="trap-focus"`: focus is trapped but the document scroll is not locked. The `inert`
//     that hides the rest of the app is the frame's, since a dialog cannot know what that is.
//   - `filter={null}`: the registry already filtered and ranked, and a second matcher would
//     diverge from the one shared with settings search.
//   - `virtualized`: every match is listed but only the rows in view are drawn, so the combobox
//     navigates by each item's `index` and the list's window scrolls a highlight into view.
//
// Rows are `PaletteResultList.tsx`, the empty state is `PaletteEmptyState.tsx`, and every
// decision (scope capture, dormancy, the post-commit clear) is in
// `hooks/useCommandPalette.ts`.

import { Combobox } from "@base-ui/react/combobox";
import { Dialog } from "@base-ui/react/dialog";

import "./CommandPalette.css";

import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { PaletteEmptyState } from "./PaletteEmptyState.js";
import { PaletteResultList } from "./PaletteResultList.js";
import { useCommandPalette, type CommandPaletteProps } from "./hooks/useCommandPalette.js";

/**
 * The command palette, controlled on `open`: the frame decides whether it shows and the palette
 * asks for a change. The window's keybinding table toggles it even while typing.
 */
export function CommandPalette(props: CommandPaletteProps): React.JSX.Element {
  const { open, onOpenChange, convention, bindings, overlayContainer } = props;
  const {
    query,
    setQuery,
    groups,
    rows,
    rowWindowRef,
    results,
    capturedScopeLabel,
    capturedContext,
    inputRef,
    finalFocus,
    runResult,
    highlightResult,
    resultCountLabel,
  } = useCommandPalette(props);

  return (
    <Combobox.Root
      items={groups}
      open={open}
      onOpenChange={open ? onOpenChange : undefined}
      readOnly={!open}
      inline
      virtualized
      autoHighlight
      filter={null}
      inputValue={query}
      onInputValueChange={open ? setQuery : undefined}
      onItemHighlighted={highlightResult}
    >
      <Dialog.Root open={open} onOpenChange={onOpenChange} modal="trap-focus">
        {/* The popup primitive registers the palette's rectangle in the window's airspace. */}
        <OverlayDialogPopup
          container={overlayContainer}
          backdropClassName="meridian-palette__backdrop"
          className="command-palette__popup meridian-palette__popup"
          label="Command palette"
          initialFocus={inputRef}
          finalFocus={finalFocus}
        >
          {capturedScopeLabel === undefined ? null : (
            <div className="command-palette__scope">
              <span className="command-palette__scope-label">Acting on</span>
              <span className="command-palette__scope-value">{capturedScopeLabel}</span>
            </div>
          )}

          <Combobox.Input
            ref={inputRef}
            className="meridian-palette__input meridian-focus-inset"
            placeholder="Search commands"
            aria-label="Search commands"
          />

          {/* The captured context, so a printed chord is the one that would run that row. */}
          <PaletteResultList
            rows={rows}
            rowWindowRef={rowWindowRef}
            context={capturedContext}
            convention={convention}
            bindings={bindings}
            onRunResult={runResult}
          />

          {/* Must stay mounted: it is already a polite live region, and `Combobox.Status` below
              stays silent when the list is empty so one absence is not announced twice. */}
          <Combobox.Empty>
            <PaletteEmptyState query={query} />
          </Combobox.Empty>

          <Combobox.Status className="meridian-visually-hidden">
            {results.length === 0 ? "" : resultCountLabel}
          </Combobox.Status>

          <div className="meridian-palette__footer">
            <span>Enter to run · Escape to close</span>
            <span>{resultCountLabel}</span>
          </div>
        </OverlayDialogPopup>
      </Dialog.Root>
    </Combobox.Root>
  );
}
