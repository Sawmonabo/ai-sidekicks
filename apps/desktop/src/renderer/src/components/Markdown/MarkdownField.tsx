import { useId, useState } from "react";

import { MarkdownDocument, type MarkdownDocumentProps } from "./MarkdownDocument.js";
import "./MarkdownField.css";

/** Show a document as written, with a source editor only when the caller provides one. */
export function MarkdownField({
  heading,
  children,
  ...contents
}: MarkdownDocumentProps & {
  readonly heading: React.ReactNode;
  readonly children: React.ReactElement | undefined;
}): React.JSX.Element {
  const headingId = useId();
  const [mode, setMode] = useState<"read" | "edit" | "preview">(contents.text ? "read" : "edit");
  const isEditing = children !== undefined && mode === "edit";
  return (
    <div className="meridian-markdown-field" role="group" aria-labelledby={headingId}>
      <div className="meridian-markdown-field__header">
        <div id={headingId}>{heading}</div>
        {children && (
          <button
            type="button"
            className="meridian-link-button"
            onClick={() => setMode(isEditing ? "preview" : "edit")}
          >
            {isEditing ? "Preview" : "Edit"}
          </button>
        )}
      </div>
      {/* Once opened, keep the editor mounted through previews for native undo and selection. */}
      {children && mode !== "read" && <div hidden={!isEditing}>{children}</div>}
      {!isEditing && (
        <div className="meridian-markdown meridian-markdown-field__preview">
          {contents.text ? <MarkdownDocument {...contents} /> : "None"}
        </div>
      )}
    </div>
  );
}
