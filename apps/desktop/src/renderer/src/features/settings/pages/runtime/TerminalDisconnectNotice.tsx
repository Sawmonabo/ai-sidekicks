import { useCallback, type ReactNode } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** The terminal sessions a stop or restore will disconnect, in each provider's own words. */
export function TerminalDisconnectNotice(): ReactNode {
  const bridge = usePlatformBridge();
  const read = useCallback(
    (signal: AbortSignal) => callDaemon(bridge, "provider.terminalSession.list", {}, { signal }),
    [bridge],
  );
  const { reply, retry } = useDaemonRead(read);
  if (reply === undefined) return null;
  if (reply.status === "refused") {
    return (
      <InlineRefusal
        code={reply.refusal.code}
        detail="Couldn't check which terminal sessions will disconnect."
        isQuiet
        onTryAgain={retry}
      />
    );
  }
  const { sessions, providers } = reply.value;
  const counts = new Map<string, number>();
  for (const { provider } of sessions) counts.set(provider, (counts.get(provider) ?? 0) + 1);
  return providers.map(({ provider, name, resumeCommand }) => {
    const count = counts.get(provider);
    if (count === undefined) return null;
    const lead = `${formatCount(count)} ${name} ${count === 1 ? "session" : "sessions"} in a terminal will disconnect. To use one again, run`;
    return (
      <AnnouncedLine
        key={provider}
        element="p"
        className="meridian-settings-page__aside"
        words={`${lead} ${resumeCommand} in its terminal.`}
        politeness="polite"
      >
        {lead} <WireFigure value={resumeCommand} /> in its terminal.
      </AnnouncedLine>
    );
  });
}
