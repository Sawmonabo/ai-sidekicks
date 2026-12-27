import "./CallbackTools.css";

import type { AgentToolChoice } from "@ai-sidekicks/contracts/callback-tool";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { CallbackToolReading } from "#renderer/services/daemon/hooks/useCallbackTools.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";

/** A callback keeps its public description even when the saved selector is qualified. */
export function CallbackTools(props: {
  readonly reading: CallbackToolReading;
  readonly renderChoice: (choice: AgentToolChoice) => React.ReactNode;
}): React.JSX.Element {
  const clock = useBridgeClock();
  const { state, retry, choices } = props.reading;
  if (state.kind === "not-loaded") {
    return <LoadingNotice clock={clock} title="Loading…" />;
  }
  if (state.kind === "failed") {
    return (
      <InlineRefusal
        code={state.refusal.code}
        detail="Couldn't load tool choices"
        isQuiet
        onTryAgain={state.retryStanding === "spent" ? retry : undefined}
        attempt={state.refusal}
      />
    );
  }
  const descriptions = new Map(state.value.map((tool) => [tool.name, tool.description]));
  return (
    <ul className="meridian-callback-tools">
      {choices?.map((choice) => {
        if (choice.callback === undefined) return null;
        const control = props.renderChoice(choice);
        if (control === null) return null;
        return (
          <li key={choice.selector}>
            {control}
            <span>{descriptions.get(choice.callback)}</span>
          </li>
        );
      })}
    </ul>
  );
}
