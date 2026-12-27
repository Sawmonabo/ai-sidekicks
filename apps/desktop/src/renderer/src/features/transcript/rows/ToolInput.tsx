import { useContext } from "react";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { LargeBody } from "./bodies/MachineBody.js";
import { OutputHeightCut } from "./bodies/OutputHeightCut.js";
import type { ToolRowProps } from "./card-props.js";
import { FullBodyReadsContext } from "./full-body-reads.js";
import { argumentBody, type ToolArguments } from "./tool-arguments.js";
import "./ToolInput.css";

/** The whole invocation sits above its result, with no second disclosure for a held input. */
export function ToolInput({
  input,
  row,
  subject,
}: {
  readonly input: ToolArguments;
  readonly row: ToolRowProps;
  readonly subject?: string | undefined;
}): React.JSX.Element {
  const reads = useContext(FullBodyReadsContext);
  const rowId = row.row.id;
  if (input.kind === "large") {
    return reads === undefined ? (
      <span>The input is unavailable on this device.</span>
    ) : (
      <LargeBody
        input
        rowId={rowId}
        contentLength={input.contentLength}
        fullBodyReads={reads}
        opening={row.outputOpening}
        holdRowInPlace={row.holdRowInPlace}
      />
    );
  }
  return <InputText text={input.text} row={row} showText={!!argumentBody(input, subject)} />;
}

function InputText({
  text,
  row,
  showText,
}: {
  readonly showText: boolean;
  readonly text: string;
  readonly row: ToolRowProps;
}): React.JSX.Element {
  const copy = useClipboardCopy(() => ({ text }));
  return (
    <>
      {showText ? (
        <OutputHeightCut
          rowKey={row.row.id}
          label="Input"
          className="meridian-tool-card__arguments"
          opening={row.outputOpening}
        >
          {text}
        </OutputHeightCut>
      ) : null}
      <CopyButton look="action" label="Copy input" clipboardCopy={copy} />
    </>
  );
}
