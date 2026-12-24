import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useCallback, useState, type ReactNode } from "react";
import type {
  ProviderProtectedPath,
  ProviderProtectedPathListResponse,
  ProviderSection,
  ProviderStandingRule,
  ProviderStandingRuleId,
  ProviderStandingRuleListResponse,
} from "@ai-sidekicks/contracts/provider/settings";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { OpenSettingsFile } from "#renderer/components/OpenSettingsFile/OpenSettingsFile.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { providerSentences, refusedActWords } from "#renderer/lib/code-words.js";
import { distributionRefusal, placedPath } from "#renderer/lib/place.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** The provider's active rules and read-only protections, refreshed together after each edit. */
export function ProviderRules({ section }: { readonly section: ProviderSection }): ReactNode {
  const bridge = usePlatformBridge();
  const { name, provider } = section;
  const { reply: rules, retry } = useDaemonRead(
    useCallback(
      (signal: AbortSignal) =>
        callDaemon(bridge, "provider.standingRule.list", { provider }, { signal }),
      [bridge, provider],
    ),
  );
  // The two lists can each start a provider command. Read them in sequence.
  const readPaths = useCallback(
    (signal: AbortSignal) =>
      callDaemon(bridge, "provider.protectedPath.list", { provider }, { signal }),
    [bridge, provider],
  );
  const { reply: paths, retry: retryPaths } = useDaemonRead(
    rules === undefined ? undefined : readPaths,
  );
  const [confirming, setConfirming] = useState<ProviderStandingRuleId>();
  const [saving, setSaving] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal>();

  async function revoke(ruleId: ProviderStandingRuleId): Promise<void> {
    setSaving(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "provider.standingRule.revoke", { provider, ruleId });
    setSaving(false);
    if (reply.status === "refused") {
      setFailure(reply.refusal);
      return;
    }
    setConfirming(undefined);
    retry();
  }

  return (
    <>
      <h4>Standing rules</h4>
      {rules?.status === "served" && (
        <>
          {rules.value.rules.length === 0 && rules.value.ignored.length === 0 && (
            <span>No standing rules for {name}.</span>
          )}
          {rules.value.rules.map((rule) => (
            <div key={rule.ruleId} className="meridian-settings-page__actions">
              <span>
                {rule.decision} · <code>{rule.text}</code>
                {rule.description && <> · {rule.description}</>}
                <span className="meridian-settings-page__aside"> · {sourceOf(rule)}</span>
              </span>
              {rule.scope !== undefined &&
                rule.sourcePath !== undefined &&
                (confirming === rule.ruleId ? (
                  <>
                    Revoke this rule?
                    <button
                      type="button"
                      className="meridian-clickable-word"
                      disabled={saving}
                      onClick={() => void revoke(rule.ruleId)}
                    >
                      Revoke
                    </button>
                    <button
                      type="button"
                      className="meridian-clickable-word"
                      disabled={saving}
                      onClick={() => setConfirming(undefined)}
                    >
                      Cancel
                    </button>
                  </>
                ) : (
                  <button
                    type="button"
                    className="meridian-clickable-word"
                    disabled={saving}
                    onClick={() => setConfirming(rule.ruleId)}
                  >
                    Revoke
                  </button>
                ))}
            </div>
          ))}
          {rules.value.rules.length > 0 && (
            <p className="meridian-settings-page__aside">
              {rules.value.effect === "nextToolCall"
                ? "Applies from the next tool call."
                : "Applies to conversations started after this."}
            </p>
          )}
        </>
      )}
      {failure !== undefined && <Failure refusal={failure} action="revoke this rule" />}
      <Notices section={section} reply={rules} retry={retry} />
      <h4>Protected paths</h4>
      <p className="meridian-settings-page__aside">
        This read-only list includes protected credential files and paths blocked by your global and
        project settings. {name} decides which rules apply when they overlap.
      </p>
      {paths?.status === "served" && (
        <>
          <p className="meridian-settings-page__aside">{paths.value.enforcement}</p>
          {paths.value.entries.map((entry) => (
            <div key={JSON.stringify(entry)}>
              <code>{placedPath(entry.pattern, "place" in entry ? entry.place : undefined)}</code>
              <HoverLabel
                text={"sourcePath" in entry ? entry.sourcePath : undefined}
                textRole="description"
              >
                <span className="meridian-settings-page__aside">
                  {" · "}
                  {pathSources[entry.source]}
                </span>
              </HoverLabel>
            </div>
          ))}
        </>
      )}
      {rules !== undefined && <Notices section={section} reply={paths} retry={retryPaths} />}
    </>
  );
}
type Rules = ProviderStandingRuleListResponse;

type Paths = ProviderProtectedPathListResponse;

const pathSources: Record<ProviderProtectedPath["source"], string> = {
  builtIn: "built in",
  project: "project settings",
  global: "global settings",
  managed: "managed settings",
};

function sourceOf(rule: ProviderStandingRule): string {
  const scope = rule.scope;
  const label =
    scope === undefined
      ? "managed settings"
      : scope.kind === "project"
        ? "project settings"
        : scope.kind === "accountHome"
          ? "account home"
          : "personal settings";
  const file = rule.sourcePath === undefined ? label : `${label} · ${rule.sourcePath}`;
  return placedPath(file, rule.place);
}

function Notices({
  section,
  reply,
  retry,
}: {
  readonly section: ProviderSection;
  readonly reply: DaemonReply<Rules | Paths> | undefined;
  readonly retry: () => void;
}): ReactNode {
  const bridge = usePlatformBridge();
  const clock = useClock();
  if (reply === undefined) {
    return (
      <LoadingNotice clock={clock} placement="inline" title={`Reading ${section.name} settings…`} />
    );
  }
  if (reply.status === "refused") {
    return <Failure refusal={reply.refusal} action="read settings" retry={retry} />;
  }
  return reply.value.ignored.map((row) => {
    const ref = row.openPath === undefined ? undefined : reply.fileRefs?.[row.openPath];
    return (
      <div key={JSON.stringify(row)} className="meridian-settings-page__aside">
        {section.name} ignored{" "}
        {placedPath(row.file ?? `its ${section.settingsFileWord}`, row.place)}
        {" · "}
        {providerSentences(row.message)}
        {ref !== undefined && <OpenSettingsFile onOpen={() => bridge.native.openInEditor(ref)} />}
      </div>
    );
  });
}

function Failure({
  refusal,
  action,
  retry,
}: {
  readonly refusal: ExtendedRefusal;
  readonly action: string;
  readonly retry?: () => void;
}): ReactNode {
  return (
    <InlineRefusal
      code={refusal.code}
      attempt={refusal}
      onTryAgain={retry}
      isQuiet
      detail={distributionRefusal(refusal) ?? refusedActWords(action, refusal)}
    />
  );
}
