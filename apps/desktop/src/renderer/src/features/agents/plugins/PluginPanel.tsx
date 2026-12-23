import { useCallback } from "react";
import type { PluginSummary } from "@ai-sidekicks/contracts/plugin";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { PluginChangeReply } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { PluginDetails } from "./PluginDetails.js";
import { PluginQuestion, type PluginChange } from "./PluginQuestion.js";

/** Read details once for an opening and use its declared fields for the install question. */
export function PluginPanel({
  plugin,
  expanded,
  change,
  checking,
  onCancel,
  onSettled,
}: {
  readonly plugin: PluginSummary;
  readonly expanded: boolean;
  readonly change: PluginChange | undefined;
  readonly checking: boolean;
  readonly onCancel: () => void;
  readonly onSettled: (reply: PluginChangeReply) => void;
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
  const details = useDaemonRead(needsDetails ? read : undefined, Number(plugin.installed));
  const settings = useDaemonRead(change === "options" ? readOptions : undefined);
  const fields = change === "install" ? details : change === "options" ? settings : undefined;
  const contents = details.reply?.status === "served" ? details.reply.value : undefined;
  return (
    <>
      {change && (
        <PluginQuestion
          key={change}
          plugin={plugin}
          change={change}
          checking={checking}
          options={
            fields
              ? fields.reply?.status === "served"
                ? fields.reply.value.options
                : undefined
              : []
          }
          onCancel={onCancel}
          onSettled={onSettled}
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
