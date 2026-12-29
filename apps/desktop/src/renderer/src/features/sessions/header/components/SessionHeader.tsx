import "./SessionHeader.css";

import { Menu } from "@base-ui/react/menu";
import { MoveMenuPopup } from "#renderer/components/OverlayPopups/MoveMenuPopup.js";
import type { SessionPaneControl, SessionPaneControls } from "../panes.js";
import { useContext, type ReactNode } from "react";
import type { SessionShape } from "@ai-sidekicks/contracts/session/methods";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { TITLE_BY_PANE_KIND } from "#renderer/components/PaneFrame/PaneFrame.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { SessionConversion } from "../../components/SessionConversion.js";
import { FoldedControlsContext } from "../../pane-layout/hooks/usePaneLevel.js";
import { SessionName } from "../../components/SessionName.js";
import { SessionRecovery } from "../../components/SessionRecovery.js";
import { canEditSession } from "#renderer/store/session/directory/state.js";
import { useSessionHeaderRead } from "../hooks/useSessionHeaderRead.js";
import { SessionMenu } from "./SessionMenu.js";
import { SessionTitle } from "./SessionTitle.js";

/** A draft already knows its shape. An open session reads its title from the live directory. */
export interface SessionHeaderProps {
  readonly sessionId: string | undefined;
  readonly controls?: SessionPaneControls | undefined;
  readonly draftShape: SessionShape | undefined;
}

/** Keep the title's place while the session list loads, without displaying a raw identifier. */
export function SessionHeader(props: SessionHeaderProps): React.JSX.Element {
  const views = useSessionViews();
  const { title, entry, lastEntry, actions } = useSessionHeaderRead(
    props.sessionId,
    props.draftShape,
  );
  const foldedControls = useContext(FoldedControlsContext);
  const controls = entry ? (foldedControls ?? props.controls) : undefined;
  const review = controls?.review;
  const summary = review?.summary;
  const name = title === undefined ? null : <SessionTitle title={title} />;
  const canRename = entry !== undefined && canEditSession(entry);
  return (
    <>
      <header
        className="meridian-session-header"
        aria-label="Session"
        data-draft={props.draftShape}
      >
        <span
          className="meridian-session-header__identity"
          ref={actions?.edit?.kind === "rename" ? undefined : views.titleGrip}
          onDoubleClick={() => {
            if (canRename && actions?.edit?.kind !== "rename") {
              actions?.setEdit({ kind: "rename", source: "header", sessionId: entry.sessionId });
            }
          }}
        >
          {lastEntry === undefined || actions === undefined ? (
            name
          ) : (
            <SessionName row={lastEntry} source="header">
              {name}
            </SessionName>
          )}
        </span>
        {review?.request && (
          <button type="button" className="meridian-clickable-word" onClick={review.request.open}>
            {review.request.label}
          </button>
        )}
        {review && (
          <PaneButton kind="diff" control={review} failure={review.failure?.label}>
            {review.failure ? (
              review.failure.label
            ) : summary === undefined && entry?.shape !== "chat" ? (
              "+… −…"
            ) : (
              <>
                <span className="meridian-session-header__added">
                  +{formatCount(summary?.additions ?? 0)}
                </span>{" "}
                <span className="meridian-session-header__removed">
                  −{formatCount(summary?.deletions ?? 0)}
                </span>
              </>
            )}
          </PaneButton>
        )}
        {review?.failure?.retry && <TryAgainButton onPress={review.failure.retry} />}
        {controls && (
          <PaneButton kind="browser" control={controls.preview}>
            <Glyph name="globe" />
          </PaneButton>
        )}
        {controls?.terminal && (
          <PaneButton kind="terminal" control={controls.terminal}>
            <Glyph name="terminal" />
          </PaneButton>
        )}
        {entry === undefined ? null : <SessionMenu key={entry.sessionId} row={entry} />}
        {views.moves?.length && actions?.edit?.kind !== "rename" ? (
          <Menu.Root>
            <Menu.Trigger className="meridian-clickable-word" aria-label="Move session view">
              Move
            </Menu.Trigger>
            <MoveMenuPopup choices={views.moves} />
          </Menu.Root>
        ) : null}
        {views.canCloseView ? (
          <HoverLabel text="Close session view" textRole="name">
            <button type="button" className="meridian-disclosure-trigger" onClick={views.closeView}>
              <Glyph name="close" />
            </button>
          </HoverLabel>
        ) : null}
      </header>
      {lastEntry && actions && <SessionConversion row={lastEntry} source="header" />}
      {entry?.historyDamage === undefined ? null : (
        <SessionRecovery key={entry.sessionId} row={entry} damage={entry.historyDamage} />
      )}
    </>
  );
}

function PaneButton({
  kind,
  control,
  failure,
  children,
}: {
  readonly kind: "diff" | "browser" | "terminal";
  readonly failure?: string | undefined;
  readonly control: SessionPaneControl;
  readonly children: ReactNode;
}): React.JSX.Element {
  const { paneWindows } = useSessionViews();
  const title = TITLE_BY_PANE_KIND[kind];
  const help = control.reason ?? failure;
  const label =
    help === undefined && paneWindows?.detachedAddress(kind)
      ? `${title} · in its own window`
      : title;
  return (
    <HoverLabel
      textRole={help === undefined ? "name" : help === failure ? "visible-text" : "description"}
      text={help ?? label}
    >
      <button
        ref={control.button}
        type="button"
        aria-label={help === undefined ? undefined : label}
        aria-description={failure}
        className="meridian-session-header__pane"
        aria-disabled={help !== undefined}
        onClick={help === undefined ? (event) => control.run(event.currentTarget) : undefined}
      >
        {children}
      </button>
    </HoverLabel>
  );
}
