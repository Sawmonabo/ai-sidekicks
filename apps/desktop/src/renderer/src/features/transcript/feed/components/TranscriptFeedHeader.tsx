// Everything the transcript says above its rows: the find field. It derives nothing: each value
// is a reading the feed already holds, so a count computed here would be a second answer to
// `useTranscriptFind.ts`.

import { FindBox } from "#renderer/components/FindBox/FindBox.js";
import { useFindKeybindings } from "#renderer/registries/keybindings/hooks/useFindKeybindings.js";
import { type TranscriptFindAndJump } from "../hooks/useTranscriptFindAndJump.js";

/** The find state the header draws its field and counts from. */
export interface TranscriptFeedHeaderProps {
  /** The field, its walk and its close. */
  readonly findAndJump: TranscriptFindAndJump;
}

/** The find field, while it is open. */
export function TranscriptFeedHeader(props: TranscriptFeedHeaderProps): React.JSX.Element | null {
  const { find } = props.findAndJump;
  const onKeyDown = useFindKeybindings(props.findAndJump.onStep, props.findAndJump.onClose);
  return find.isOpen ? (
    <FindBox
      onKeyDown={onKeyDown}
      query={find.query}
      result={find.result}
      areRowsShown={props.findAndJump.areRowsShown}
      currentMatchIndex={find.currentMatchIndex}
      openRequestCount={find.openRequestCount}
      onQueryChange={find.setQuery}
      onStep={props.findAndJump.onStep}
      onClose={props.findAndJump.onClose}
    />
  ) : null;
}
