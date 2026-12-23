// The Providers page over this window's bridge. The registry read, the sign-in, its
// cancellation, the token registration, the account check and the default move go through
// `callDaemon`, which takes each reply as the method's generated type. The service's
// status names the pasted token's storage and the wake helper shared by all accounts.
// The registry's tail, opened before the first read, reaches the account fold through
// `ProviderAccountDeliveries`: each read's snapshot is loaded into the fold with the tail held
// across it, and the page draws the fold's accounts and quota rows, the read's readiness, and
// the newest sign-in the tail reported finished.

import { useCallback, useEffect, useMemo, useReducer, useState, type ReactNode } from "react";

import type {
  ProviderAccountListResponse,
  ProviderAccountNotification,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { ACCOUNT_LIST_READ_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import type { Clock } from "#renderer/lib/clock.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { PROVIDER_ACCOUNT_NOTICE_STREAM } from "#shared/daemon/streams.js";
import { ProviderAccountDeliveries } from "#renderer/services/provider-accounts/deliveries.js";
import { unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { ProviderAccountFold } from "#renderer/store/provider-accounts/fold.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerSectionOf } from "#renderer/store/providers/name.js";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { secretsPlaceOf } from "./secrets-place.js";
import type { AccountListReading } from "./account-readout.js";
import { ProvidersPage, type AccountOperations } from "./ProvidersPage.js";

/** Names the registry read in a refusal, so a failure says which read failed. */
const ACCOUNT_REGISTRY_READ_ORIGIN = "provider-accounts";

/** What the body is handed before the first read has landed. */
const UNREAD_REGISTRY: AccountListReading = { phase: "reading" };

/** The Providers page, its reads and verbs answered by the daemon this window reaches. */
export function ProvidersMount({
  selection,
}: {
  readonly selection?: string | undefined;
}): ReactNode {
  const bridge = usePlatformBridge();
  // The scenario's frozen clock under the fixture, the real one otherwise.
  const clock = useClock();
  const [openingOrdinal, setOpeningOrdinal] = useState(0);
  // The fold moves in place, so a frame that moved it is published by drawing again.
  const [, publishFoldChange] = useReducer((changeCount: number) => changeCount + 1, 0);
  // The sections the service's list holds now, read by the fold as each account arrives. A ref,
  // so a provider's changed section reaches the next account without reopening the registry.
  const sections = useProviderSections();
  // Only this page asks for fresh command readings. Its replies also reach the shared feed.
  const refresh = useDaemonRead(
    useCallback(
      (signal: AbortSignal) =>
        callDaemon(bridge, "provider.list", { checkRunning: true }, { signal }),
      [bridge],
    ),
  );
  const providerSections = useLatestRef(sections);
  // The bridge is a dependency because the clock forwards to the current bridge, and the ordinal
  // because a person asking again after a refused read opens a fresh one.
  const {
    value: { registryRead, fold, deliveries },
  } = useSubjectScopedResource<AccountRegistry>(
    bridge,
    String(openingOrdinal),
    () =>
      createAccountRegistry(bridge, clock, publishFoldChange, (provider) =>
        providerSectionOf(providerSections.current, provider),
      ),
    {
      dispose: ({ registryRead: read }) => read.dispose(),
      isClosed: ({ registryRead: read }) => read.isDisposed,
    },
  );
  useEffect(() => {
    registryRead.start();
  }, [registryRead]);
  const requestRegistryRead = useCallback(() => {
    registryRead.refresh("terminal-event");
  }, [registryRead]);
  const operations = useMemo(() => accountOperationsOver(bridge), [bridge]);
  const status = useDaemonRead(
    useCallback(
      (signal: AbortSignal) => callDaemon(bridge, "daemon.status.read", {}, { signal }),
      [bridge],
    ),
  );
  const machine = status.reply?.status === "served" ? status.reply.value : undefined;

  const state = usePushDrivenRead(registryRead);
  if (state.kind === "failed") {
    return (
      <InlineRefusal
        code={state.refusal.code}
        detail={ACCOUNT_LIST_READ_WORDS.refused}
        onTryAgain={() => {
          setOpeningOrdinal((held) => held + 1);
        }}
      />
    );
  }
  const registry: AccountListReading =
    state.kind === "not-loaded"
      ? UNREAD_REGISTRY
      : {
          phase: "read",
          accounts: fold.accounts(),
          readiness: state.value.readiness,
          usageWindows: fold.usageWindows(),
          signIns: deliveries.signIns,
          secretsPlace: machine === undefined ? undefined : secretsPlaceOf(machine.secretsFile),
          wakeHelper: machine?.wakeHelper,
        };
  return (
    <>
      {refresh.reply?.status === "refused" && (
        <InlineRefusal
          code={refresh.reply.refusal.code}
          detail="Couldn't check provider commands"
          onTryAgain={refresh.retry}
        />
      )}
      <ProvidersPage
        selection={selection}
        registry={registry}
        requestRegistryRead={requestRegistryRead}
        operations={operations}
        refreshWakeHelper={status.retry}
      />
      {status.reply?.status === "refused" && (
        <InlineRefusal
          code={status.reply.refusal.code}
          detail="Couldn't check credential storage and wake settings"
          onTryAgain={status.retry}
        />
      )}
    </>
  );
}

/** The registry read, the fold its snapshots and tail frames land in, and the tail's deliveries. */
interface AccountRegistry {
  readonly registryRead: PushDrivenRead<ProviderAccountListResponse>;
  readonly fold: ProviderAccountFold;
  readonly deliveries: ProviderAccountDeliveries;
}

/**
 * The registry, constructed by the mount that owns its lifetime and disposed with it. A read
 * holds the tail from before it is sent until its snapshot is loaded, so a frame that crossed it
 * lands on top of the snapshot rather than under it. A superseded read loads nothing and leaves
 * its held frames to the read that replaced it; a refused one still applies them.
 */
function createAccountRegistry(
  bridge: PlatformBridge,
  clock: Clock,
  publishFoldChange: () => void,
  sectionOfProvider: (provider: ProviderId) => ProviderSection,
): AccountRegistry {
  const fold = new ProviderAccountFold();
  // A frame that moved the fold is drawn at once and asks for a fresh read, since the readiness
  // projection is read-time; a hold that overflowed asks for a read that supersedes the one in
  // flight.
  const deliveries = new ProviderAccountDeliveries(fold, sectionOfProvider, {
    onChanged: () => {
      publishFoldChange();
      registryRead.refresh("terminal-event");
    },
    onSupersededRead: () => {
      registryRead.refresh("terminal-event");
    },
  });
  const registryRead = new PushDrivenRead<ProviderAccountListResponse>({
    clock,
    origin: ACCOUNT_REGISTRY_READ_ORIGIN,
    read: async (signal) => {
      deliveries.beginHold();
      let registry: ProviderAccountListResponse;
      try {
        registry = unwrapDaemonReply(
          await callDaemon(bridge, "provider.account.list", {}, { signal }),
        );
      } catch (error) {
        if (!signal.aborted) {
          deliveries.releaseHold();
        }
        throw error;
      }
      if (!signal.aborted) {
        loadRegistrySnapshot(fold, deliveries, registry, sectionOfProvider);
        deliveries.releaseHold();
      }
      return registry;
    },
    // A tail opened again after it ended reads again, since a change in the gap went unheard.
    subscribe: (onChange) =>
      openReopeningSubscription({
        signal: bridge.transportReconnect,
        subject: PROVIDER_ACCOUNT_NOTICE_STREAM,
        open: (deliver, onEnded) =>
          bridge.daemon.subscribe(PROVIDER_ACCOUNT_NOTICE_STREAM, {}, deliver, onEnded),
        onFrame: (frame) => {
          deliveries.deliver(frame as ProviderAccountNotification);
        },
        onReopened: () => {
          // A registry snapshot cannot replay a missed prompt or completion.
          deliveries.signIns.emit({ kind: "reopened" });
          onChange();
        },
      }),
  });
  return { registryRead, fold, deliveries };
}

/**
 * Make the fold hold what one registry snapshot says: an account the snapshot no longer carries
 * is forgotten with its readings, every carried account is written whole, and every reading is
 * merged under the fold's own supersession rule.
 */
function loadRegistrySnapshot(
  fold: ProviderAccountFold,
  deliveries: ProviderAccountDeliveries,
  registry: ProviderAccountListResponse,
  sectionOfProvider: (provider: ProviderId) => ProviderSection,
): void {
  const carried = new Set(registry.accounts.map((account) => account.accountId));
  for (const account of fold.accounts()) {
    if (!carried.has(account.accountId)) {
      fold.forgetAccount(account.accountId);
    }
  }
  for (const account of registry.accounts) {
    fold.putAccount(account, sectionOfProvider(account.provider));
  }
  fold.retainUsageWindows(registry.usageWindows);
  for (const usageWindow of registry.usageWindows) {
    deliveries.mergeUsageWindow(usageWindow);
  }
}

/** The verbs the body drives, over one bridge; a refused reply rejects with the refusal. */
function accountOperationsOver(bridge: PlatformBridge): AccountOperations {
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
    setCurrent: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "provider.account.current.update", request)),
  };
}
