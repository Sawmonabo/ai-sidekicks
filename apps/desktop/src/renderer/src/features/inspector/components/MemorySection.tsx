import { useMemo, useState } from "react";
import type { SessionMemoryReadResponse } from "@ai-sidekicks/contracts/session/inspector";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { readLeadProviderId } from "#renderer/services/daemon/session/event/agents.js";
import { toggleAutoMemory } from "#renderer/services/daemon/session/inspector.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectStandingEvents } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { SourcePath, type SourceFiles } from "./SourcePath.js";

/** Show the provider's own switch and paths. A pending change applies on the next turn. */
export function MemorySection({
  session,
  memory,
  fileRefs,
}: {
  readonly session: SessionStore;
  readonly memory: SessionMemoryReadResponse;
  readonly fileRefs: SourceFiles;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const providers = useProviderSections();
  const standing = useSessionStore(session, selectStandingEvents);
  const lead = useMemo(() => readLeadProviderId(standing), [standing]);
  const name = lead === undefined ? undefined : providerNameOf(providers, lead);
  const [saving, setSaving] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [changed, setChanged] = useState<SessionMemoryReadResponse["autoMemory"]>();
  const { reading, enabledAtNextTurn } = memory.autoMemory;

  async function toggle(): Promise<void> {
    setFailure(undefined);
    setSaving(true);
    const result = await toggleAutoMemory(bridge, memory.sessionId, memory.autoMemory, session);
    setSaving(false);
    if (result.status === "refused") {
      setFailure(refusedActWords("change auto memory", result.refusal));
    } else {
      // Let the provider's next reading settle the switch before accepting a second press.
      setChanged(memory.autoMemory);
    }
  }
  return (
    <>
      {reading.state === "listedAtNextStart" ? null : (
        <div className="meridian-inspection__switch">
          {reading.state === "unread" ? (
            <>
              <span>Auto memory</span>
              <span>Couldn't load</span>
            </>
          ) : (
            <>
              <Switch
                label="Auto memory"
                checked={enabledAtNextTurn ?? reading.enabled}
                disabled={saving || changed === memory.autoMemory || !reading.canChange}
                onCheckedChange={() => void toggle()}
              />
              <span>
                {(enabledAtNextTurn ?? reading.enabled) ? "On" : "Off"}
                {enabledAtNextTurn === undefined ? null : " from the next turn"}
              </span>
            </>
          )}
        </div>
      )}
      {reading.state === "read" && !reading.canChange && reading.status !== undefined ? (
        <span className="meridian-inspection__note">{reading.status}</span>
      ) : null}
      {failure === undefined ? null : (
        <AnnouncedLine
          element="div"
          politeness="assertive"
          className="meridian-inspection__note"
          words={failure}
        />
      )}
      {memory.entries.map(({ path }) => (
        <SourcePath key={path} path={path} fileRefs={fileRefs} />
      ))}
      {memory.listedAtNextStart || reading.state === "listedAtNextStart" ? (
        <span className="meridian-inspection__note">Listed from the next message</span>
      ) : null}
      <HoverLabel text={memory.home} textRole="description">
        <span className="meridian-inspection__note">
          {memory.homeScope === "sharedAcrossAccounts"
            ? name === undefined
              ? "Shared across your accounts"
              : "Shared across your " + name + " accounts"
            : "This account's own store under ~/.ai-sidekicks/accounts · Import terminal memories from Settings › Providers"}
        </span>
      </HoverLabel>
    </>
  );
}
