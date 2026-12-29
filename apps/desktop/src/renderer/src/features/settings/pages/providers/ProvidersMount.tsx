// The Providers page shares the registry with the rest of the window. Only this page checks
// the running commands and reads the local credential storage and wake helper.

import { useCallback, useContext, useMemo, type ReactNode } from "react";

import type { SettingsPageContext } from "#renderer/features/settings/types.js";
import { ReadVisibilityContext } from "#renderer/components/LoadingNotice/context.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useProviderAccountRead } from "#renderer/services/provider-accounts/hooks/useProviderAccountRead.js";
import type { ProviderAccountRead } from "#renderer/services/provider-accounts/reading.js";
import { listedAccountRegistry } from "#renderer/store/provider-accounts/fold.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { secretsPlaceOf } from "./secrets-place.js";
import type { AccountListReading } from "./account-readout.js";
import { ProvidersPage, type AccountOperations } from "./ProvidersPage.js";

/** The Providers page, its reads and verbs answered by the daemon this window reaches. */
export function ProvidersMount({
  selection,
  openSessions,
}: {
  readonly selection?: string | undefined;
  readonly openSessions?: SettingsPageContext["openSessions"] | undefined;
}): ReactNode {
  const bridge = usePlatformBridge();
  const visible = useContext(ReadVisibilityContext);
  const { read, state, failure } = useProviderAccountRead(bridge, useBridgeClock());
  const sections = useProviderSections();
  // Only this page asks for fresh command readings. Its replies also reach the shared feed.
  const refresh = useDaemonRead(
    useCallback(
      (signal: AbortSignal) =>
        callDaemon(bridge, "provider.list", { checkRunning: true }, { signal }),
      [bridge],
    ),
    visible ? 0 : "paused",
  );
  const requestRegistryRead = useCallback(() => read.refresh("terminal-event"), [read]);
  const operations = useMemo(() => accountOperationsOver(bridge, read), [bridge, read]);
  const preferences = useMachineSettings(bridge);
  const status = useDaemonRead(
    useCallback(
      (signal: AbortSignal) => callDaemon(bridge, "daemon.status.read", {}, { signal }),
      [bridge],
    ),
    visible
      ? Number(
          preferences.settings.wakeForWindowStart && !preferences.isPending("wakeForWindowStart"),
        )
      : "paused",
  );
  const machine = status.reply?.status === "served" ? status.reply.value : undefined;

  const value = state.kind === "loaded" ? state.value : state.lastRegistry;
  const registry: AccountListReading =
    value === undefined
      ? failure
        ? { phase: "failed", failure }
        : { phase: "reading" }
      : {
          phase: "read",
          failure,
          ...listedAccountRegistry(value, sections),
          readiness: value.readiness,
          signIns: read.signIns,
          secretsPlace: machine === undefined ? undefined : secretsPlaceOf(machine.secretsFile),
        };
  return (
    <>
      {refresh.reply?.status === "refused" && (
        <InlineRefusal
          isQuiet
          code={refresh.reply.refusal.code}
          detail="Couldn't check provider commands"
          onTryAgain={refresh.retry}
        />
      )}
      <ProvidersPage
        selection={selection}
        openSessions={openSessions}
        registry={registry}
        requestRegistryRead={requestRegistryRead}
        operations={operations}
        preferences={preferences}
        wakeHelper={machine?.wakeHelper}
      />
      {status.reply?.status === "refused" && (
        <InlineRefusal
          isQuiet
          code={status.reply.refusal.code}
          detail="Couldn't check credential storage and wake settings"
          onTryAgain={status.retry}
        />
      )}
    </>
  );
}

/** The verbs the body drives, over one bridge; a refused reply rejects with the refusal. */
function accountOperationsOver(
  bridge: PlatformBridge,
  read: ProviderAccountRead,
): AccountOperations {
  return {
    signIn: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "provider.account.signIn", request)),
    submitSignInCode: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "provider.account.signInCode.submit", request)),
    cancelSignIn: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "provider.account.signInAttempt.cancel", request)),
    register: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "provider.account.register", request)),
    probe: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "provider.account.probe", request)),
    setCurrent: async ({ accountId }) => unwrapDaemonReply(await read.setCurrent(accountId)),
  };
}
