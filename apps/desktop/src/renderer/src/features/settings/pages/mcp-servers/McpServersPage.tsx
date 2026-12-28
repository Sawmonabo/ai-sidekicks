import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { MCP_CONTROLS } from "./controls.js";
import "./McpServersPage.css";

import {
  Fragment,
  useCallback,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";

import type {
  McpProviderReadFailure,
  McpServerBindingId,
  McpServerBindingRef,
  McpServerConfigInput,
  McpServerInventoryEntry,
  McpRootReadFailure,
  McpToolOverrideFacet,
  McpWritableBindingRef,
} from "@ai-sidekicks/contracts/mcp/server";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { useRelativeTimesNow } from "#renderer/hooks/useRelativeTimesNow.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { providerNameOf, providerSectionOf } from "#renderer/store/providers/name.js";
import { useMcpAccounts } from "#renderer/services/daemon/hooks/useMcpAccounts.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { REOPEN_FAILED_FALLBACK } from "#renderer/services/transport/reopening-subscription.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { MCP_PROBE_FAILURE } from "#renderer/lib/mcp/server-status-words.js";
import {
  LOADING_NOTICE_DELAY_MS,
  LoadingNotice,
} from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useIsPastDelay } from "#renderer/hooks/useIsPastDelay.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { SettingsToolInventoryContext } from "../../components/SettingsToolInventory.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { policySource, serverPolicy } from "#renderer/lib/mcp/override-origins.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { bindingOf, mcpBindingKeyOf } from "#renderer/lib/mcp/binding.js";
import {
  IDLE_MCP_MUTATION,
  mintIdempotencyKey,
  type IdempotencyKeyMinter,
  settlementOfMutation,
  settlementOfToolOverride,
  type McpMutationOutcome,
  type McpProjectScopedBindingRef,
  type McpSwitchableBindingRef,
  type McpToolFacetChange,
  type SearchMcpRegistry,
  type SendMcpClearToolOverride,
  type SendMcpDelete,
  type SendMcpEnabled,
  type SendMcpReconnect,
  type SendMcpSignIn,
  type SendMcpSignOut,
  type SendMcpToolOverride,
  type SendMcpUpsert,
} from "./mutation.js";
import {
  attachedProjectsOf,
  type ProjectListReading,
} from "#renderer/features/settings/components/ProjectListStatus.js";
import type { RetainedValues } from "./components/AddServerForm.js";
import { ServerAdding } from "./components/ServerAdding.js";
import { ServerDetail } from "./components/ServerDetail.js";
import { FailedProviderRow } from "./components/FailedProviderRow.js";
import { ServerListEntry } from "./components/ServerListEntry.js";
import { MutationOutcomeLine } from "./components/MutationOutcomeLine.js";

/** The subsystem a refused change names as its author. */
const MCP_MUTATION_ORIGIN = "mcp-mutation";

/** The code a rejected change that carried none of its own is reported under. */
const MCP_MUTATION_FAILED = "mcp-mutation-failed";

/** The daemon verbs the page drives. */
export interface McpServerOperations {
  readonly sendEnabled: SendMcpEnabled;
  readonly sendToolOverride: SendMcpToolOverride;
  readonly sendClearToolOverride: SendMcpClearToolOverride;
  readonly sendSignIn: SendMcpSignIn;
  readonly sendSignOut: SendMcpSignOut;
  readonly sendUpsert: SendMcpUpsert;
  readonly sendDelete: SendMcpDelete;
  readonly sendReconnect: SendMcpReconnect;
  readonly searchRegistry: SearchMcpRegistry;
}

/**
 * The MCP servers list and the selected server's controls, driven by the calls in `operations`.
 * The first server is selected when the list is first served; nothing is, once the selected one
 * leaves the list.
 */
export function McpServersPage(props: {
  readonly bridge: PlatformBridge;
  readonly operations: McpServerOperations;
  /** Injected so a suite can assert that one press reused one key. */
  readonly mintKey?: IdempotencyKeyMinter;
  /** The service's sessions, which name each running session on the page. */
  readonly sessionDirectory: SessionDirectoryState;
  /** The service's projects, each a switch on a connector's or an organization's server. */
  readonly projects: ProjectListReading;
}): ReactNode {
  const { bridge, operations, sessionDirectory, projects } = props;
  const mintKey = props.mintKey ?? mintIdempotencyKey;
  // The scenario's frozen clock under the fixture, the real one otherwise.
  const clock = useClock();
  const listRef = useDrawOverlayScrollbar<HTMLDivElement>();
  const checkScopeId = useId();
  // The selected server's binding key, the first server's until a person picks another; a
  // selection whose server leaves the inventory selects nothing.
  const [selectedKey, setSelectedKey] = useState<string | undefined>(undefined);
  // Each control owns a key within this bridge's visit.
  const { value: outcomes, publish: publishOutcomes } = useSubjectScopedState<
    ReadonlyMap<string, McpMutationOutcome>
  >(bridge, undefined, () => new Map());
  // The last number handed to an opening of the add form, kept for the page's whole life; a ref,
  // since handing out a number draws nothing.
  const lastOpening = useRef(0);
  const inventory = useContext(SettingsToolInventoryContext);
  if (!inventory) throw new Error("The MCP page needs the Settings inventory.");
  const {
    state,
    read: inventoryRead,
    paused: isPaused,
    probeState,
    probe,
    retry: readAgain,
    signIns,
  } = inventory;
  const servers = state.kind === "loaded" ? state.value.servers : NO_SERVERS;
  // Settings keeps the inventory open even after leaving this page. Only a mounted
  // action that still matches the latest inventory can hand off to the browser.
  const activeSignIns = useRef<ReadonlySet<string>>(new Set());
  const currentSignInKey = useCallback(
    (id: McpServerBindingId) => {
      const latest = inventoryRead.state;
      if (inventoryRead.isDisposed || latest.kind !== "loaded") return undefined;
      const key = signInOutcomeKeyOf(
        latest.value.servers.find((entry) => entry.serverBindingId === id),
      );
      return key !== undefined && activeSignIns.current.has(key) ? key : undefined;
    },
    [inventoryRead],
  );

  // Retire superseded attempts, including browser links, even if the same owner later returns.
  useLayoutEffect(() => {
    const previous = activeSignIns.current;
    const current = new Set(servers.map(signInOutcomeKeyOf).filter((key) => key !== undefined));
    activeSignIns.current = current;
    publishOutcomes((held) => {
      let next: Map<string, McpMutationOutcome> | undefined;
      for (const key of previous) {
        if (current.has(key) || !held.has(key)) continue;
        next ??= new Map(held);
        next.delete(key);
      }
      return next ?? held;
    });
  }, [servers, publishOutcomes]);
  useLayoutEffect(
    () => () => {
      activeSignIns.current = new Set();
    },
    [],
  );
  useEffect(
    () =>
      signIns.subscribe(({ serverBindingId, clientIdempotencyKey, outcome, failureReason }) => {
        const key = currentSignInKey(serverBindingId);
        if (key === undefined) return;
        publishOutcomes((held) => {
          const current = held.get(key);
          if (
            current?.kind !== "signInPageOpened" &&
            current?.kind !== "browserUnavailable" &&
            current?.kind !== "sending"
          )
            return held;
          if (current.clientIdempotencyKey !== clientIdempotencyKey) return held;
          const next = new Map(held);
          if (outcome === "success") next.delete(key);
          else
            next.set(key, {
              kind: "refused",
              binding: current.binding,
              refusal: {
                ...refuse(MCP_MUTATION_ORIGIN, "mcp-sign-in-failed", "Couldn't sign in"),
                ...(failureReason ? { providerFailureDetail: failureReason } : {}),
              },
            });
          return next;
        });
      }),
    [signIns, currentSignInKey, publishOutcomes],
  );

  // The update form: two presses settling in one tick would each write the map they read at
  // render and the second would erase the first, and an update refused because the bridge has
  // moved is never run.
  const recordOutcome = (key: string, outcome: McpMutationOutcome): void => {
    publishOutcomes((held) => new Map(held).set(key, outcome));
  };
  const dropOutcome = (key: string): void => {
    publishOutcomes((held) => {
      if (!held.has(key)) {
        return held;
      }
      const kept = new Map(held);
      kept.delete(key);
      return kept;
    });
  };
  // A settled mutation answers with the row as it now stands; this asks the daemon again rather
  // than patching one row into a list whose fold this page does not own. The binding travels on
  // the outcome so each control renders its own; a refused send settles the control with the
  // service's words, so it comes back.
  const sendChange = (
    key: string,
    binding: McpServerBindingRef,
    send: (isCurrent: () => boolean) => Promise<SettledMcpMutationOutcome>,
    clientIdempotencyKey?: string,
  ): void => {
    const request: McpMutationOutcome = { kind: "sending", binding, clientIdempotencyKey };
    recordOutcome(key, request);
    // A browser completion can arrive before the request to open the browser settles.
    const finish = (result: McpMutationOutcome): void => {
      publishOutcomes((held) =>
        held.get(key) === request ? new Map(held).set(key, result) : held,
      );
    };
    // Check the committed visit and request before opening a browser outside the page.
    const isCurrent = (): boolean => {
      let current = false;
      publishOutcomes((held) => {
        current = held.get(key) === request;
        return held;
      });
      return current;
    };
    send(isCurrent).then(
      (settled) => {
        finish(settled);
        // No guard needed: a superseded read is already disposed, and a disposed read
        // refreshes nothing.
        inventoryRead.refresh("terminal-event");
      },
      (error: unknown) => {
        finish({
          kind: "refused",
          binding,
          refusal: coerceToRefusal(error, MCP_MUTATION_ORIGIN, MCP_MUTATION_FAILED),
        });
      },
    );
  };
  const setEnabled = (binding: McpSwitchableBindingRef, enabled: boolean): void => {
    sendChange(mcpBindingKeyOf(binding), binding, async () => ({
      kind: "settled",
      binding,
      settlement: settlementOfMutation(
        await operations.sendEnabled({ ...binding, enabled, clientIdempotencyKey: mintKey() }),
      ),
    }));
  };
  const setEnabledIn = (
    binding: McpProjectScopedBindingRef,
    project: ProjectListEntry,
    enabled: boolean,
  ): void => {
    sendChange(projectSwitchOutcomeKeyOf(binding, project), binding, async () => ({
      kind: "settled",
      binding,
      settlement: settlementOfMutation(
        await operations.sendEnabled({
          ...binding,
          enabled,
          projectRoot: project.folderPath,
          ...(typeof project.place === "object" ? { place: project.place } : {}),
          clientIdempotencyKey: mintKey(),
        }),
      ),
    }));
  };
  // The service answers the sign-in page's address and the system browser is handed it; the
  // sign-in itself then finishes in the browser, outside this press.
  const changeSignIn = (entry: McpServerInventoryEntry, key: string): void => {
    if (currentSignInKey(entry.serverBindingId) !== key) return;
    const binding = bindingOf(entry);
    const clientIdempotencyKey = mintKey();
    const request = {
      ...binding,
      ...(entry.observedSignIn === undefined ? {} : { observedSignIn: entry.observedSignIn }),
      clientIdempotencyKey,
    };
    if (entry.isSignedIn) {
      sendChange(key, binding, async () => {
        await operations.sendSignOut(request);
        return { kind: "settled", binding, settlement: { grades: [], liveResults: undefined } };
      });
      return;
    }
    sendChange(
      key,
      binding,
      async (isCurrent) => {
        const { authorizationUrl } = await operations.sendSignIn(request);
        if (
          authorizationUrl === undefined ||
          !isCurrent() ||
          currentSignInKey(entry.serverBindingId) !== key
        ) {
          // A replay has no address. A superseded press no longer owns its page.
          return { kind: "settled", binding, settlement: { grades: [], liveResults: undefined } };
        }
        try {
          await bridge.native.openExternal(authorizationUrl);
          return { kind: "signInPageOpened", binding, clientIdempotencyKey };
        } catch {
          return {
            kind: "browserUnavailable",
            binding,
            clientIdempotencyKey,
            address: authorizationUrl,
          };
        }
      },
      clientIdempotencyKey,
    );
  };
  // The declaration travels only inside this send: the outcome keeps the binding alone.
  const saveServer = (
    key: string,
    binding: McpWritableBindingRef,
    config: McpServerConfigInput,
    keep?: RetainedValues,
  ): void => {
    sendChange(key, binding, async () => ({
      kind: "serverSent",
      binding,
      settlement: settlementOfMutation(
        await operations.sendUpsert({
          ...binding,
          ...keep,
          clientIdempotencyKey: mintKey(),
          config,
        }),
      ),
    }));
  };
  const removeServer = (binding: McpWritableBindingRef): void => {
    sendChange(removalOutcomeKeyOf(mcpBindingKeyOf(binding)), binding, async () => ({
      kind: "settled",
      binding,
      settlement: settlementOfMutation(
        await operations.sendDelete({ ...binding, clientIdempotencyKey: mintKey() }),
      ),
    }));
  };
  const reconnect = (binding: McpServerBindingRef): void => {
    sendChange(reconnectOutcomeKeyOf(binding), binding, async () => {
      const { legs } = await operations.sendReconnect(binding);
      return {
        kind: "reconnect",
        binding,
        failedLegs: legs.filter((leg) => leg.status === "failed"),
      };
    });
  };
  // Only the facet pressed is sent: a set names that facet alone and a clear clears it alone, so
  // the tool's other facets are left as they stand.
  const changeTool = (
    binding: McpServerBindingRef,
    toolName: string,
    facet: McpToolOverrideFacet,
    change: McpToolFacetChange,
  ): void => {
    sendChange(toolOutcomeKeyOf(binding, toolName, facet), binding, async () => ({
      kind: "settled",
      binding,
      settlement: settlementOfToolOverride(
        change.kind === "clear"
          ? await operations.sendClearToolOverride({
              ...binding,
              toolName,
              facet,
              clientIdempotencyKey: mintKey(),
            })
          : await operations.sendToolOverride({
              ...binding,
              override: { toolName, ...change.override },
              clientIdempotencyKey: mintKey(),
            }),
      ),
    }));
  };

  const showPending = useIsPastDelay(
    state.kind === "not-loaded" ? clock : undefined,
    LOADING_NOTICE_DELAY_MS,
  );
  const { providerSections, accounts, accountRead } = useMcpAccounts(bridge, clock, servers);
  const missingStatusCount =
    probeState === "checked"
      ? servers.filter((server) => server.status === "unknown" && !server.proofOfPossessionRequired)
          .length
      : 0;
  const attachedProjects = attachedProjectsOf(projects.state);
  const groups = Map.groupBy(servers, (entry) =>
    entry.scope === "connector"
      ? structuralKey([entry.provider, entry.scopeRef])
      : entry.scope === "managed"
        ? "Organization"
        : "",
  );
  const failedProviders = state.kind === "loaded" ? state.value.failedProviders : NO_FAILURES;
  const failedRoots = state.kind === "loaded" ? state.value.failedRoots : NO_ROOT_FAILURES;
  // Where the app's own re-reads of a reply that named a failed part stand; `Try again` waits on
  // them being spent.
  const retryStanding = state.kind === "loaded" ? state.retryStanding : undefined;
  // How the removal of the server last selected settled, which stands where that server stood.
  const removalOutcome =
    selectedKey === undefined
      ? IDLE_MCP_MUTATION
      : (outcomes.get(removalOutcomeKeyOf(selectedKey)) ?? IDLE_MCP_MUTATION);
  // A provider whose list the service could not read is a row of the list, and its `Try again`,
  // once the app's own re-reads are spent, asks for the whole list again. A provider with no tool
  // servers set up says so in words, never as an empty list, in place of the list when no server
  // was read and at its foot otherwise.
  const failedRows = failedProviders.map((failure) => (
    <FailedProviderRow
      key={failure.provider}
      provider={failure.provider}
      onTryAgain={retryStanding === "spent" ? readAgain : undefined}
    />
  ));
  const providersWithNone = providerSections.filter(
    (section) =>
      !servers.some((entry) => entry.provider === section.provider) &&
      state.kind === "loaded" &&
      !failedProviders.some((failure) => failure.provider === section.provider) &&
      !failedRoots.some((failure) => failure.provider === section.provider) &&
      !state.value.failedAccounts.some((failure) => failure.provider === section.provider) &&
      !state.value.failedConfigFiles.some((failure) => failure.provider === section.provider),
  );
  const firstServer = servers[0];
  if (selectedKey === undefined && firstServer !== undefined) {
    // Set during render, so the first draw already shows the first server's pane.
    setSelectedKey(mcpBindingKeyOf(firstServer));
  }
  const selected = servers.find((entry) => mcpBindingKeyOf(entry) === selectedKey);
  const signInKey = signInOutcomeKeyOf(selected);
  const nowMilliseconds = useRelativeTimesNow(clock, observedStampsOf(servers, selected));
  const editKey = structuralKey([selectedKey ?? "", "edit"]);
  const inventoryTarget = {
    ...settingsControlAnchor(MCP_CONTROLS.inventory, "self"),
    "aria-label": MCP_CONTROLS.inventory.label,
  };
  // Keep the add form mounted across every inventory state.
  return (
    <>
      <ServerAdding
        statusCheck={
          <div
            className="meridian-mcp__check"
            {...settingsControlAnchor(MCP_CONTROLS.check)}
            tabIndex={state.kind === "failed" ? -1 : undefined}
          >
            <button
              type="button"
              className="meridian-settings-page__action meridian-action-button"
              aria-describedby={checkScopeId}
              disabled={state.kind !== "loaded" || probeState === "checking"}
              onClick={probe}
            >
              {MCP_CONTROLS.check.label}
            </button>
            <span id={checkScopeId} className="meridian-settings-page__aside">
              {MCP_CONTROLS.check.hint}
            </span>
          </div>
        }
        mintOpening={() => {
          lastOpening.current += 1;
          return lastOpening.current;
        }}
        outcomeFor={(opening) => outcomes.get(addServerOutcomeKeyOf(opening)) ?? IDLE_MCP_MUTATION}
        onAdd={(opening, binding, config, keep) =>
          saveServer(addServerOutcomeKeyOf(opening), binding, config, keep)
        }
        onDropOutcome={(opening) => {
          dropOutcome(addServerOutcomeKeyOf(opening));
        }}
        searchRegistry={operations.searchRegistry}
        projects={projects}
        sessionDirectory={sessionDirectory}
        clock={clock}
      />
      {probeState === "checking" && (
        <LoadingNotice clock={clock} placement="inline" title="Checking connections…" />
      )}
      {probeState === "failed" && state.kind === "loaded" && (
        <InlineRefusal isQuiet code="mcp-probe" detail={MCP_PROBE_FAILURE} />
      )}
      {missingStatusCount > 0 && (
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__state"
          words={`Connection status unavailable for ${quantity(missingStatusCount, "server")}`}
          politeness="polite"
        />
      )}
      {isPaused && <InlineRefusal {...REOPEN_FAILED_FALLBACK} isQuiet />}
      {accountRead.state.kind === "failed" && accountRead.state.retryStanding === "spent" && (
        <InlineRefusal
          code={accountRead.state.refusal.code}
          detail="Couldn't load accounts"
          isQuiet
          onTryAgain={() => accountRead.read?.refresh("user-request")}
        />
      )}
      {state.kind === "loaded" &&
        state.value.providerPolicies.map(({ provider, policy, origin }) => {
          const name = providerNameOf(providerSections, provider);
          return (
            <p key={structuralKey([provider, policy])} className="meridian-settings-page__aside">
              {policy === "managedMcpFile"
                ? `This computer's MCP servers for ${name} are set by an organization policy`
                : `This machine's ${name} policy keeps the app's own tools out of this server`}
              {origin && ` · ${policySource(origin)}`}
            </p>
          );
        })}
      {state.kind === "loaded" &&
        retryStanding === "spent" &&
        (state.value.failedAccounts.length > 0 ||
          state.value.failedConfigFiles.length > 0 ||
          failedRoots.some(
            (failure) =>
              !selected ||
              failure.provider !== selected.provider ||
              (selected.scope !== "managed" && selected.scope !== "connector"),
          )) && (
          <InlineRefusal
            code="mcp-incomplete"
            detail="Couldn't load all MCP servers"
            isQuiet
            onTryAgain={readAgain}
          />
        )}
      {state.kind === "not-loaded" ? (
        showPending && (
          <>
            <div className="meridian-visually-hidden">
              <LoadingNotice isPastDelay title="Loading MCP servers…" />
            </div>
            <div className="meridian-mcp" aria-hidden="true">
              <div className="meridian-mcp__list">
                <Nothing kind="not-loaded" title="Servers" />
              </div>
              <div className="meridian-mcp__detail">
                <Nothing kind="not-loaded" title="Server details" />
                <div className="meridian-mcp__detail-block">
                  <Nothing kind="not-loaded" title="Configuration" />
                </div>
              </div>
            </div>
          </>
        )
      ) : state.kind === "failed" ? (
        <div role="group" {...inventoryTarget}>
          <InlineRefusal
            code={state.refusal.code}
            detail="Couldn't load MCP servers"
            isQuiet
            onTryAgain={state.retryStanding === "spent" ? readAgain : undefined}
          />
        </div>
      ) : servers.length === 0 ? (
        <div role="group" {...inventoryTarget}>
          <MutationOutcomeLine
            outcome={removalOutcome}
            sessionDirectory={sessionDirectory}
            clock={clock}
          />
          {failedRows.length === 0 ? null : (
            <ul className="meridian-mcp__entries" aria-label={MCP_CONTROLS.inventory.label}>
              {failedRows}
            </ul>
          )}
          {providersWithNone.map((section) => (
            <Nothing
              key={section.provider}
              kind="empty"
              placement="block"
              title={noServersLineFor(section)}
            />
          ))}
        </div>
      ) : (
        <div className="meridian-mcp">
          <div className="meridian-mcp__list" ref={listRef} role="group" {...inventoryTarget}>
            <ul className="meridian-mcp__entries" aria-label={MCP_CONTROLS.inventory.label}>
              {Array.from(groups, ([group, entries]) => {
                const first = entries[0];
                if (!first) return null;
                const connector = providerSectionOf(providerSections, first.provider).mcp;
                const account =
                  first.scope === "connector"
                    ? accounts.find((held) => held.accountId === first.scopeRef)?.label
                    : undefined;
                const heading =
                  first.scope === "connector"
                    ? [connector.connectorGroupName ?? "Connectors", account]
                        .filter(Boolean)
                        .join(" · ")
                    : group;
                return (
                  <Fragment key={group}>
                    {heading && (
                      <li className="meridian-mcp__group">
                        <h3 className="meridian-settings-page__section-head">{heading}</h3>
                      </li>
                    )}
                    {entries.map((entry) => {
                      const key = mcpBindingKeyOf(entry);
                      return (
                        <ServerListEntry
                          key={key}
                          entry={entry}
                          policy={serverPolicy(entry, attachedProjects, accounts)}
                          connectorPlaceName={connector.connectorPlaceName}
                          hasChecked={probeState === "checked"}
                          isSelected={entry === selected}
                          onSelect={() => setSelectedKey(key)}
                          attachedProjects={attachedProjects}
                          nowMilliseconds={nowMilliseconds}
                        />
                      );
                    })}
                  </Fragment>
                );
              })}
              {failedRows}
            </ul>
            {providersWithNone.map((section) => (
              <p key={section.provider} className="meridian-settings-page__aside">
                {noServersLineFor(section)}
              </p>
            ))}
          </div>
          {/* Keyed by the server, so nothing one server's pane holds is carried to the next. */}
          <ServerDetail
            key={selected === undefined ? undefined : mcpBindingKeyOf(selected)}
            entry={selected}
            hasChecked={probeState === "checked"}
            policy={selected && serverPolicy(selected, attachedProjects, accounts)}
            providerName={selected ? providerNameOf(providerSections, selected.provider) : ""}
            outcome={
              selected === undefined
                ? IDLE_MCP_MUTATION
                : (outcomes.get(mcpBindingKeyOf(selected)) ?? IDLE_MCP_MUTATION)
            }
            toolOutcomeFor={(toolName, facet) =>
              selected === undefined
                ? IDLE_MCP_MUTATION
                : (outcomes.get(toolOutcomeKeyOf(selected, toolName, facet)) ?? IDLE_MCP_MUTATION)
            }
            onSetEnabled={setEnabled}
            projects={projects}
            failedRoots={failedRoots}
            retryStanding={retryStanding}
            onReadAgain={readAgain}
            projectSwitchOutcomeFor={(project) =>
              selected === undefined
                ? IDLE_MCP_MUTATION
                : (outcomes.get(projectSwitchOutcomeKeyOf(selected, project)) ?? IDLE_MCP_MUTATION)
            }
            onSetEnabledIn={setEnabledIn}
            signIn={
              selected && signInKey !== undefined
                ? {
                    key: signInKey,
                    outcome: outcomes.get(signInKey) ?? IDLE_MCP_MUTATION,
                    change: () => changeSignIn(selected, signInKey),
                  }
                : undefined
            }
            reconnectOutcome={
              selected === undefined
                ? IDLE_MCP_MUTATION
                : (outcomes.get(reconnectOutcomeKeyOf(selected)) ?? IDLE_MCP_MUTATION)
            }
            onReconnect={reconnect}
            removalOutcome={removalOutcome}
            onRemove={removeServer}
            editOutcome={outcomes.get(editKey) ?? IDLE_MCP_MUTATION}
            onEdit={() => dropOutcome(editKey)}
            onSave={(binding, config, keep) => saveServer(editKey, binding, config, keep)}
            onChangeTool={changeTool}
            sessionDirectory={sessionDirectory}
            clock={clock}
            nowMilliseconds={nowMilliseconds}
          />
        </div>
      )}
    </>
  );
}

/** How a change this body sent settled, once its send answered. */
type SettledMcpMutationOutcome = Exclude<
  McpMutationOutcome,
  { readonly kind: "idle" | "sending" | "refused" }
>;

/** The ledger key of the send of one opening of the add form, which no binding's key can equal. */
function addServerOutcomeKeyOf(opening: number): string {
  return structuralKey(["addServer", String(opening)]);
}

/** What the list holds before the inventory is served. */
const NO_SERVERS: readonly McpServerInventoryEntry[] = [];

/** The providers whose list failed, before the inventory is served. */
const NO_FAILURES: readonly McpProviderReadFailure[] = [];

/** The project roots a provider could not read, before the inventory is served. */
const NO_ROOT_FAILURES: readonly McpRootReadFailure[] = [];

/** The list draws every server's reading. Only the selected server shows its sessions. */
function observedStampsOf(
  servers: readonly McpServerInventoryEntry[],
  selected: McpServerInventoryEntry | undefined,
): readonly string[] {
  const stamps = servers.flatMap((entry) => (entry.observedAt ? [entry.observedAt] : []));
  for (const leg of selected?.legs ?? []) {
    if (leg.observedAt !== undefined) stamps.push(leg.observedAt);
  }
  return stamps;
}

/**
 * The ledger key of one binding's switch in one project: the project's root and distribution
 * nested as one member, so it can never read as a tool's name and facet.
 */
function projectSwitchOutcomeKeyOf(
  binding: McpServerBindingRef,
  project: ProjectListEntry,
): string {
  const distro = typeof project.place === "object" ? [project.place.distro] : [];
  return structuralKey([mcpBindingKeyOf(binding), structuralKey([project.folderPath, ...distro])]);
}

/** The ledger key of the removal of the binding keyed `bindingKey`. */
function removalOutcomeKeyOf(bindingKey: string): string {
  return structuralKey([bindingKey, "remove"]);
}

/** The ledger key of one binding's reconnect. */
function reconnectOutcomeKeyOf(binding: McpServerBindingRef): string {
  return structuralKey([mcpBindingKeyOf(binding), "reconnect"]);
}

/** A refusal or authorization address belongs to the observed owner and the original action. */
function signInOutcomeKeyOf(entry: McpServerInventoryEntry | undefined): string | undefined {
  if (!entry || !(entry.isSignedIn ? entry.canSignOut : entry.canSignIn)) return undefined;
  return structuralKey([
    entry.serverBindingId,
    entry.observedSignIn ?? "",
    entry.isSignedIn ? "signOut" : "signIn",
  ]);
}

/** The ledger key of one facet of one tool on one binding. */
function toolOutcomeKeyOf(
  binding: McpServerBindingRef,
  toolName: string,
  facet: McpToolOverrideFacet,
): string {
  return structuralKey([mcpBindingKeyOf(binding), toolName, facet]);
}

function noServersLineFor(section: ProviderSection): string {
  return `No tool servers are set up for ${section.name}`;
}
