import "./ProvidersPage.css";

import { useEffect, useState, useSyncExternalStore, type ReactNode } from "react";
import type { ProviderAccountSignInRequest } from "@ai-sidekicks/contracts/provider/account/sign-in";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { CONTROLLER_DISPOSAL } from "#renderer/lib/subject-scoped/disposal.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { providerAccountControlId, providerAccountTarget } from "#renderer/routing/readers.js";
import { signInRequests, commandRequests } from "#renderer/registries/screens/provider-settings.js";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import { ProviderCommands } from "./command/ProviderCommands.js";
import { TokenResupplyForm } from "./components/Token/TokenResupplyForm.js";
import { ProviderSignInButton } from "./components/ProviderSignInButton.js";
import { readCarriedLoginRemedy } from "#renderer/services/provider-accounts/refusal-details.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { useSettingsControlLanding } from "../../hooks/useSettingsControlLanding.js";
import { useRowEdit } from "../../hooks/useRowEdit.js";
import { hasPastedCredential, type AccountListReading } from "./account-readout.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { ACCOUNT_LIST_READ_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { AccountDetail } from "./components/Account/AccountDetail.js";
import { AccountActions } from "./components/Account/AccountActions.js";
import { RemoveAccount, RemovedAccountFailure } from "./components/Account/RemoveAccount.js";
import { ProviderUsage } from "./components/ProviderUsage.js";
import { readinessForProvider } from "./quota-rows.js";
import { ReadinessRow } from "./components/ReadinessRow.js";
import {
  signInTargetKey,
  startProviderSignIn,
  type ProviderSignInCodeCall,
  type ProviderAccountSignInCall,
  type ProviderAccountSignInCancelCall,
  type ProviderAccountProbeCall,
  type ProviderAccountSetCurrentCall,
  type ProviderAccountRegisterCall,
} from "./sign-in/flow.js";
import { AccountDefaultControl } from "./components/Account/AccountDefaultControl.js";
import { useAccountDefaultMove } from "./hooks/useAccountDefaultMove.js";
import { ProviderImport } from "./import/ProviderImport.js";
import { ProviderSignInCard } from "./components/ProviderSignInCard.js";
import { ProviderSignInFlowTracker, runningSignInKey } from "./sign-in/tracker.js";
import { TokenRegistrationForm } from "./components/Token/TokenRegistrationForm.js";

/** The daemon verbs the page drives. Held stable by the caller. */
export interface AccountOperations {
  readonly signIn: ProviderAccountSignInCall;
  readonly submitSignInCode: ProviderSignInCodeCall;
  readonly cancelSignIn: ProviderAccountSignInCancelCall;
  readonly register: ProviderAccountRegisterCall;
  readonly probe: ProviderAccountProbeCall;
  readonly setCurrent: ProviderAccountSetCurrentCall;
}

/**
 * The Providers page: the registry, the sign-in flow and the token registration
 * form, drawn from the reading and the verbs it is handed.
 */
export function ProvidersPage(props: {
  readonly selection?: string | undefined;
  readonly registry: AccountListReading;
  /** Asks for a fresh registry read once a sign-in flow has ended. Held stable by the caller. */
  readonly requestRegistryRead: () => void;
  readonly operations: AccountOperations;
  readonly refreshWakeHelper?: () => void;
}): ReactNode {
  const { registry, requestRegistryRead, operations } = props;
  // The scenario's frozen clock under the fixture, so an observation's age is measured on the
  // clock the scenario drives.
  const clock = useClock();
  const bridge = usePlatformBridge();
  // A removal notice can take the row off the page before its cleanup refusal arrives.
  const removal = useRowEdit();
  const [removing, setRemoving] = useState<ListedProviderAccount>();
  const { value: selection, publish: setSelection } = useSubjectScopedState<
    ListedProviderAccount | undefined
  >(operations, props.selection, () => undefined);
  const { value: providerSignInFlowTracker } = useSubjectScopedResource<ProviderSignInFlowTracker>(
    operations,
    "sign-in",
    () =>
      new ProviderSignInFlowTracker({
        startProviderSignIn: (target) => startProviderSignIn(operations.signIn, target),
        cancelProviderSignIn: async (attempt) => {
          await operations.cancelSignIn({ attemptId: attempt.attemptId });
        },
        onFlowSettled: requestRegistryRead,
      }),
    CONTROLLER_DISPOSAL,
  );
  const signIns = registry.phase === "read" ? registry.signIns : undefined;
  useEffect(
    () =>
      signIns?.subscribe((event) => {
        if (event.kind === "signInCompleted") {
          providerSignInFlowTracker.noteSignInCompleted(event);
        } else if (event.kind === "reopened") {
          providerSignInFlowTracker.noteSubscriptionReopened();
        } else {
          providerSignInFlowTracker.noteCodeRequested(event);
        }
      }),
    [signIns, providerSignInFlowTracker],
  );
  const owner = useOwnerWindow();
  const [target, setTarget] = useState<ProviderPlaceRequest>();
  const [requested, setRequested] = useState<ListedProviderAccount>();
  useEffect(() => {
    if (registry.phase !== "read") return;
    const command = commandRequests.take(owner);
    if (command !== undefined) setTarget(command);
    const account = signInRequests.take(owner);
    if (account === undefined) return;
    const requestedAccount = registry.accounts.find((item) => item.accountId === account);
    if (requestedAccount === undefined) return;
    setRequested(requestedAccount);
    setSelection(requestedAccount);
    if (!hasPastedCredential(requestedAccount)) {
      providerSignInFlowTracker.start({ accountId: requestedAccount.accountId });
    }
  }, [owner, providerSignInFlowTracker, registry, setSelection]);
  const signIn = useSyncExternalStore(
    (onStoreChange: () => void) => providerSignInFlowTracker.subscribe(onStoreChange),
    () => providerSignInFlowTracker.snapshot(),
    () => providerSignInFlowTracker.snapshot(),
  );
  const { move: defaultMove, setAsDefault } = useAccountDefaultMove(
    operations.setCurrent,
    requestRegistryRead,
  );

  const providerSections = useProviderSections();
  const destination = providerAccountTarget(props.selection, providerSections);
  const accountTarget =
    registry.phase === "read"
      ? registry.accounts.find((account) => {
          if (destination === undefined) return account.accountId === props.selection;
          if (account.provider !== destination.provider) return false;
          return destination.accountId === undefined
            ? account.isDefault
            : account.accountId === destination.accountId;
        })
      : undefined;
  const [body, setBody] = useState<HTMLDivElement | null>(null);
  useSettingsControlLanding({
    pageBody: body,
    pageId: "providers",
    controlId:
      providerSections.find(({ provider }) => provider === props.selection)?.provider ??
      accountTarget?.accountId ??
      (destination === undefined ? undefined : providerAccountControlId(destination.provider)),
    hitOrdinal: 0,
  });
  if (registry.phase === "reading") {
    return (
      <LoadingNotice clock={clock} placement="block" title={ACCOUNT_LIST_READ_WORDS.reading} />
    );
  }
  const selected =
    registry.accounts.find((account) => account.accountId === selection?.accountId) ??
    accountTarget ??
    (destination === undefined ? registry.accounts[0] : undefined);
  const chooseAccount = (account: ListedProviderAccount): void => {
    setSelection(account);
    // The current mark can still describe the account a pending switch is leaving.
    const shouldMove =
      defaultMove.kind === "moving"
        ? defaultMove.accountId !== account.accountId
        : !account.isDefault;
    if (shouldMove) setAsDefault(account.accountId);
  };
  const renderSignIn = (target: ProviderAccountSignInRequest, offered = true): ReactNode => {
    const key = signInTargetKey(target);
    const ownsFlow = "target" in signIn.flow && signInTargetKey(signIn.flow.target) === key;
    // A renewal may fail to identify the account after publishing an authenticated reading.
    if (!offered && !ownsFlow) return null;
    const canRestart =
      ownsFlow && signIn.flow.kind === "live" && signIn.flow.recovery !== undefined;
    return (
      <>
        <ProviderSignInButton
          isSigningIn={runningSignInKey(signIn) === key}
          canRestart={canRestart}
          isReplaced={signIn.replaced.has(key)}
          refusal={signIn.refusalByTarget.get(key)}
          onPress={() =>
            canRestart
              ? providerSignInFlowTracker.signInAgain()
              : providerSignInFlowTracker.start(target)
          }
        />
        {ownsFlow && (
          <ProviderSignInCard
            flow={signIn.flow}
            prompt={signIn.prompt}
            submit={operations.submitSignInCode}
            onCodeNotFound={(prompt) => {
              providerSignInFlowTracker.noteCodeNotFound(prompt);
              requestRegistryRead();
            }}
            onCancel={() => providerSignInFlowTracker.cancel()}
            onSignInAgain={() => providerSignInFlowTracker.signInAgain()}
          />
        )}
      </>
    );
  };
  const renderAccountControls = (account: ListedProviderAccount): ReactNode => {
    const { accountId, healthState } = account;
    const readiness = readinessForProvider(registry.readiness, account.provider);
    const readinessRemedy =
      readiness?.resolvedAccountId === accountId && readiness.state !== "authenticated"
        ? readiness.remedy.kind
        : undefined;
    const isRequested =
      (accountId === requested?.accountId &&
        account.credentialGeneration === requested.credentialGeneration) ||
      (destination?.accountId !== undefined && accountTarget?.accountId === accountId);
    // A refreshed credential supersedes a refused switch on the old one.
    const move =
      selection?.accountId === accountId &&
      selection.credentialGeneration === account.credentialGeneration
        ? defaultMove
        : ({ kind: "idle" } as const);
    const refusedRemedy =
      move.kind === "refused" && move.accountId === accountId
        ? readCarriedLoginRemedy(move.refusal)
        : undefined;
    let remedy = refusedRemedy?.kind;
    if (readinessRemedy === "signIn" || readinessRemedy === "pasteToken") {
      remedy = readinessRemedy;
    } else if (isRequested || healthState === "reauthRequired" || healthState === "homeMissing") {
      remedy ??= hasPastedCredential(account) ? "pasteToken" : "signIn";
    }
    return (
      <>
        {selected?.accountId === accountId && <AccountDetail account={account} />}
        <AccountDefaultControl
          account={account}
          move={move}
          onSetAsDefault={() => chooseAccount(account)}
        />
        <TokenResupplyForm
          account={account}
          offered={remedy === "pasteToken"}
          register={operations.register}
          secretsPlace={registry.secretsPlace}
          onSettled={requestRegistryRead}
        />
        {renderSignIn({ accountId }, remedy === "signIn")}
        <AccountActions
          account={account}
          accounts={registry.accounts}
          onChanged={requestRegistryRead}
        />
        <RemoveAccount
          account={account}
          pending={removal.pending}
          refusal={removing?.accountId === accountId ? removal.refusal : undefined}
          onCancel={() => {
            if (removing?.accountId === accountId) removal.clear();
          }}
          onConfirm={() => {
            setRemoving(account);
            removal.submit(async () => {
              const reply = await callDaemon(bridge, "provider.account.delete", { accountId });
              requestRegistryRead();
              return reply;
            });
          }}
        />
        {readiness === undefined && (
          <p className="meridian-settings-page__aside">
            The registry answered with no readiness entry for this account’s provider.
          </p>
        )}
      </>
    );
  };

  return (
    <div className="meridian-settings-page" ref={setBody}>
      {providerSections.map((section) => (
        <ProviderCommands
          key={section.provider}
          section={section}
          accounts={registry.accounts}
          isSignedIn={
            readinessForProvider(registry.readiness, section.provider)?.state === "authenticated"
          }
          target={target}
        />
      ))}
      <section className="meridian-settings-page__block">
        <h3 className="meridian-settings-page__section-head">Readiness</h3>
        <ul className="meridian-settings-page__list">
          {registry.readiness.map((readiness) => (
            <ReadinessRow
              key={readiness.provider}
              readiness={readiness}
              hasAccounts={registry.accounts.some(
                (account) => account.provider === readiness.provider,
              )}
              requestRegistryRead={requestRegistryRead}
              probe={operations.probe}
            />
          ))}
        </ul>
      </section>

      <section className="meridian-settings-page__block">
        {providerSections.map((section) => (
          <ProviderImport key={section.provider} provider={section.provider} />
        ))}
      </section>

      <section className="meridian-settings-page__block">
        <h3 className="meridian-settings-page__section-head">Accounts</h3>
        {removing &&
          removal.refusal &&
          !registry.accounts.some((account) => account.accountId === removing.accountId) && (
            <RemovedAccountFailure
              label={removing.label}
              refusal={removal.refusal}
              onDismiss={removal.clear}
            />
          )}
        <p className="meridian-settings-page__aside">
          New sessions run on the account marked Default. A sidekick or a workflow step can be set
          to a specific account instead.
        </p>
        {providerSections.map((section) => (
          <ProviderUsage
            key={section.provider}
            section={section}
            registry={registry}
            selected={selected}
            renderAccountControls={renderAccountControls}
            probe={operations.probe}
            onChecked={requestRegistryRead}
            onUpdated={(helper) => {
              requestRegistryRead();
              if (helper !== undefined) props.refreshWakeHelper?.();
            }}
            onSelect={chooseAccount}
          />
        ))}
      </section>

      <section className="meridian-settings-page__block">
        <h3 className="meridian-settings-page__section-head">Register an account</h3>
        {providerSections.map((section) => (
          <div
            key={section.provider}
            data-provider={section.provider}
            className="meridian-accounts__registration"
            {...settingsControlAnchor({
              id: providerAccountControlId(section.provider),
              label: section.name,
            })}
          >
            <h4 className="meridian-settings-page__section-head">{section.name}</h4>
            {destination?.provider === section.provider &&
              destination.accountId !== undefined &&
              accountTarget === undefined && (
                <p className="meridian-settings-page__aside" role="status">
                  The account selected for this session is no longer listed for {section.name}.
                </p>
              )}
            {renderSignIn({ provider: section.provider })}
            <TokenRegistrationForm
              register={operations.register}
              provider={section.provider}
              accounts={registry.accounts}
              secretsPlace={registry.secretsPlace}
            />
          </div>
        ))}
      </section>
    </div>
  );
}
