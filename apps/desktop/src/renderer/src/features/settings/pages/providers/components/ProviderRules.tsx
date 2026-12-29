import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { sectionControls } from "../targets.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useCallback, useContext, useState, type ReactNode } from "react";
import { ReadVisibilityContext } from "#renderer/components/LoadingNotice/context.js";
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
  const visible = useContext(ReadVisibilityContext);
  const { name, provider } = section;
  const controls = sectionControls(section);
  const {
    reply: rules,
    retry,
    refresh,
  } = useDaemonRead(
    useCallback(
      (signal: AbortSignal) =>
        callDaemon(bridge, "provider.standingRule.list", { provider }, { signal }),
      [bridge, provider],
    ),
    visible ? 0 : "paused",
  );
  // The two lists can each start a provider command. Read them in sequence.
  // On return the old rules still draw while the new command runs.
  const [pausedRules, setPausedRules] = useState<typeof rules>();
  if (!visible && pausedRules !== rules) setPausedRules(rules);
  if (visible && pausedRules && pausedRules !== rules) setPausedRules(undefined);
  const readPaths = useCallback(
    (signal: AbortSignal) =>
      callDaemon(bridge, "provider.protectedPath.list", { provider }, { signal }),
    [bridge, provider],
  );
  const { reply: paths, retry: retryPaths } = useDaemonRead(
    rules === undefined || (rules.status === "refused" && !retry) ? undefined : readPaths,
    visible && pausedRules !== rules ? 0 : "paused",
  );
  const [change, setChange] = useState<Revoke>();
  const saving = change?.phase === "saving";

  async function revoke(ruleId: ProviderStandingRuleId): Promise<void> {
    setChange({ ruleId, phase: "saving" });
    const reply = await callDaemon(bridge, "provider.standingRule.revoke", { provider, ruleId });
    if (reply.status === "refused") {
      setChange({ ruleId, phase: "failed", refusal: reply.refusal });
      return;
    }
    setChange(undefined);
    refresh();
  }

  return (
    <>
      <h4 tabIndex={-1} {...settingsControlAnchor(controls.standing)}>
        {controls.standing.label}
      </h4>
      {rules?.status === "served" && (
        <>
          {rules.value.rules.length === 0 && rules.value.ignored.length === 0 && (
            <span>No standing rules for {name}</span>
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
                (change?.ruleId === rule.ruleId ? (
                  <>
                    {change.phase === "failed" ? (
                      <Failure
                        refusal={change.refusal}
                        action="revoke this rule"
                        retry={() => void revoke(rule.ruleId)}
                      />
                    ) : (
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
                      </>
                    )}
                    <button
                      type="button"
                      className="meridian-clickable-word"
                      disabled={saving}
                      onClick={() => setChange(undefined)}
                    >
                      Cancel
                    </button>
                  </>
                ) : (
                  <button
                    type="button"
                    className="meridian-clickable-word"
                    disabled={saving}
                    onClick={() => setChange({ ruleId: rule.ruleId, phase: "confirm" })}
                  >
                    Revoke
                  </button>
                ))}
            </div>
          ))}
          {rules.value.rules.length > 0 && (
            <p className="meridian-settings-page__aside">
              {rules.value.effect === "nextToolCall"
                ? "Applies from the next tool call"
                : "Applies to new conversations"}
            </p>
          )}
        </>
      )}
      <Notices section={section} reply={rules} retry={retry} />
      <h4 tabIndex={-1} {...settingsControlAnchor(controls.protected)}>
        {controls.protected.label}
      </h4>
      <p className="meridian-settings-page__aside">{controls.protected.hint}</p>
      {paths?.status === "served" && (
        <>
          <p className="meridian-settings-page__aside">
            {providerSentences(paths.value.enforcement)}
          </p>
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
      {rules !== undefined && (
        <Notices
          section={section}
          reply={paths}
          retry={retryPaths}
          shown={rules.status === "served" ? rules.value.ignored : []}
        />
      )}
    </>
  );
}

type Revoke =
  | { readonly ruleId: ProviderStandingRuleId; readonly phase: "confirm" | "saving" }
  | {
      readonly ruleId: ProviderStandingRuleId;
      readonly phase: "failed";
      readonly refusal: ExtendedRefusal;
    };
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
  shown = [],
}: {
  readonly section: ProviderSection;
  readonly reply: DaemonReply<Rules | Paths> | undefined;
  readonly retry: (() => void) | undefined;
  readonly shown?: Rules["ignored"];
}): ReactNode {
  const clock = useClock();
  const { openInEditor } = usePlatformBridge().native;
  if (reply === undefined) {
    return (
      <LoadingNotice clock={clock} placement="inline" title={`Reading ${section.name} settings…`} />
    );
  }
  if (reply.status === "refused") {
    return <Failure refusal={reply.refusal} action="read settings" retry={retry} />;
  }
  const visible = new Set(shown.map((row) => JSON.stringify(row)));
  return reply.value.ignored.map((row) => {
    const key = JSON.stringify(row);
    if (visible.has(key)) return null;
    visible.add(key);
    const ref = row.openPath === undefined ? undefined : reply.fileRefs?.[row.openPath];
    return (
      <div key={key} className="meridian-settings-page__aside">
        {row.file === undefined
          ? placedPath(`${section.name} settings`, row.place)
          : `${section.name} · ${placedPath(row.file, row.place)}`}
        {" · "}
        {providerSentences(row.message)}
        {ref !== undefined && <OpenSettingsFile openInEditor={openInEditor} file={ref} />}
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
  readonly action: "read settings" | "revoke this rule";
  readonly retry?: (() => void) | undefined;
}): ReactNode {
  return (
    <InlineRefusal
      code={refusal.code}
      attempt={refusal}
      onTryAgain={retry}
      isQuiet={action === "read settings"}
      detail={distributionRefusal(refusal) ?? refusedActWords(action, refusal)}
    />
  );
}
