// The Providers page: the states the account registry can be in (an account
// nothing has observed, a months-old reading, a readiness entry carrying a sign-in remedy,
// three quota limits sharing one window), drawn from the reading and the calls it is handed. It
// authors no rule: no eligibility, no health verdict, no remedy.
//
import "./ProvidersPage.css";

import type {
  ProviderReadiness,
  ProviderAccountId,
} from "@ai-sidekicks/contracts/provider/account/record";
import { Fragment, useEffect, useState, useSyncExternalStore, type ReactNode } from "react";
import type { ProviderAccountSignInRequest } from "@ai-sidekicks/contracts/provider/account/sign-in";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { CONTROLLER_DISPOSAL } from "#renderer/lib/subject-scoped/disposal.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { signInRequests, commandRequests } from "#renderer/registries/screens/provider-settings.js";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import { ProviderCommands } from "./command/ProviderCommands.js";
import { TokenResupplyForm } from "./components/Token/TokenResupplyForm.js";
import { ProviderSignInButton } from "./components/ProviderSignInButton.js";
import { readCarriedLoginRemedy } from "#renderer/services/provider-accounts/refusal-details.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { type ProviderAccountReadout } from "./account-readout.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { ACCOUNT_LIST_READ_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { AccountDetail } from "./components/Account/AccountDetail.js";
import { AccountRow } from "./components/Account/AccountRow.js";
import { accountQuotaRowsFrom, readinessForProvider } from "./quota-rows.js";
import { QuotaTable } from "./components/QuotaTable.js";
import { ReadinessRow } from "./components/ReadinessRow.js";
import type { SecretsPlace } from "./secrets-place.js";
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
import { RemoveAccount } from "./components/Account/RemoveAccount.js";
import { AccountCheckNow } from "./components/Account/AccountCheckNow.js";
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
 * The account list once its first read has landed: the registry's accounts, readiness projection
 * and quota rows, and where the service keeps a pasted token.
 */
export interface ReadAccountList extends ProviderAccountReadout {
  readonly phase: "read";
  /** `undefined` while the service's status names no place, read or refused. */
  readonly secretsPlace: SecretsPlace | undefined;
}

/** What the page renders the account list from: nothing read yet, or the list. */
export type AccountListReading = { readonly phase: "reading" } | ReadAccountList;

/**
 * The Providers page: the registry, the sign-in flow and the token registration
 * form, drawn from the reading and the verbs it is handed.
 */
export function ProvidersPage(props: {
  readonly registry: AccountListReading;
  /** Asks for a fresh registry read once a sign-in flow has ended. Held stable by the caller. */
  readonly requestRegistryRead: () => void;
  readonly operations: AccountOperations;
}): ReactNode {
  const { registry, requestRegistryRead, operations } = props;
  // The scenario's frozen clock under the fixture, so an observation's age is measured on the
  // clock the scenario drives.
  const clock = useClock();
  const [selectedAccountId, setSelectedAccountId] = useState<string | undefined>(undefined);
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
        } else {
          providerSignInFlowTracker.noteCodeRequested(event);
        }
      }),
    [signIns, providerSignInFlowTracker],
  );
  const owner = useOwnerWindow();
  const [target, setTarget] = useState<ProviderPlaceRequest>();
  const [requested, setRequested] = useState<ProviderAccountId>();
  useEffect(() => {
    if (registry.phase !== "read") return;
    const command = commandRequests.take(owner);
    if (command !== undefined) setTarget(command);
    const account = signInRequests.take(owner);
    if (account === undefined) return;
    const requestedAccount = registry.accounts.find((item) => item.accountId === account);
    if (requestedAccount === undefined) return;
    setRequested(requestedAccount.accountId);
    setSelectedAccountId(requestedAccount.accountId);
    if (!hasPastedCredential(requestedAccount)) {
      providerSignInFlowTracker.start({ accountId: requestedAccount.accountId });
    }
  }, [owner, providerSignInFlowTracker, registry]);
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
  if (registry.phase === "reading") {
    return (
      <LoadingNotice clock={clock} placement="block" title={ACCOUNT_LIST_READ_WORDS.reading} />
    );
  }
  const selected =
    registry.accounts.find((account) => account.accountId === selectedAccountId) ??
    registry.accounts[0];
  const renderSignIn = (target: ProviderAccountSignInRequest): ReactNode => {
    const key = signInTargetKey(target);
    return (
      <ProviderSignInButton
        isSigningIn={runningSignInKey(signIn) === key}
        isReplaced={signIn.replaced.has(key)}
        refusal={signIn.refusalByTarget.get(key)}
        onPress={() => providerSignInFlowTracker.start(target)}
      />
    );
  };
  const selectedRemedy =
    defaultMove.kind === "refused" && defaultMove.accountId === selected?.accountId
      ? readCarriedLoginRemedy(defaultMove.refusal)
      : undefined;
  const hasReadinessRemedy =
    selected !== undefined &&
    registry.readiness.some(
      (entry) =>
        entry.resolvedAccountId === selected.accountId &&
        entry.state !== "authenticated" &&
        (entry.remedy.kind === "signIn" || entry.remedy.kind === "pasteToken"),
    );
  const requestedRemedy =
    selected !== undefined && selected.accountId === requested
      ? hasPastedCredential(selected)
        ? "pasteToken"
        : "signIn"
      : undefined;
  const remedyKind = hasReadinessRemedy ? undefined : (selectedRemedy?.kind ?? requestedRemedy);
  const registeringAt =
    "target" in signIn.flow && "provider" in signIn.flow.target
      ? signIn.flow.target.provider
      : undefined;
  const signInCard = (
    <ProviderSignInCard
      flow={signIn.flow}
      prompt={signIn.prompt}
      submit={operations.submitSignInCode}
      onCancel={() => providerSignInFlowTracker.cancel()}
      onSignInAgain={() => providerSignInFlowTracker.signInAgain()}
    />
  );

  return (
    <>
      {providerSections.map((section) => (
        <ProviderCommands
          key={section.provider}
          section={section}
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
              signIn={
                readiness.state !== "authenticated" && readiness.remedy.kind === "signIn"
                  ? renderSignIn({ accountId: readiness.remedy.accountId })
                  : null
              }
              remedyAccount={findRemedyAccount(registry.accounts, readiness)}
              register={operations.register}
              requestRegistryRead={requestRegistryRead}
              probe={operations.probe}
              secretsPlace={registry.secretsPlace}
            />
          ))}
        </ul>
        {registeringAt === undefined && signInCard}
      </section>

      <section className="meridian-settings-page__block">
        {providerSections.map((section) => (
          <ProviderImport key={section.provider} provider={section.provider} />
        ))}
      </section>

      <section className="meridian-settings-page__block">
        <h3 className="meridian-settings-page__section-head">Accounts</h3>
        {registry.accounts.length === 0 ? (
          <Nothing kind="empty" placement="block" title="No provider accounts yet" />
        ) : (
          <ul className="meridian-accounts__rows">
            {registry.accounts.map((account) => (
              <AccountRow
                key={account.accountId}
                account={account}
                selected={account.accountId === selected?.accountId}
                nowMilliseconds={clock.now()}
                onSelect={(chosen: ListedProviderAccount) => {
                  setSelectedAccountId(chosen.accountId);
                  // Pressing the row does exactly what `Set as default` does.
                  if (!chosen.isDefault) {
                    setAsDefault(chosen.accountId);
                  }
                }}
              />
            ))}
          </ul>
        )}
      </section>

      {selected === undefined ? null : (
        <>
          <section className="meridian-settings-page__block" aria-label={selected.label}>
            <p className="meridian-accounts__identity">{selected.label}</p>
            <AccountDetail account={selected} />
            <AccountDefaultControl
              account={selected}
              move={defaultMove}
              onSetAsDefault={setAsDefault}
            />
            {remedyKind === "pasteToken" && (
              <TokenResupplyForm
                key={selected.accountId}
                account={selected}
                register={operations.register}
                secretsPlace={registry.secretsPlace}
                onTokenStored={requestRegistryRead}
              />
            )}
            {remedyKind === "signIn" && renderSignIn({ accountId: selected.accountId })}
            <AccountCheckNow
              key={selected.accountId}
              accountId={selected.accountId}
              probe={operations.probe}
              onChecked={requestRegistryRead}
            />
            <RemoveAccount
              key={`remove-${selected.accountId}`}
              account={selected}
              onRemoved={requestRegistryRead}
            />
            {readinessForProvider(registry.readiness, selected.provider) === undefined ? (
              <p className="meridian-settings-page__aside">
                The registry answered with no readiness entry for this account’s provider.
              </p>
            ) : null}
          </section>

          <section className="meridian-settings-page__block">
            <h3 className="meridian-settings-page__section-head">Usage</h3>
            <QuotaTable rows={accountQuotaRowsFrom(registry, selected)} />
          </section>
        </>
      )}

      <section className="meridian-settings-page__block">
        <h3 className="meridian-settings-page__section-head">Register an account</h3>
        {providerSections.map((section) => (
          <Fragment key={section.provider}>
            <h4 className="meridian-settings-page__section-head">{section.name}</h4>
            {renderSignIn({ provider: section.provider })}
            {registeringAt === section.provider && signInCard}
            <TokenRegistrationForm
              register={operations.register}
              provider={section.provider}
              accounts={registry.accounts}
              secretsPlace={registry.secretsPlace}
            />
          </Fragment>
        ))}
      </section>
    </>
  );
}

/** The account a readiness entry's remedy names, where it names one the registry carries. */
function findRemedyAccount(
  accounts: readonly ListedProviderAccount[],
  readiness: ProviderReadiness,
): ListedProviderAccount | undefined {
  if (readiness.state === "authenticated") {
    return undefined;
  }
  const { remedy } = readiness;
  if (!("accountId" in remedy)) {
    return undefined;
  }
  return accounts.find((account) => account.accountId === remedy.accountId);
}

// A direct request from the voice controls carries only an account id.
function hasPastedCredential(account: ListedProviderAccount): boolean {
  return account.observedAuthMode === "oauthToken" || account.observedAuthMode === "apiKey";
}
