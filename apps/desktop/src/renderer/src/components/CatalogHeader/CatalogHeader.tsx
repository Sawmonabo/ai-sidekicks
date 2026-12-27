import type { ReactNode } from "react";
import { quantity } from "#renderer/lib/wire/figures.js";
import { ScreenBack } from "../ScreenBack/ScreenBack.js";
import { Glyph } from "../Glyph/Glyph.js";
import "./CatalogHeader.css";

/** The list and editor share a title bar. A read-only editor omits the save handler. */
export function CatalogHeader(props: {
  readonly title: string;
  readonly foldedBack?: { readonly label: string; readonly onBack: () => void } | undefined;
  readonly detail?: ReactNode;
  readonly editor?: EditorControls;
  readonly inert?: boolean;
  readonly children?: ReactNode;
}): React.JSX.Element {
  const { editor } = props;
  return (
    <header className="meridian-catalog-header" inert={props.inert}>
      {props.foldedBack ? (
        <ScreenBack
          label={props.foldedBack.label}
          accessibleName={`Back to ${props.foldedBack.label}`}
          onBack={props.foldedBack.onBack}
          disabled={editor?.isSaving === true}
        />
      ) : (
        editor && (
          <button
            type="button"
            className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
            disabled={editor.isSaving}
            onClick={editor.onBack}
          >
            <Glyph name="chevron-left" />
            {editor.backLabel}
          </button>
        )
      )}
      <div className="meridian-catalog-title">
        <h1>{props.title}</h1>
        {props.detail}
      </div>
      {editor && editor.changes > 0 && (
        <span className="meridian-catalog-changes">
          {quantity(editor.changes, "unsaved change")}
        </span>
      )}
      {props.children}
      {editor?.onSave && (
        <div className="meridian-catalog-save">
          <button
            type="button"
            className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
            disabled={editor.isSaving}
            onClick={editor.onBack}
          >
            Cancel
          </button>
          <button
            type="button"
            className={`meridian-action-button meridian-action-button--compact ${
              editor.canSave ? "meridian-accent-fill" : "meridian-action-button--raised"
            }`}
            disabled={!editor.canSave}
            onClick={editor.onSave}
          >
            <Glyph name="check" />
            {editor.isSaving ? "Saving…" : "Save"}
          </button>
        </div>
      )}
    </header>
  );
}

interface EditorControls {
  readonly backLabel: string;
  readonly onBack: () => void;
  readonly changes: number;
  readonly isSaving: boolean;
  readonly canSave: boolean;
  readonly onSave: (() => void) | undefined;
}
