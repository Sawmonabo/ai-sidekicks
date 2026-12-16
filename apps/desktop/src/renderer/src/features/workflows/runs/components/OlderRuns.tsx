import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { ActionButton } from "../../components/ActionButton.js";
import type { RunListAnswer } from "../list-pages.js";

/** The next page's press or its refusal, leaving every drawn row in place. */
export function OlderRuns(props: {
  readonly answer: RunListAnswer;
  readonly isLoading: boolean;
  readonly onLoadEarlier: () => void;
  readonly onRetry: () => void;
}): React.JSX.Element | null {
  const { answer } = props;
  return answer.earlierRefusal === undefined ? (
    answer.response.nextCursor === undefined ? null : (
      <ActionButton disabled={props.isLoading} onClick={props.onLoadEarlier}>
        Load older runs
      </ActionButton>
    )
  ) : (
    <Nothing
      kind="error"
      placement="block"
      title={refusedActWords("load older runs", answer.earlierRefusal)}
      action={<TryAgainButton onPress={props.onRetry} />}
      attempt={answer.earlierRefusal}
    />
  );
}
