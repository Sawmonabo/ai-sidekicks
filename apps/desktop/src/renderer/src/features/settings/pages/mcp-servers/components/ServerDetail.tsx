import { useState, type ReactNode } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { MCP_SERVER_STATUS_WORDS } from "#renderer/lib/mcp-server-status-words.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type {
  McpRootReadFailure,
  McpServerBindingRef,
  McpServerInventoryEntry,
  McpServerLegStatus,
  McpToolOverrideFacet,
  McpWritableBindingRef,
} from "@ai-sidekicks/contracts/mcp/server";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { ConfigReadBack } from "./ConfigReadBack.js";
import type { ProjectListReading } from "./ProjectListStatus.js";
import { ProjectSwitches } from "./ProjectSwitches.js";
import { MutationOutcomeLine } from "./MutationOutcomeLine.js";
import { RemoveServerConfirm } from "./RemoveServerConfirm.js";
import { ServerLegs } from "./ServerLegs.js";
import { MCP_MANAGED_LAYER_WORDS } from "../managed-layer-words.js";
import { managedLayersOf } from "../override-origins.js";
import { toneForServerStatus } from "../status-tone.js";
import { ToolSettingList } from "./ToolSettingList.js";
import {
  isSignInAddressNotHttps,
  signInRefusalLine,
  type McpMutationOutcome,
  type McpProjectScopedBindingRef,
  type McpSwitchableBindingRef,
  type McpToolFacetChange,
} from "../mutation.js";

// What the degraded server says when the per-tool readings are missing, and when the binding's
// own switch is missing too.
const TOOL_READINGS_MISSING_LINE =
  "Per-tool settings cannot be read right now. Those controls are not drawn because the " +
  "reading they act on did not arrive; everything else on this page is offered exactly as usual.";
const SWITCH_AND_TOOL_READINGS_MISSING_LINE =
  "On for runs and the per-tool settings cannot be read right now. Those controls are not " +
  "drawn because the reading they act on did not arrive; everything else on this page is " +
  "offered exactly as usual.";

/** What `Reconnect` reads while the provider is asked. */
const RECONNECTING_WORDS = "Asking for the connection again…";

/** The readings of a server no running session uses. */
const NO_LEGS: readonly McpServerLegStatus[] = [];

/**
 * The selected server: its state with why it failed where the probe's reading or the provider's
 * verdict on the plugin that declares it decides that, `Kept out by` each managed layer that
 * switches it off, its set-up read back, one reading per running session under `Running sessions`,
 * then its controls: `Reconnect` first, the primary control on a server reading `Failed`, then its
 * switches, its sign-in and, on a server a person wrote, `Remove`, confirmed in place. With
 * nothing selected it says how to pick one, under how the last removal settled where the selected
 * server was just removed.
 *
 * Every control is offered and none is eligibility-gated; each disables only while its own call
 * is in flight and settles in place under itself. A control whose reading the service did not
 * send is not drawn: `On for runs` without an `enabled`, and the per-tool rows while the binding
 * store is unreachable, where the pane names each one missing. A connector's or an
 * organization's server carries a switch per attached project under `On in each project`.
 */
export function ServerDetail(props: {
  readonly entry: McpServerInventoryEntry | undefined;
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
  readonly onSignIn: (binding: McpServerBindingRef) => void;
  /** The outcome of `Reconnect`. */
  readonly reconnectOutcome: McpMutationOutcome;
  /** Asks for the connection again, handed the sessions' readings as they stood at the press. */
  readonly onReconnect: (
    binding: McpServerBindingRef,
    legsBefore: readonly McpServerLegStatus[],
  ) => void;
  /** The outcome of `Remove`, which outlives the server it removed. */
  readonly removalOutcome: McpMutationOutcome;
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
    reconnectOutcome,
    onReconnect,
    removalOutcome,
    onRemove,
    onChangeTool,
    sessionDirectory,
    clock,
  } = props;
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
          title="Pick a server on the left to see what it is allowed to do."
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
  const isFailed = entry.status === "failed";
  return (
    <section className="meridian-mcp__detail" aria-label="Selected server">
      <div className="meridian-mcp__detail-head">
        <h3 className="meridian-mcp__detail-title">
          <WireFigure value={entry.serverName} />
        </h3>
        <Chip
          label={MCP_SERVER_STATUS_WORDS[entry.status]}
          tone={toneForServerStatus(entry.status)}
        />
        {entry.config.transport !== "ws" && entry.config.required === true ? (
          <Chip label="Must start for a run to start" />
        ) : null}
      </div>
      {entry.failureReason === undefined ? null : (
        <p className="meridian-settings-page__aside">
          <WireFigure value={entry.failureReason} />
        </p>
      )}
      {managedLayersOf(entry.disabledIn).map((layer) => (
        <p key={layer} className="meridian-settings-page__aside">
          Kept out by {MCP_MANAGED_LAYER_WORDS[layer]}
        </p>
      ))}

      <ConfigReadBack config={entry.config} />

      <div className="meridian-mcp__detail-block">
        <span className="meridian-mcp__add-actions">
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
              onReconnect(binding, entry.legs ?? NO_LEGS);
            }}
          >
            Reconnect
          </button>
        </span>
        <p className="meridian-settings-page__aside">
          This asks for the connection again. It changes nothing that is set here.
        </p>
        <MutationOutcomeLine
          outcome={reconnectOutcome}
          sessionDirectory={sessionDirectory}
          clock={clock}
          sendingWords={RECONNECTING_WORDS}
          onTryAgain={() => {
            onReconnect(binding, entry.legs ?? NO_LEGS);
          }}
        />
        {reconnectOutcome.kind === "reconnected" && reconnectOutcome.isUnchanged ? (
          <AnnouncedLine
            element="p"
            className="meridian-settings-page__state"
            words={`Nothing changed. The server is still ${MCP_SERVER_STATUS_WORDS[entry.status]}.`}
            politeness="polite"
            attempt={reconnectOutcome}
          />
        ) : null}
      </div>

      <div className="meridian-mcp__detail-block">
        <h4 className="meridian-settings-page__section-head">Running sessions</h4>
        <ServerLegs
          legs={entry.legs}
          sessionDirectory={sessionDirectory}
          nowMilliseconds={props.nowMilliseconds}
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
            sessionDirectory={sessionDirectory}
            clock={clock}
          />
        </div>
      )}

      <div className="meridian-mcp__detail-block">
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button"
          onClick={() => {
            onSignIn(binding);
          }}
        >
          Sign in to this server
        </button>
        {/* A sign-in address that is not https fails again until the server's settings change. */}
        <MutationOutcomeLine
          outcome={signInOutcome}
          sessionDirectory={sessionDirectory}
          clock={clock}
          refusalLineFor={signInRefusalLine}
          onTryAgain={
            signInOutcome.kind === "refused" && isSignInAddressNotHttps(signInOutcome.refusal)
              ? undefined
              : () => {
                  onSignIn(binding);
                }
          }
        />
      </div>

      {writableBinding === undefined ? null : (
        <div className="meridian-mcp__detail-block">
          {isConfirmingRemoval ? (
            <RemoveServerConfirm
              serverName={entry.serverName}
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
              <button
                type="button"
                className="meridian-settings-page__action meridian-action-button"
                disabled={removalOutcome.kind === "sending"}
                onClick={() => {
                  setIsConfirmingRemoval(true);
                }}
              >
                Remove
              </button>
            </span>
          )}
          <MutationOutcomeLine
            outcome={removalOutcome}
            sessionDirectory={sessionDirectory}
            clock={clock}
          />
        </div>
      )}

      {entry.bindingStoreUnavailable === true ? (
        <Nothing
          kind="not-checked"
          placement="block"
          title={
            enabled === undefined
              ? SWITCH_AND_TOOL_READINGS_MISSING_LINE
              : TOOL_READINGS_MISSING_LINE
          }
        />
      ) : (
        <ToolSettingList
          tools={entry.tools}
          outcomeFor={toolOutcomeFor}
          onChangeTool={(toolName, facet, change) => {
            onChangeTool(binding, toolName, facet, change);
          }}
          sessionDirectory={sessionDirectory}
          clock={clock}
        />
      )}
    </section>
  );
}

/**
 * The binding identity carried inside one inventory entry.
 *
 * Rebuilt per arm rather than spread, so the discriminated union stays discriminated and no
 * cast is needed to keep a `scopeRef` off the arms that have none.
 */
function bindingOf(entry: McpServerInventoryEntry): McpServerBindingRef {
  const { provider, serverName } = entry;
  switch (entry.scope) {
    case "user":
    case "managed":
      return { provider, scope: entry.scope, serverName };
    case "project":
    case "local":
      return entry.place === undefined
        ? { provider, scope: entry.scope, scopeRef: entry.scopeRef, serverName }
        : {
            provider,
            scope: entry.scope,
            scopeRef: entry.scopeRef,
            place: entry.place,
            serverName,
          };
    case "plugin":
      return { provider, scope: "plugin", scopeRef: entry.scopeRef, serverName };
    case "connector":
      return { provider, scope: "connector", scopeRef: entry.scopeRef, serverName };
  }
}
