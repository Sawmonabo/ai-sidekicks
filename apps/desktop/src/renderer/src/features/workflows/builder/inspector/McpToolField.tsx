import { useContext, useMemo, useState } from "react";
import { WorkflowServiceReadyContext } from "../../service-ready.js";
import type { McpServerInventoryEntry, McpToolReading } from "@ai-sidekicks/contracts/mcp/server";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { WorkflowToolBinding } from "@ai-sidekicks/contracts/workflow/definition/document";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { bindingOf, mcpBindingKeyOf } from "#renderer/lib/mcp/binding.js";
import { originName, placedOrigins, serverPolicy } from "#renderer/lib/mcp/override-origins.js";
import { isProjectRoot } from "#renderer/lib/mcp/project-roots.js";
import { MCP_SCOPE_WORDS, pluginScopeWords } from "#renderer/lib/mcp/scope-words.js";
import {
  MCP_PROBE_FAILURE,
  MCP_PROBE_NOTICE,
  MCP_SERVER_STATUS_WORDS,
} from "#renderer/lib/mcp/server-status-words.js";
import {
  APPROVAL_MODE_WORDS,
  IDEMPOTENCY_CLASS_WORDS,
  TOOL_SETTING_SOURCE_WORDS,
  type McpToolSetting,
} from "#renderer/lib/mcp/tool-setting-words.js";
import { placedPath } from "#renderer/lib/place.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { mcpToolLabels } from "../parameters.js";
import { savedToolLabel } from "#renderer/lib/tool-labels.js";
import { useMcpAccounts } from "#renderer/services/daemon/hooks/useMcpAccounts.js";
import { missingSourceCount } from "#renderer/services/daemon/mcp/inventory.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { REOPEN_FAILED_FALLBACK } from "#renderer/services/transport/reopening-subscription.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { canUseProjectFolder, projectLists } from "#renderer/store/projects/list.js";
import { providerSectionOf } from "#renderer/store/providers/name.js";
import { ActionButton } from "../../components/ActionButton.js";
import type { Inspection } from "./context.js";

/** A server choice stays local until a tool completes the binding. Only that identity is saved. */
export function McpToolField(props: {
  readonly inspection: Inspection;
  readonly serverLabel: string;
  readonly toolLabel: string;
  readonly value: unknown;
  readonly set: (tool: WorkflowToolBinding | undefined) => void;
}): React.JSX.Element {
  const { inspection, serverLabel, toolLabel, set } = props;
  const { bridge, clock } = inspection.location.sources;
  const { state, paused, probeState, probe, retry } = inspection.editing.toolInventory;
  const probing = probeState === "checking";
  const inventory = state.kind === "loaded" ? state.value : undefined;
  const servers = inventory?.servers ?? [];
  const { providerSections, accounts, accountRead } = useMcpAccounts(bridge, clock, servers);
  const feed = projectListFeedFor(bridge);
  const projects = useProjectList(feed, useContext(WorkflowServiceReadyContext));
  const [pending, select] = useState("");
  const value = props.value as WorkflowToolBinding | undefined;
  const key = value?.binding ? mcpBindingKeyOf(value.binding) : pending;
  const selected = servers.find((server) => mcpBindingKeyOf(server) === key);
  const tools = selected && selected.bindingStoreUnavailable !== true ? selected.tools : undefined;
  const listed = useMemo(() => tools?.filter((row) => row.isListed), [tools]);
  const labels = useMemo(() => mcpToolLabels(tools ?? []), [tools]);
  const name = typeof value?.toolName === "string" ? value.toolName : "";
  const tool = tools?.find((row) => row.toolName === name);
  const missing = inventory === undefined ? 0 : missingSourceCount(inventory);
  const cause = inventory?.failedRoots.some((failure) => failure.cause === "noAccess")
    ? " · No access"
    : "";
  const pendingAccounts = accountRead.read !== undefined && accountRead.state.kind === "not-loaded";
  const { trigger, nodeHandles } = inspection.editing.graph;
  const repositoryParam = trigger && nodeHandles[trigger.id]?.repositoryParam;
  const triggerProject =
    repositoryParam === undefined ? undefined : trigger?.params[repositoryParam];
  const attached =
    projects.status === "served" ? projects.projects.filter(canUseProjectFolder) : [];
  const repository = attached.find((project) => project.projectId === triggerProject);
  return (
    <>
      <select
        aria-label={serverLabel}
        disabled={servers.length === 0}
        value={key}
        onChange={(event) => {
          select(event.currentTarget.value);
          if (value !== undefined) set(undefined);
        }}
      >
        <option value="">
          {state.kind === "loaded" && servers.length === 0 && missing === 0
            ? "No MCP servers"
            : "Choose a server"}
        </option>
        {key !== "" && !selected && (
          <option value={key} disabled>
            {state.kind === "loaded" && missing === 0 ? "Server unavailable" : "Saved server"}
          </option>
        )}
        {servers.map((server) => {
          const id = mcpBindingKeyOf(server);
          const section = providerSectionOf(providerSections, server.provider);
          const account =
            server.scope === "connector"
              ? accounts.find((row) => row.accountId === server.scopeRef)
              : undefined;
          const scope =
            server.scope === "plugin"
              ? pluginScopeWords(server.pluginLabel)
              : server.scope === "connector"
                ? [
                    section.mcp.connectorPlaceName ?? MCP_SCOPE_WORDS.connector,
                    account?.label ?? (pendingAccounts ? undefined : "Account unavailable"),
                  ]
                    .filter(Boolean)
                    .join(" · ")
                : server.scope === "local" || server.scope === "project"
                  ? `${placedPath(server.scopeRef, server.place)} · ${MCP_SCOPE_WORDS[server.scope]}`
                  : MCP_SCOPE_WORDS[server.scope];
          return (
            <option
              value={id}
              key={id}
              disabled={server.scope === "connector" && account === undefined}
            >
              {server.displayName ?? server.serverName} · {section.name} · {scope}
            </option>
          );
        })}
      </select>
      {selected && (
        <ServerAvailability
          entry={selected}
          accounts={accounts}
          projects={attached}
          repository={projects.status === "served" ? (repository ?? null) : undefined}
        />
      )}
      <label>
        {toolLabel}
        <select
          value={name}
          disabled={!listed?.length}
          onChange={(event) => {
            if (!selected) return;
            const toolName = event.currentTarget.value;
            select(key);
            set(toolName === "" ? undefined : { binding: bindingOf(selected), toolName });
          }}
        >
          <option value="">{listed?.length === 0 ? "No tools listed" : "Choose a tool"}</option>
          {name !== "" && !tool?.isListed && (
            <option value={name} disabled>
              {labels.get(name) ?? savedToolLabel(name)}
              {tools && " · Not listed"}
            </option>
          )}
          {listed?.map((row) => (
            <option key={row.toolName} value={row.toolName}>
              {labels.get(row.toolName)}
              {!row.enabled.value && " · Off"}
            </option>
          ))}
        </select>
      </label>
      {tool?.title && tool.title !== tool.toolWord && (
        <small>
          <bdi>{tool.title}</bdi>
        </small>
      )}
      {tool?.description && tool.description !== tool.title && <small>{tool.description}</small>}
      {state.kind === "loaded" && (
        <div className="meridian-workflow-line">
          <ActionButton disabled={probing} onClick={probe}>
            Refresh tools
          </ActionButton>
          <small>{MCP_PROBE_NOTICE}</small>
        </div>
      )}
      {(state.kind === "not-loaded" ||
        (state.kind === "loaded" && state.retryStanding === "retrying") ||
        projects.status === "reading" ||
        pendingAccounts ||
        probing) && <LoadingNotice clock={clock} title="Loading…" />}
      {probeState === "failed" && state.kind === "loaded" && (
        <InlineRefusal isQuiet code="mcp-probe" detail={MCP_PROBE_FAILURE} />
      )}
      {paused && <InlineRefusal {...REOPEN_FAILED_FALLBACK} isQuiet />}
      {state.kind === "failed" && (
        <InlineRefusal
          isQuiet
          code={state.refusal.code}
          detail="Couldn't load MCP servers"
          attempt={state.refusal}
          onTryAgain={state.retryStanding === "spent" ? retry : undefined}
        />
      )}
      {state.kind === "loaded" && state.retryStanding === "spent" && missing > 0 && (
        <InlineRefusal
          isQuiet
          code="mcp-incomplete"
          detail={`Couldn't load ${quantity(missing, "tool server source")}${cause}`}
          attempt={inventory}
          onTryAgain={retry}
        />
      )}
      {state.kind === "loaded" &&
        state.retryStanding === "spent" &&
        selected?.bindingStoreUnavailable && (
          <InlineRefusal
            isQuiet
            code="mcp-tool-settings"
            detail="Couldn't load tool settings"
            attempt={inventory}
            onTryAgain={retry}
          />
        )}
      {accountRead.state.kind === "failed" && (
        <InlineRefusal
          isQuiet
          code={accountRead.state.refusal.code}
          detail="Couldn't load accounts"
          attempt={accountRead.state.refusal}
          onTryAgain={
            accountRead.state.retryStanding === "spent"
              ? () => accountRead.read?.refresh("user-request")
              : undefined
          }
        />
      )}
      {projects.status === "failed" && (
        <InlineRefusal
          isQuiet
          code="project-list-unread"
          detail="Couldn't check which projects can use this server"
          attempt={projects}
          onTryAgain={
            projects.retryStanding === "spent" ? () => projectLists.reread(feed) : undefined
          }
        />
      )}
      {tool && (
        <ToolSettings
          tool={tool}
          sandboxed={inspection.editing.saved?.permissionLevel === "sandboxed"}
        />
      )}
    </>
  );
}

function ServerAvailability(props: {
  readonly entry: McpServerInventoryEntry;
  readonly accounts: readonly ListedProviderAccount[];
  readonly projects: readonly ProjectListEntry[];
  readonly repository: ProjectListEntry | null | undefined;
}): React.JSX.Element {
  const { entry, accounts, projects, repository } = props;
  const policy = serverPolicy(entry, projects, accounts);
  const lines = new Set(policy.markers);
  if (entry.enabled === false) lines.add("Server off");
  if (entry.status === "failed" || entry.status === "needsAuth")
    lines.add(entry.failureReason ?? MCP_SERVER_STATUS_WORDS[entry.status]);
  if (repository !== undefined && (entry.scope === "local" || entry.scope === "project")) {
    const root = { path: entry.scopeRef, ...(entry.place ? { place: entry.place } : {}) };
    if (repository === null || !isProjectRoot(repository, root))
      lines.add(`Requires ${originName(root, projects)}`);
  }
  for (const origin of placedOrigins(entry.disabledIn)) {
    lines.add(`Off in ${originName(origin, projects)}`);
  }
  for (const origin of placedOrigins(entry.supersededIn)) {
    lines.add(`Not used in ${originName(origin, projects)}`);
  }
  if (entry.supersededIn?.some((origin) => "managedLayer" in origin))
    lines.add("Not used · Organization takes precedence");
  return (
    <>
      {Array.from(lines, (line) => (
        <small key={line}>{line}</small>
      ))}
      {policy.sources.map((source) => (
        <small key={source}>
          Kept out by <WireFigure value={source} />
        </small>
      ))}
    </>
  );
}

function ToolSettings({
  tool,
  sandboxed,
}: {
  readonly tool: McpToolReading;
  readonly sandboxed: boolean;
}): React.JSX.Element {
  function source(setting: McpToolSetting): string {
    return setting.source === "override" ? "Set in Settings" : TOOL_SETTING_SOURCE_WORDS.server;
  }
  return (
    <fieldset>
      <legend>Settings › MCP servers</legend>
      <span>
        {tool.enabled.value ? "Tool on" : "Tool off"} · {source(tool.enabled)}
      </span>
      <div>
        <small>Ask before running</small>
        <div>
          {APPROVAL_MODE_WORDS[tool.approvalMode.value]} · {source(tool.approvalMode)}
        </div>
        {sandboxed && tool.approvalMode.value !== "approve" && (
          <small>Sandboxed blocks calls that need approval</small>
        )}
      </div>
      <div>
        <small>If a call is interrupted</small>
        <div>
          {IDEMPOTENCY_CLASS_WORDS[tool.idempotencyClass.value]} · {source(tool.idempotencyClass)}
        </div>
      </div>
    </fieldset>
  );
}
