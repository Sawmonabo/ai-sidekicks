import { useState, type ReactNode } from "react";

import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { bindingOf } from "#renderer/lib/mcp/binding.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { ServerStatusChip } from "./ServerStatusChip.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type {
  McpRootReadFailure,
  McpServerBindingId,
  McpServerBindingRef,
  McpServerConfigInput,
  McpServerInventoryEntry,
  McpToolOverrideFacet,
  McpWritableBindingRef,
} from "@ai-sidekicks/contracts/mcp/server";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { AddServerForm, type RetainedValues } from "./AddServerForm.js";
import { editServerDraft, type ServerDraft } from "../server-draft.js";
import { ConfigReadBack } from "./ConfigReadBack.js";
import type { ProjectListReading } from "#renderer/features/settings/components/ProjectListStatus.js";
import { ProjectSwitches } from "./ProjectSwitches.js";
import { MutationOutcomeLine } from "./MutationOutcomeLine.js";
import { RemoveServerConfirm } from "./RemoveServerConfirm.js";
import { ServerLegs } from "./ServerLegs.js";
import type { ServerPolicy } from "#renderer/lib/mcp/override-origins.js";
import { ToolSettingList } from "./ToolSettingList.js";
import {
  isSignInUnsupported,
  signInRefusalLine,
  signOutRefusalLine,
  type McpMutationOutcome,
  type McpProjectScopedBindingRef,
  type McpSwitchableBindingRef,
  type McpToolFacetChange,
} from "../mutation.js";

/** What `Reconnect` reads while the provider is asked. */
const RECONNECTING_WORDS = "Reconnecting…";

/** The selected server and its controls, each settled independently. */
export function ServerDetail(props: {
  readonly entry: McpServerInventoryEntry | undefined;
  readonly hasChecked: boolean;
  /** The outcome of the binding's own switch. */
  readonly outcome: McpMutationOutcome;
  readonly toolOutcomeFor: (toolName: string, facet: McpToolOverrideFacet) => McpMutationOutcome;
  readonly onSetEnabled: (binding: McpSwitchableBindingRef, enabled: boolean) => void;
  /** The service's projects, one switch each on a project-scoped server. */
  readonly projects: ProjectListReading;
  /** Each project root part of whose config a provider could not read. */
  readonly failedRoots: readonly McpRootReadFailure[];
  /** Where the inventory's own re-reads stand, absent while its reply names no failed part. */
  readonly retryStanding: RetryStanding | undefined;
  /** Reads the whole inventory again. */
  readonly onReadAgain: () => void;
  /** The outcome of one project's switch. */
  readonly projectSwitchOutcomeFor: (project: ProjectListEntry) => McpMutationOutcome;
  readonly onSetEnabledIn: (
    binding: McpProjectScopedBindingRef,
    project: ProjectListEntry,
    enabled: boolean,
  ) => void;
  /** The outcome of `Sign in to this server`. */
  readonly signInOutcome: McpMutationOutcome;
  readonly onSignOut: (binding: McpServerBindingRef, id: McpServerBindingId) => void;
  readonly onSignIn: (binding: McpServerBindingRef, id: McpServerBindingId) => void;
  /** The outcome of `Reconnect`. */
  readonly reconnectOutcome: McpMutationOutcome;
  readonly onReconnect: (binding: McpServerBindingRef) => void;
  /** The outcome of `Remove`, which outlives the server it removed. */
  readonly removalOutcome: McpMutationOutcome;
  readonly editOutcome: McpMutationOutcome;
  readonly onEdit: () => void;
  readonly onSave: (
    binding: McpWritableBindingRef,
    config: McpServerConfigInput,
    keep?: RetainedValues,
  ) => void;
  readonly providerName: string;
  readonly policy: ServerPolicy | undefined;
  readonly onRemove: (binding: McpWritableBindingRef) => void;
  readonly onChangeTool: (
    binding: McpServerBindingRef,
    toolName: string,
    facet: McpToolOverrideFacet,
    change: McpToolFacetChange,
  ) => void;
  readonly sessionDirectory: SessionDirectoryState;
  /** The window's clock, which holds an in-flight line back for the short delay. */
  readonly clock: Clock;
  /** The instant each reading's age is counted to, in epoch milliseconds. */
  readonly nowMilliseconds: number;
}): ReactNode {
  const {
    entry,
    outcome,
    toolOutcomeFor,
    onSetEnabled,
    projects,
    failedRoots,
    retryStanding,
    onReadAgain,
    projectSwitchOutcomeFor,
    onSetEnabledIn,
    signInOutcome,
    onSignIn,
    onSignOut,
    reconnectOutcome,
    onReconnect,
    removalOutcome,
    onRemove,
    onChangeTool,
    sessionDirectory,
    clock,
  } = props;
  const [editing, setEditing] = useState<ServerDraft>();
  if (editing && props.editOutcome.kind === "serverSent") setEditing(undefined);
  const [isConfirmingRemoval, setIsConfirmingRemoval] = useState(false);
  if (entry === undefined) {
    return (
      <section className="meridian-mcp__detail" aria-label="Selected server">
        <MutationOutcomeLine
          outcome={removalOutcome}
          sessionDirectory={sessionDirectory}
          clock={clock}
        />
        <Nothing
          kind="empty"
          placement="block"
          title="Pick a server to see what it is allowed to do"
        />
      </section>
    );
  }
  const binding = bindingOf(entry);
  const writableBinding =
    binding.scope === "user" || binding.scope === "project" || binding.scope === "local"
      ? binding
      : undefined;
  const { enabled } = entry;
  const displayName = entry.displayName ?? entry.serverName;
  const canChangeSignIn = entry.isSignedIn ? entry.canSignOut : entry.canSignIn;
  const sign = entry.isSignedIn ? onSignOut : onSignIn;
  const isFailed = entry.status === "failed";
  return (
    <section className="meridian-mcp__detail" aria-label="Selected server">
      <div className="meridian-mcp__detail-head">
        <h3 className="meridian-mcp__detail-title">
          <WireFigure value={displayName} />
        </h3>
        <ServerStatusChip
          entry={entry}
          providerName={props.providerName}
          hasChecked={props.hasChecked}
        />
        {"required" in entry.config && entry.config.required === true ? (
          <Chip label="Must start for a run to start" />
        ) : null}
      </div>
      {entry.status === "unknown" && enabled !== false && !entry.proofOfPossessionRequired && (
        <p className="meridian-settings-page__aside">
          {props.hasChecked || entry.observedAt || entry.legs?.length
            ? "The overall connection status is unavailable"
            : "Check all servers or start a session to request a status"}
        </p>
      )}
      {entry.description && (
        <p className="meridian-settings-page__aside">
          <WireFigure value={entry.description} />
        </p>
      )}
      {entry.proofOfPossessionRequired && (
        <p className="meridian-settings-page__aside">
          This server needs a sign-in {props.providerName} cannot carry
        </p>
      )}
      {entry.failureReason === undefined ? null : (
        <p className="meridian-settings-page__state meridian-settings-page__state--failed">
          <WireFigure value={entry.failureReason} />
        </p>
      )}
      {props.policy?.sources.map((source) => (
        <p key={source} className="meridian-settings-page__aside">
          Kept out by <WireFigure value={source} />
        </p>
      ))}

      <div className="meridian-mcp__detail-block">
        <div className="meridian-mcp__section-head">
          <h4 className="meridian-settings-page__section-head">Running sessions</h4>
          <button
            type="button"
            className={
              isFailed
                ? "meridian-settings-page__action " +
                  "meridian-settings-page__action--primary meridian-action-button"
                : "meridian-settings-page__action meridian-action-button"
            }
            disabled={reconnectOutcome.kind === "sending"}
            onClick={() => {
              onReconnect(binding);
            }}
          >
            Reconnect
          </button>
        </div>
        <ServerLegs
          legs={entry.legs}
          sessionDirectory={sessionDirectory}
          nowMilliseconds={props.nowMilliseconds}
        />
        <MutationOutcomeLine
          outcome={reconnectOutcome}
          sessionDirectory={sessionDirectory}
          clock={clock}
          sendingWords={RECONNECTING_WORDS}
          refusalLineFor={(refusal) => ({
            code: "mcp-reconnect-refused",
            detail:
              refusal.code === "mcp.server.notRunning" && !refusal.providerFailureDetail
                ? "Couldn't reconnect · No eligible running session"
                : refusedActWords("reconnect", refusal),
          })}
          onTryAgain={() => {
            onReconnect(binding);
          }}
        />
      </div>

      {enabled === undefined ? null : binding.scope === "connector" ||
        binding.scope === "managed" ? (
        <ProjectSwitches
          entry={entry}
          projects={projects}
          failedRoots={failedRoots}
          retryStanding={retryStanding}
          onReadAgain={onReadAgain}
          outcomeFor={projectSwitchOutcomeFor}
          onSetEnabledIn={(project, checked) => {
            onSetEnabledIn(binding, project, checked);
          }}
          sessionDirectory={sessionDirectory}
          clock={clock}
        />
      ) : (
        <div className="meridian-mcp__detail-block">
          <Switch
            label="On for runs"
            checked={enabled}
            disabled={outcome.kind === "sending"}
            onCheckedChange={(checked) => {
              onSetEnabled(binding, checked);
            }}
          />
          <MutationOutcomeLine
            outcome={outcome}
            refusalLineFor={(refusal) => ({
              code: "mcp-switch-refused",
              detail: refusedActWords(enabled ? "switch off" : "switch on", refusal),
            })}
            sessionDirectory={sessionDirectory}
            clock={clock}
          />
        </div>
      )}

      {canChangeSignIn ? (
        <div className="meridian-mcp__detail-block">
          {entry.signInByProvider && !entry.proofOfPossessionRequired && (
            <p className="meridian-settings-page__aside">
              An organization policy has {props.providerName} connect to this server itself, so{" "}
              {props.providerName} keeps its own sign-in
            </p>
          )}
          <button
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            disabled={signInOutcome.kind === "sending"}
            onClick={() => sign(binding, entry.serverBindingId)}
          >
            {entry.isSignedIn
              ? "Sign out of this server"
              : entry.signInByProvider
                ? `Sign in for ${props.providerName}`
                : "Sign in to this server"}
          </button>
          <MutationOutcomeLine
            outcome={
              entry.isSignedIn &&
              (signInOutcome.kind === "signInPageOpened" ||
                signInOutcome.kind === "browserUnavailable")
                ? { kind: "idle" }
                : signInOutcome
            }
            sessionDirectory={sessionDirectory}
            clock={clock}
            refusalLineFor={entry.isSignedIn ? signOutRefusalLine : signInRefusalLine}
            onTryAgain={
              signInOutcome.kind === "refused" && isSignInUnsupported(signInOutcome.refusal)
                ? undefined
                : () => sign(binding, entry.serverBindingId)
            }
          />
        </div>
      ) : null}

      <div className="meridian-mcp__detail-block">
        <h4 className="meridian-settings-page__section-head">Configuration</h4>
        {entry.config.transport === "unknown" && entry.scope === "connector" ? (
          <p className="meridian-settings-page__aside">
            Connection managed by {props.providerName}
          </p>
        ) : (
          <ConfigReadBack config={entry.config} hostOnly={entry.scope === "managed"} />
        )}
        {editing ? (
          <AddServerForm
            draft={editing}
            outcome={props.editOutcome}
            projects={projects}
            isAnotherSendInFlight={removalOutcome.kind === "sending"}
            onSend={props.onSave}
            onCancel={() => setEditing(undefined)}
            sessionDirectory={sessionDirectory}
            clock={clock}
          />
        ) : writableBinding === undefined ? null : (
          <>
            {isConfirmingRemoval ? (
              <RemoveServerConfirm
                serverName={displayName}
                onCancel={() => {
                  setIsConfirmingRemoval(false);
                }}
                onRemove={() => {
                  setIsConfirmingRemoval(false);
                  onRemove(writableBinding);
                }}
              />
            ) : (
              <span className="meridian-mcp__add-actions">
                {entry.config.transport !== "ws" && entry.config.transport !== "unknown" && (
                  <button
                    type="button"
                    className="meridian-settings-page__action meridian-action-button"
                    disabled={
                      props.editOutcome.kind === "sending" || removalOutcome.kind === "sending"
                    }
                    onClick={() => {
                      if (entry.config.transport === "ws" || entry.config.transport === "unknown")
                        return;
                      props.onEdit();
                      setEditing(
                        editServerDraft(writableBinding, entry.config, entry.hasSecretArgs),
                      );
                    }}
                  >
                    Edit
                  </button>
                )}
                <button
                  type="button"
                  className="meridian-settings-page__action meridian-action-button"
                  disabled={
                    props.editOutcome.kind === "sending" || removalOutcome.kind === "sending"
                  }
                  onClick={() => {
                    setIsConfirmingRemoval(true);
                  }}
                >
                  Remove
                </button>
              </span>
            )}
            <MutationOutcomeLine
              outcome={props.editOutcome}
              sessionDirectory={sessionDirectory}
              clock={clock}
            />
            <MutationOutcomeLine
              outcome={removalOutcome}
              refusalLineFor={(refusal) => ({
                code: "mcp-remove-refused",
                detail: refusedActWords(`remove ${displayName}`, refusal),
              })}
              sessionDirectory={sessionDirectory}
              clock={clock}
            />
          </>
        )}
      </div>

      {entry.bindingStoreUnavailable === true ? (
        retryStanding === "spent" && (
          <InlineRefusal
            isQuiet
            code="mcp-tool-settings"
            detail="Couldn't load tool settings"
            onTryAgain={onReadAgain}
          />
        )
      ) : (
        <div className="meridian-mcp__detail-block">
          <h4 className="meridian-settings-page__section-head">Tools</h4>
          <ToolSettingList
            tools={entry.tools}
            outcomeFor={toolOutcomeFor}
            onChangeTool={(toolName, facet, change) => {
              onChangeTool(binding, toolName, facet, change);
            }}
            sessionDirectory={sessionDirectory}
            clock={clock}
          />
        </div>
      )}
    </section>
  );
}
