import { useCallback } from "react";
import type { PluginSummary } from "@ai-sidekicks/contracts/plugin";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { PluginSubmission } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { PluginDetails } from "./PluginDetails.js";
import { PluginQuestion, type PluginChange } from "./PluginQuestion.js";

/** Refresh open questions with the catalog so the provider's current fields stay in use. */
export function PluginPanel({
  plugin,
  revision,
  expanded,
  change,
  submission,
  onCancel,
  onSaved,
}: {
  readonly plugin: PluginSummary;
  readonly revision: number;
  readonly expanded: boolean;
  readonly change: PluginChange | undefined;
  readonly submission: PluginSubmission;
  readonly onCancel: () => void;
  readonly onSaved: () => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const { provider, id } = plugin;
  const read = useCallback(
    (signal: AbortSignal) => callDaemon(bridge, "plugin.read", { provider, id }, { signal }),
    [bridge, provider, id],
  );
  const readOptions = useCallback(
    (signal: AbortSignal) =>
      callDaemon(bridge, "plugin.options.read", { provider, id }, { signal }),
    [bridge, provider, id],
  );
  const needsDetails = expanded || change === "install";
  const details = useDaemonRead(needsDetails ? read : undefined, revision);
  const settings = useDaemonRead(change === "options" ? readOptions : undefined, revision);
  const fields = change === "install" ? details : change === "options" ? settings : undefined;
  const contents = details.reply?.status === "served" ? details.reply.value : undefined;
  return (
    <>
      {change && (
        <PluginQuestion
          key={change}
          plugin={plugin}
          change={change}
          submission={submission}
          options={
            fields
              ? fields.reply?.status === "served"
                ? fields.reply.value.options
                : undefined
              : []
          }
          onCancel={onCancel}
          onSaved={onSaved}
        >
          {fields &&
            (fields.reply === undefined ? (
              <LoadingNotice title="Loading…" clock={clock} />
            ) : fields.reply.status === "refused" ? (
              <PluginRefusal refusal={fields.reply.refusal} retry={fields.retry} />
            ) : null)}
        </PluginQuestion>
      )}
      {expanded &&
        (contents ? (
          <PluginDetails plugin={plugin} details={contents} />
        ) : (
          change !== "install" &&
          (details.reply?.status === "refused" ? (
            <PluginRefusal refusal={details.reply.refusal} retry={details.retry} />
          ) : (
            <LoadingNotice title="Loading…" clock={clock} />
          ))
        ))}
    </>
  );
}
