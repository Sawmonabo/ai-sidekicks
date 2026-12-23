import type { RunId } from "@ai-sidekicks/contracts/run/id";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useReasoningRead } from "./hooks/useReasoningRead.js";
import { REASONING_AVAILABILITY_COPY } from "./reasoning-reading.js";

/** Read the row by run and event id when its envelope arrived without an inline body. */
export function ThinkingRowWithRead(props: {
  readonly runId: RunId | undefined;
  readonly rowId: string;
  readonly holdRowInPlace: () => void;
}): React.JSX.Element | null {
  const { reading, expand } = useReasoningRead(props.runId, props.rowId);
  const read = (): void => {
    props.holdRowInPlace();
    expand();
  };
  switch (reading.status) {
    case "not-asked":
      return props.runId === undefined ? null : (
        <button type="button" className="meridian-clickable-word" onClick={read}>
          Show reasoning
        </button>
      );
    case "reading":
      return <Nothing kind="not-loaded" placement="block" title="Loading…" />;
    case "refused":
      return (
        <Nothing
          kind="error"
          placement="block"
          title="Couldn't load reasoning"
          attempt={reading.refusal}
          action={<TryAgainButton onPress={read} />}
        />
      );
    case "read": {
      const response = reading.response;
      if (response.availability === "available" && response.reasoningEntries.length > 0) {
        return <>{response.reasoningEntries.map((entry) => entry.content).join("")}</>;
      }
      const copy = REASONING_AVAILABILITY_COPY[response.availability];
      return <Nothing kind="empty" placement="block" title={copy.title} detail={copy.detail} />;
    }
  }
}
