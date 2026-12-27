import "./CallbackTools.css";

import { useEffect } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { toolLabels } from "#renderer/lib/tool-labels.js";
import { useCallbackTools } from "#renderer/services/daemon/hooks/useCallbackTools.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** The definition holds tool names. A read-only definition supplies no toggle. */
export interface CallbackToolsProps {
  readonly selected: readonly string[];
  readonly onToggle?: ((name: string) => void) | undefined;
  readonly onListed: (names: readonly string[] | undefined) => void;
}

/** Lists the tools the daemon offers and reports their names for the editor's unknown picks. */
export function CallbackTools({
  selected,
  onToggle,
  onListed,
}: CallbackToolsProps): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useBridgeClock();
  const { state, retry } = useCallbackTools(bridge, clock);
  const tools = state.kind === "loaded" ? state.value : undefined;
  useEffect(() => {
    onListed(tools?.map((tool) => tool.name));
  }, [tools, onListed]);
  if (state.kind === "not-loaded") {
    return <LoadingNotice clock={clock} title="Loading…" />;
  }
  if (state.kind === "failed") {
    return (
      <InlineRefusal
        code={state.refusal.code}
        detail="Couldn't load callback tools"
        isQuiet
        onTryAgain={state.retryStanding === "spent" ? retry : undefined}
        attempt={state.refusal}
      />
    );
  }
  const labels = toolLabels(state.value);
  return (
    <ul className="meridian-callback-tools">
      {state.value.map(({ name, description }) => {
        const checked = selected.includes(name);
        const words = labels.get(name);
        if (onToggle === undefined && !checked) {
          return null;
        }
        return (
          <li key={name}>
            {onToggle === undefined ? (
              words
            ) : (
              <label>
                <input
                  type="checkbox"
                  checked={checked}
                  onChange={() => {
                    onToggle(name);
                  }}
                />
                {words}
              </label>
            )}
            <span>{description}</span>
          </li>
        );
      })}
    </ul>
  );
}
