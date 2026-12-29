import "./ProvidersPage.css";

import {
  useContext,
  useEffect,
  useMemo,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import type { ProviderWakeHelperState } from "@ai-sidekicks/contracts/provider/account/methods";
import type { SettingsPageContext } from "#renderer/features/settings/types.js";
import type { MachineSettingsBinding } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { AccountMaintenance } from "./components/AccountMaintenance.js";
import { AccountSwitching } from "./components/AccountSwitching.js";
import { TerminalSignIn } from "./components/TerminalSignIn.js";
import type { ProviderAccountSignInRequest } from "@ai-sidekicks/contracts/provider/account/sign-in";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useIsPastDelay } from "#renderer/hooks/useIsPastDelay.js";
import { CONTROLLER_DISPOSAL } from "#renderer/lib/subject-scoped/disposal.js";
import { renewalControlId, providerAccountTarget } from "#renderer/routing/readers.js";
import { signInRequests } from "#renderer/registries/screens/provider-settings.js";
import {
  ACCOUNT_HEADING,
  accountControls,
  registrationControl,
  renewalControl,
  sectionAccounts,
} from "./targets.js";
import { ProviderCommands } from "./command/ProviderCommands.js";
import { TokenResupplyForm } from "./components/Token/TokenResupplyForm.js";
import { ProviderSignInButton } from "./components/ProviderSignInButton.js";
import { readCarriedLoginRemedy } from "#renderer/services/provider-accounts/refusal-details.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { SettingsControl } from "../../types.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { SettingsRouteContext } from "../../hooks/useSettingsControlLanding.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { hasPastedCredential, type AccountListReading } from "./account-readout.js";
import {
  LOADING_NOTICE_DELAY_MS,
  LoadingNotice,
} from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { ACCOUNT_LIST_READ_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { AccountDetail } from "./components/Account/AccountDetail.js";
import { AccountCheckNow } from "./components/Account/AccountCheckNow.js";
import { AccountUsageControls } from "./components/Account/AccountUsageControls.js";
import { ProviderDisclosure } from "./components/ProviderDisclosure.js";
import { AccountActions } from "./components/Account/AccountActions.js";
import { RemoveAccount, RemovedAccountFailure } from "./components/Account/RemoveAccount.js";
import { ProviderUsage } from "./components/ProviderUsage.js";
import { readinessForProvider } from "./quota-rows.js";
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
  readonly openSessions?: SettingsPageContext["openSessions"] | undefined;
  readonly registry: AccountListReading;
  /** Asks for a fresh registry read once a sign-in flow has ended. Held stable by the caller. */
  readonly requestRegistryRead: () => void;
  readonly operations: AccountOperations;
  readonly preferences: MachineSettingsBinding;
  readonly wakeHelper?: ProviderWakeHelperState | undefined;
}): ReactNode {
  const { registry, requestRegistryRead, operations } = props;
  const clock = useClock();
  const showLoading = useIsPastDelay(
    registry.phase === "reading" ? clock : undefined,
    LOADING_NOTICE_DELAY_MS,
  );
  const bridge = usePlatformBridge();
  // A removal notice can take the row off the page before its cleanup refusal arrives.
  const removal = useRowEdit();
  const [removing, setRemoving] = useState<ListedProviderAccount>();
  const route = useContext(SettingsRouteContext);
  // A fresh visit to the same account supersedes a manual selection on the previous visit.
  const visit = useMemo(() => ({ operations, route }), [operations, route]);
  const { value: selection, publish: setSelection } = useSubjectScopedState<
    ListedProviderAccount | undefined
  >(visit, props.selection, () => undefined);
  const { value: providerSignInFlowTracker } = useSubjectScopedResource<ProviderSignInFlowTracker>(
    operations,
    "sign-in",
    () =>
      new ProviderSignInFlowTracker({
        startProviderSignIn: (target) => startProviderSignIn(operations.signIn, target),
        cancelProviderSignIn: operations.cancelSignIn,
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
  useEffect(() => {
    if (registry.phase !== "read" || !route) return;
    const id = signInRequests.take(route);
    if (id === undefined) return;
    const account = registry.accounts.find((item) => item.accountId === id);
    if (
      account &&
      !hasPastedCredential(account) &&
      renewalControl(account, readinessForProvider(registry.readiness, account.provider)).kind ===
        "signIn"
    ) {
      providerSignInFlowTracker.start({ accountId: id });
    }
  }, [route, providerSignInFlowTracker, registry]);
  const signIn = useSyncExternalStore(
    (onStoreChange: () => void) => providerSignInFlowTracker.subscribe(onStoreChange),
    () => providerSignInFlowTracker.snapshot(),
    () => providerSignInFlowTracker.snapshot(),
  );
  const { move: defaultMove, setAsDefault } = useAccountDefaultMove(operations.setCurrent);

  const providerSections = useProviderSections();
  const destination = providerAccountTarget(props.selection, providerSections);
  const accountTarget =
    registry.phase === "read"
      ? registry.accounts.find((account) => {
          if (destination === undefined)
            return (
              account.accountId === props.selection ||
              renewalControlId(account.accountId) === props.selection
            );
          if (account.provider !== destination.provider) return false;
          return destination.accountId === undefined
            ? account.isDefault
            : account.accountId === destination.accountId;
        })
      : undefined;
  // A return to this address may offer renewal again. A successful renewal on this visit
  // must retire the offer tied to the previous credential.
  const { value: requestedGeneration } = useSubjectScopedState(
    visit,
    accountTarget?.accountId,
    () => accountTarget?.credentialGeneration,
  );
  const listed = registry.phase === "read" ? registry : undefined;
  const selected =
    listed?.accounts.find((account) => account.accountId === selection?.accountId) ?? accountTarget;
  const chooseAccount = (account: ListedProviderAccount): void => {
    setSelection(account);
    // A preceding switch may already have moved the mark away from this row.
    setAsDefault(account.accountId);
  };
  const renderSignIn = (
    target: ProviderAccountSignInRequest,
    control: SettingsControl,
    offered = true,
  ): ReactNode => {
    const key = signInTargetKey(target);
    const ownsFlow = "target" in signIn.flow && signInTargetKey(signIn.flow.target) === key;
    // A renewal may fail to identify the account after publishing an authenticated reading.
    if (!offered && !ownsFlow) return null;
    const canRestart =
      ownsFlow && signIn.flow.kind === "live" && signIn.flow.recovery !== undefined;
    return (
      <>
        <ProviderSignInButton
          control={offered ? control : undefined}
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
    if (registry.phase !== "read") return null;
    const { accountId } = account;
    const readiness = readinessForProvider(registry.readiness, account.provider);
    const isRequested =
      (props.selection === renewalControlId(accountId) &&
        requestedGeneration === account.credentialGeneration) ||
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
    const renewal = renewalControl(account, readiness, refusedRemedy);
    const remedy = isRequested || renewal.offered ? renewal.kind : undefined;
    return (
      <>
        <div
          className="meridian-accounts__renewal"
          {...(remedy === "pasteToken" ? settingsControlAnchor(renewal) : {})}
        >
          <TokenResupplyForm
            account={account}
            offered={remedy === "pasteToken"}
            register={operations.register}
            secretsPlace={registry.secretsPlace}
            onSettled={requestRegistryRead}
          />
          {renderSignIn({ accountId }, renewal, remedy === "signIn")}
        </div>
        <ProviderDisclosure
          control={accountControls(accountId).settings}
          actions={
            <>
              <AccountCheckNow
                accountId={accountId}
                probe={operations.probe}
                onChecked={requestRegistryRead}
              />
              <AccountDefaultControl
                account={account}
                move={move}
                onSetAsDefault={() => chooseAccount(account)}
              />
            </>
          }
        >
          <AccountDetail account={account} />
          <AccountUsageControls account={account} onUpdated={requestRegistryRead} />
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
        </ProviderDisclosure>
      </>
    );
  };

  return (
    <div className="meridian-settings-providers">
      {listed &&
        removing &&
        removal.refusal &&
        !listed.accounts.some((account) => account.accountId === removing.accountId) && (
          <RemovedAccountFailure
            label={removing.label}
            refusal={removal.refusal}
            onDismiss={removal.clear}
          />
        )}
      {bridge.app.hostWords.wslSignIn !== undefined &&
        listed?.accounts.length === 0 &&
        providerSections.some(({ places }) =>
          places.some(({ place }) => typeof place === "object"),
        ) && <p className="meridian-settings-page__aside">{bridge.app.hostWords.wslSignIn}</p>}
      <AccountMaintenance preferences={props.preferences} wakeHelper={props.wakeHelper} />
      {providerSections.map((section, index) => {
        const { provider, name } = section;
        const accounts = sectionAccounts(listed?.accounts ?? [], provider);
        const readiness = listed && readinessForProvider(listed.readiness, provider);
        const registration = registrationControl(section, accounts.length > 0);
        const alias = destination?.provider === provider ? props.selection : undefined;
        return (
          <section
            key={provider}
            className="meridian-settings-provider"
            aria-label={name}
            data-provider={provider}
          >
            <ProviderCommands
              openSessions={props.openSessions}
              section={section}
              accounts={accounts}
              readiness={readiness}
            />
            <div className="meridian-settings-provider__accounts">
              <h4 className="meridian-settings-page__section-head">{ACCOUNT_HEADING}</h4>
              {registry.phase === "reading" ? (
                <div className="meridian-settings-provider__pending">
                  <Nothing kind="not-loaded" title={ACCOUNT_HEADING} />
                  {index === 0 && (
                    <LoadingNotice
                      isPastDelay={showLoading}
                      placement="block"
                      title={ACCOUNT_LIST_READ_WORDS.reading}
                    />
                  )}
                </div>
              ) : (
                registry.failure && <InlineRefusal {...registry.failure} isStanding={index > 0} />
              )}
              {listed && (
                <>
                  <ProviderUsage
                    section={section}
                    accounts={accounts}
                    registry={listed}
                    selected={selected}
                    arrival={
                      alias && accountTarget
                        ? { accountId: accountTarget.accountId, id: alias }
                        : undefined
                    }
                    renderAccountControls={renderAccountControls}
                    onSelect={chooseAccount}
                  />
                  <div
                    role="group"
                    className="meridian-accounts__registration"
                    aria-label="Register an account"
                  >
                    {renderSignIn(
                      { provider },
                      alias && !accountTarget ? { ...registration, id: alias } : registration,
                    )}
                    <TokenRegistrationForm
                      register={operations.register}
                      provider={provider}
                      accounts={listed.accounts}
                      secretsPlace={listed.secretsPlace}
                    />
                    {!bridge.remote && <TerminalSignIn provider={provider} accounts={accounts} />}
                    {destination?.provider === provider &&
                      destination.accountId !== undefined &&
                      accountTarget === undefined && (
                        <AnnouncedLine
                          element="p"
                          className="meridian-settings-page__aside"
                          words={`The account selected for this session is no longer listed for ${name}.`}
                          politeness="polite"
                        />
                      )}
                  </div>
                  <AccountSwitching
                    section={section}
                    accounts={accounts}
                    preferences={props.preferences}
                  />
                </>
              )}
            </div>
          </section>
        );
      })}
    </div>
  );
}
