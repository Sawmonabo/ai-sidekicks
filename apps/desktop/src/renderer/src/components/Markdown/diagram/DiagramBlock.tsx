// A mermaid diagram in a reply, drawn as a picture in the screen's own palette. Its source shows in
// the picture's place while the picture is made, and under one line saying why when it cannot be
// drawn. `Copy as picture` and `Copy source` are the block's own hover actions, where the body
// offers copies.

import "./DiagramBlock.css";

import { useContext, useRef, useState } from "react";

import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { BlockCopyOffer, BlockCopyRenderer } from "../block-copy-offer.js";
import { WorkspaceFiles } from "../WorkspaceFile.js";
import { encodeDiagramPng } from "./png/encoding.js";
import { useDrawnDiagram, type DrawnDiagramView } from "./useDrawnDiagram.js";

/** What one diagram block is drawn from. */
export interface DiagramBlockProps {
  /** The fence's source, wire-verbatim. */
  readonly source: string;
  /** Whether the block has settled; a fence still streaming shows its source and is never drawn. */
  readonly isSettled: boolean;
  /** Draws one of the block's copy controls, or `undefined` where the body offers none. */
  readonly renderCopy: BlockCopyRenderer | undefined;
}

/** A diagram fence: its picture, its source while the picture is made, or why it has none. */
export function DiagramBlock(props: DiagramBlockProps): React.JSX.Element {
  const frame = useRef<HTMLElement>(null);
  const open = useContext(WorkspaceFiles)?.openDiagram;
  const [sourceShown, showSource] = useState<string>();
  const showingSource = sourceShown === props.source;
  const { drawing, pictureRef, drawCopyPicture } = useDrawnDiagram(
    props.source,
    props.isSettled,
    frame,
  );
  const ownerWindow = useOwnerWindow();
  const picture = drawing.status === "drawn" ? drawing.picture : undefined;
  const image = picture && (
    <img
      ref={pictureRef}
      className="meridian-diagram__picture"
      width={picture.width}
      height={picture.height}
      alt={picture.textAlternative}
    />
  );
  const source = (
    <pre className="meridian-diagram__source">
      <code>{props.source}</code>
    </pre>
  );
  return (
    <figure ref={frame} className="meridian-diagram" data-state={drawing.status}>
      {drawing.status === "failed" ? (
        <>
          <p className="meridian-diagram__failure">Couldn't draw diagram · {drawing.reason}</p>
          {source}
        </>
      ) : (
        <div className="meridian-diagram__frame">
          {!picture || showingSource ? (
            source
          ) : open ? (
            <button
              type="button"
              className="meridian-diagram__open"
              data-copy-as-text=""
              aria-haspopup="dialog"
              aria-label={`Open diagram · ${picture.textAlternative}`}
              onClick={() => open(props.source, picture.textAlternative)}
            >
              {image}
            </button>
          ) : (
            image
          )}
        </div>
      )}
      {props.renderCopy !== undefined || picture ? (
        <div className="meridian-diagram__actions" data-copy-excluded="">
          {picture && (
            <button
              type="button"
              className="meridian-clickable-word"
              onClick={() => showSource(showingSource ? undefined : props.source)}
            >
              {showingSource ? "Show diagram" : "Show source"}
            </button>
          )}
          {drawing.status === "drawn"
            ? props.renderCopy?.(pictureCopy(drawCopyPicture, ownerWindow))
            : null}
          {props.source === ""
            ? null
            : props.renderCopy?.({ label: "Copy source", content: () => ({ text: props.source }) })}
        </div>
      ) : null}
    </figure>
  );
}

/** `Copy as picture`: the copy's own picture, drawn when pressed and painted as a PNG. */
function pictureCopy(
  drawCopyPicture: DrawnDiagramView["drawCopyPicture"],
  ownerWindow: Window,
): BlockCopyOffer {
  return {
    label: "Copy as picture",
    content: async () => ({ png: await encodeDiagramPng(await drawCopyPicture(), ownerWindow) }),
  };
}
