import { Fragment, useMemo, useState } from "react";
import type { SessionMemoryReadResponse } from "@ai-sidekicks/contracts/session/inspector";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { readLeadProviderId } from "#renderer/services/daemon/session/event/agents.js";
import { autoMemoryChoice, toggleAutoMemory } from "#renderer/services/daemon/session/inspector.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectStandingEvents } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { SourcePath, type SourceFiles } from "./SourcePath.js";

/** Show the saved switch alongside the provider's current answer and paths. */
export function MemorySection({
  session,
  memory,
  fileRefs,
  isWorking,
}: {
  readonly session: SessionStore;
  readonly memory: SessionMemoryReadResponse | undefined;
  readonly fileRefs: SourceFiles;
  readonly isWorking: boolean;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const providers = useProviderSections();
  const standing = useSessionStore(session, selectStandingEvents);
  const lead = useMemo(() => readLeadProviderId(standing), [standing]);
  const name = lead === undefined ? undefined : providerNameOf(providers, lead);
  const [saving, setSaving] = useState(false);
  const [failure, setFailure] = useState<{
    readonly words: string;
    readonly at: SessionMemoryReadResponse | undefined;
    readonly waiting: boolean;
  }>();
  const [changed, setChanged] = useState<SessionMemoryReadResponse["autoMemory"]>();
  // Allow the press its own reread. Keep the explanation beside an unread result
  // until a successful refresh, including one from a new payer or a slash command.
  if (failure !== undefined && failure.at !== memory) {
    setFailure(
      memory === undefined || (failure.waiting && failure.at?.home === memory.home)
        ? { words: failure.words, at: memory, waiting: false }
        : undefined,
    );
  }

  async function toggle(prior: SessionMemoryReadResponse): Promise<void> {
    setFailure(undefined);
    setSaving(true);
    const result = await toggleAutoMemory(bridge, prior.sessionId, prior.autoMemory, session);
    setSaving(false);
    // Let the provider's next reading settle the switch before accepting a second press.
    setChanged(prior.autoMemory);
    if (result.status === "refused") {
      setFailure({
        words: refusedActWords("change auto memory", result.refusal),
        at: prior,
        waiting: true,
      });
    }
  }
  const explanation =
    failure === undefined ? null : (
      <AnnouncedLine
        element="div"
        politeness="assertive"
        className="meridian-inspection__note"
        words={failure.words}
      />
    );
  if (memory === undefined) {
    return (
      <>
        <UnreadAutoMemory />
        {explanation}
      </>
    );
  }
  const { reading, enabledAtNextTurn } = memory.autoMemory;
  const choice = autoMemoryChoice(memory.autoMemory);
  if (reading.state === "listedAtNextStart" && choice === undefined) {
    return (
      <>
        <span className="meridian-inspection__note">Listed from the next message</span>
        {explanation}
      </>
    );
  }
  return (
    <>
      {choice === undefined ? (
        <UnreadAutoMemory />
      ) : (
        <div className="meridian-inspection__switch">
          <Switch
            label="Auto memory"
            checked={choice}
            disabled={saving || changed === memory.autoMemory}
            onCheckedChange={() => void toggle(memory)}
          />
          <span>{memorySetting(reading.enabled, choice, enabledAtNextTurn, isWorking)}</span>
        </div>
      )}
      {explanation}
      {memory.entries.map(({ path, sharedProject }) => (
        <Fragment key={path}>
          {sharedProject === true ? (
            <span className="meridian-inspection__note">
              {name === undefined
                ? "Project notes shared across accounts"
                : "Project notes shared across your " + name + " accounts"}
            </span>
          ) : null}
          <SourcePath path={path} fileRefs={fileRefs} />
        </Fragment>
      ))}
      {memory.listedAtNextStart ? (
        <span className="meridian-inspection__note">Listed from the next message</span>
      ) : null}
      <HoverLabel text={memory.home} textRole="description">
        <span className="meridian-inspection__note">
          {memory.homeScope === "sharedAcrossAccounts"
            ? name === undefined
              ? "Provider store shared across your accounts"
              : "Provider store shared across your " + name + " accounts"
            : "This account’s own provider store"}
        </span>
      </HoverLabel>
    </>
  );
}

/** The row stays in place until the next opening can ask the provider again. */
function UnreadAutoMemory(): React.JSX.Element {
  return (
    <div className="meridian-inspection__switch">
      <span>Auto memory</span>
      <span>Couldn't load</span>
    </div>
  );
}

function memorySetting(
  enabled: boolean | undefined,
  choice: boolean,
  pending: boolean | undefined,
  isWorking: boolean,
): string {
  if (pending === undefined) {
    const current = enabled === undefined ? "State unavailable" : enabled ? "On" : "Off";
    return choice === enabled ? current : current + (choice ? " · On saved" : " · Off saved");
  }
  if (isWorking) return pending ? "on when this run ends" : "off when this run ends";
  return pending ? "On from the next turn" : "Off from the next turn";
}
