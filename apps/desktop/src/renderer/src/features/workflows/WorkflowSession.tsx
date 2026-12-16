import type { WorkflowSessionProps } from "#renderer/registries/workflows.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useChunkLoad } from "#renderer/hooks/useChunkLoad.js";
import { MemoizedLoad } from "#renderer/lib/memoized-load.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";

const activityLoader = new MemoizedLoad(() => import("./runs/RunActivity.js"));

/** A conversation with no workflow activity never downloads the run reader. */
export function WorkflowSession(props: WorkflowSessionProps): React.JSX.Element {
  const clock = useClock();
  const { state, retry, attempt } = useChunkLoad(activityLoader, "workflow-activity");
  if (state.status === "failed") {
    return (
      <Nothing
        kind="error"
        title="Couldn't load runs"
        placement="block"
        action={<TryAgainButton onPress={retry} />}
        attempt={attempt}
      />
    );
  }
  if (state.status !== "loaded")
    return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  const { RunActivity } = state.module;
  return <RunActivity {...props} />;
}
