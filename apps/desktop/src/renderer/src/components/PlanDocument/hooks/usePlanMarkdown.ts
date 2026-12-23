import { useEffect, useState } from "react";

import { byteOrderMarkLengthOf } from "../../Markdown/parse/byte-order-mark.js";
import { appMarkdownTrees, type MarkdownParseOutcome } from "../../Markdown/parse/trees.js";

/** A finished plan shares its parsed tree with any other reader of the same text. */
export function usePlanMarkdown(text: string): MarkdownParseOutcome | undefined {
  const [read, setRead] = useState<{ text: string; result: MarkdownParseOutcome }>();
  useEffect(() => {
    const source = text.slice(byteOrderMarkLengthOf(text));
    return appMarkdownTrees.requestSettledBlock(source, "", (result) => setRead({ text, result }));
  }, [text]);
  return read?.text === text ? read.result : undefined;
}
