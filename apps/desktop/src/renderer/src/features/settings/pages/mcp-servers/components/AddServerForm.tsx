import { useId, useRef, useState, type FormEvent, type ReactNode } from "react";

import type {
  McpDeclaredConfigMember,
  McpServerConfigInput,
  McpServerUpsertRequest,
  McpWritableBindingRef,
} from "@ai-sidekicks/contracts/mcp/server";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { MCP_SCOPE_WORDS } from "#renderer/lib/mcp/scope-words.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import type { Clock } from "#renderer/lib/clock.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";
import { HeldPairValues } from "../held-pair-values.js";
import { addServerRefusalLine, type McpMutationOutcome } from "../mutation.js";
import {
  NO_ATTACHED_PROJECT_WORDS,
  WRITABLE_MCP_SCOPES,
  type McpWritableScope,
} from "../scope-words.js";
import type { McpAddressTransport, McpServerRunKind, ServerDraft } from "../server-draft.js";
import { SERVER_TRANSPORT_WORDS } from "../transport-words.js";
import { MutationOutcomeLine } from "./MutationOutcomeLine.js";
import { RegistryValue } from "./RegistryValue.js";
import { NameValuePairs } from "./NameValuePairs.js";
import {
  attachedProjectsOf,
  ProjectListStatus,
  type ProjectListReading,
} from "#renderer/features/settings/components/ProjectListStatus.js";

/** Retained secrets travel by name only, and only while editing the same binding. */
export type RetainedValues = Pick<
  McpServerUpsertRequest,
  "keepEnv" | "keepHeaders" | "keepUrl" | "hasSecretArgs"
>;

/** Collect a declaration, clearing the write-only fields before handing it to the sender. */
export function AddServerForm(props: {
  /** What the form opens with. */
  readonly draft: ServerDraft;
  /** The last send's outcome, drawn under the form's buttons. */
  readonly outcome: McpMutationOutcome;
  /** The service's projects, which the project chooser offers. */
  readonly projects: ProjectListReading;
  /** True while a send from an earlier opening of the form is on its way. */
  readonly isAnotherSendInFlight: boolean;
  readonly onSend: (
    binding: McpWritableBindingRef,
    config: McpServerConfigInput,
    keep?: RetainedValues,
  ) => void;
  readonly onCancel: () => void;
  readonly sessionDirectory: SessionDirectoryState;
  readonly clock: Clock;
}): ReactNode {
  const { draft, outcome, projects, onSend, onCancel, sessionDirectory, clock } = props;
  const edit = draft.edit;
  const config = edit?.config;
  const providerSections = useProviderSections();
  const fieldIdPrefix = useId();
  const [serverName, setServerName] = useState(draft.name);
  const [providerId, setProviderId] = useState<ProviderId | undefined>(
    () =>
      edit?.binding.provider ??
      providerSections.find((candidate) => runKindsOf(candidate).includes(draft.runKind))?.provider,
  );
  const [scope, setScope] = useState<McpWritableScope>(edit?.binding.scope ?? "user");
  const [projectId, setProjectId] = useState<string | undefined>(undefined);
  const [chosenRunKind, setRunKind] = useState<McpServerRunKind>(draft.runKind);
  const [command, setCommand] = useState(draft.command);
  const [argumentLines, setArgumentLines] = useState(draft.argumentLines);
  const [startupTimeout, setStartupTimeout] = useState(String(config?.startupTimeoutSec ?? ""));
  const [mustStart, setMustStart] = useState(config?.required ?? false);
  const [addedNames, setAddedNames] = useState<readonly string[]>([]);
  const [retainedNames, setRetainedNames] = useState<readonly string[]>(
    config?.transport === "stdio" ? (config.envVarNames ?? []) : (config?.headerNames ?? []),
  );
  const [heldValues] = useState(() => new HeldPairValues());
  const addressInput = useRef<HTMLInputElement>(null);
  const noAttachedProjectLine = useRef<HTMLParagraphElement>(null);

  const section =
    providerId === undefined
      ? providerSections[0]
      : providerSections.find((candidate) => candidate.provider === providerId);
  const runKinds = section === undefined ? [] : runKindsOf(section);
  const runKind = runKinds.includes(chosenRunKind) ? chosenRunKind : runKinds[0];
  const addressTransport = section === undefined ? undefined : addressTransportOf(section, draft);
  const declares = (member: McpDeclaredConfigMember): boolean =>
    section?.mcp.configMembers.includes(member) === true;
  const attachedProjects = attachedProjectsOf(projects.state);
  const project =
    projectId === undefined
      ? attachedProjects[0]
      : attachedProjects.find((candidate) => candidate.projectId === projectId);
  // Served with none attached: `Add the server` stays pressable and its press says why on the line.
  const isWithoutAttachedProject =
    !edit &&
    scope !== "user" &&
    projects.state.status === "served" &&
    attachedProjects.length === 0;
  const binding =
    section === undefined
      ? undefined
      : (edit?.binding ?? bindingOf(section.provider, scope, serverName.trim(), project));
  // A command runs over `stdio`; an address over the transport the provider takes for one.
  const transport =
    runKind === "command" ? "stdio" : runKind === "address" ? addressTransport : undefined;
  const isSendHeld =
    (binding === undefined && !isWithoutAttachedProject) ||
    transport === undefined ||
    outcome.kind === "sending" ||
    props.isAnotherSendInFlight;

  const onSubmit = (event: FormEvent<HTMLFormElement>): void => {
    event.preventDefault();
    // `Add the server` is not pressable while the send is held, so the form is never sent then.
    if (isSendHeld || transport === undefined) {
      return;
    }
    // No project to write to: nothing is taken from the form, and the line saying why takes focus.
    if (binding === undefined) {
      noAttachedProjectLine.current?.focus({ preventScroll: true });
      return;
    }
    if (!heldValues.ready()) return;
    const pairs = heldValues.take(
      transport === "stdio" ? draft.environmentVariables : draft.headers,
    );
    const kept = retainedNames.filter((name) => !Object.hasOwn(pairs, name));
    setAddedNames([]);
    const memberValues = {
      ...(declares("startupTimeoutSec") &&
      (startupTimeout || config?.startupTimeoutSec !== undefined)
        ? { startupTimeoutSec: startupTimeout ? Number(startupTimeout) : null }
        : {}),
      ...(declares("required") && (config === undefined || mustStart !== Boolean(config.required))
        ? { required: mustStart }
        : {}),
    };
    const hasPairs = Object.keys(pairs).length > 0;
    const previousNames = config?.transport === "stdio" ? config.envVarNames : config?.headerNames;
    const changedPairs = hasPairs || (previousNames?.length ?? 0) !== kept.length;
    if (transport === "stdio") {
      const args = [
        ...heldValues.takeArguments(draft.arguments ?? []),
        ...argumentLines.split("\n").filter((line) => line !== ""),
      ];
      const changedArgs = argumentLines !== draft.argumentLines || !edit;
      onSend(
        binding,
        {
          transport,
          command: command.trim(),
          ...(changedArgs && (edit || args.length) ? { args: args.length ? args : null } : {}),
          ...(changedPairs ? { env: pairs } : {}),
          ...memberValues,
        },
        {
          ...(changedPairs && kept.length ? { keepEnv: kept } : {}),
          ...(changedArgs && (edit || draft.arguments)
            ? {
                hasSecretArgs:
                  draft.arguments?.some(
                    (argument) =>
                      argument.isSecret ||
                      argument.value?.variables.some((field) => field.isSecret),
                  ) ?? false,
              }
            : {}),
        },
      );
      return;
    }
    const address = draft.addressTemplate
      ? heldValues.takeTemplate(draft.addressTemplate)
      : takeWriteOnlyValue(addressInput.current).trim();
    const keepUrl = Boolean(edit && address === "");
    onSend(
      binding,
      {
        transport,
        url: keepUrl ? draft.address : address,
        ...(changedPairs ? { headers: pairs } : {}),
        ...memberValues,
      },
      {
        ...(changedPairs && kept.length ? { keepHeaders: kept } : {}),
        ...(keepUrl ? { keepUrl } : {}),
      },
    );
  };

  const fieldId = (field: string): string => `${fieldIdPrefix}-${field}`;
  return (
    <form className="meridian-mcp__add-form" onSubmit={onSubmit}>
      {!edit && (
        <>
          <label className="meridian-form__field">
            <span className="meridian-form__label">Name</span>
            <input
              className="meridian-form__input meridian-form__input--wire"
              type="text"
              required
              autoComplete="off"
              spellCheck={false}
              value={serverName}
              onChange={(event) => {
                setServerName(event.currentTarget.value);
              }}
            />
          </label>
          <label className="meridian-form__field">
            <span className="meridian-form__label">Provider</span>
            <select
              className="meridian-form__input"
              required
              value={section?.provider ?? ""}
              onChange={(event) => {
                const picked = providerSections.find(
                  (candidate) => candidate.provider === event.currentTarget.value,
                );
                setProviderId(picked?.provider);
                for (const name of addedNames) heldValues.remove(name);
                setAddedNames([]);
                if (picked) {
                  const kinds = runKindsOf(picked);
                  if (!kinds.includes(chosenRunKind) && kinds[0]) setRunKind(kinds[0]);
                }
              }}
            >
              {providerSections.map((candidate) => (
                <option key={candidate.provider} value={candidate.provider}>
                  {candidate.name}
                </option>
              ))}
            </select>
          </label>
          <label className="meridian-form__field">
            <span className="meridian-form__label">Where it applies</span>
            <select
              className="meridian-form__input"
              value={scope}
              onChange={(event) => {
                const picked = WRITABLE_MCP_SCOPES.find(
                  (candidate) => candidate === event.currentTarget.value,
                );
                if (picked !== undefined) {
                  setScope(picked);
                }
              }}
            >
              {WRITABLE_MCP_SCOPES.map((candidate) => (
                <option key={candidate} value={candidate}>
                  {MCP_SCOPE_WORDS[candidate]}
                </option>
              ))}
            </select>
          </label>
          {scope === "user" ? null : (
            <div className="meridian-form__field">
              {isWithoutAttachedProject ? (
                <span className="meridian-form__label">Project</span>
              ) : (
                <label className="meridian-form__label" htmlFor={fieldId("project")}>
                  Project
                </label>
              )}
              <ProjectListStatus projects={projects} clock={clock} />
              {isWithoutAttachedProject ? (
                <p
                  ref={noAttachedProjectLine}
                  className="meridian-settings-page__aside"
                  tabIndex={-1}
                >
                  {NO_ATTACHED_PROJECT_WORDS}
                </p>
              ) : null}
              {projects.state.status === "served" && !isWithoutAttachedProject ? (
                <select
                  id={fieldId("project")}
                  className="meridian-form__input"
                  required
                  value={project?.projectId ?? ""}
                  onChange={(event) => {
                    setProjectId(event.currentTarget.value);
                  }}
                >
                  {!project && <option value="">Choose a project</option>}
                  {attachedProjects.map((candidate) => (
                    <option key={candidate.projectId} value={candidate.projectId}>
                      {candidate.name}
                    </option>
                  ))}
                </select>
              ) : null}
              {scope === "local" && section?.mcp.isLocalScopeEmulated && (
                <span className="meridian-settings-page__aside">
                  Not in {section.name} sessions started in a terminal
                </span>
              )}
            </div>
          )}
          <label className="meridian-form__field">
            <span className="meridian-form__label">How it runs</span>
            <select
              className="meridian-form__input"
              value={runKind ?? ""}
              onChange={(event) => {
                const picked = runKinds.find(
                  (candidate) => candidate === event.currentTarget.value,
                );
                if (picked !== undefined && picked !== runKind) {
                  for (const name of addedNames) heldValues.remove(name);
                  setAddedNames([]);
                  setRunKind(picked);
                }
              }}
            >
              {runKinds.map((candidate) => (
                <option key={candidate} value={candidate}>
                  {RUN_KIND_WORDS[candidate]}
                </option>
              ))}
            </select>
          </label>
        </>
      )}
      {runKind === "command" ? (
        <>
          <label className="meridian-form__field">
            <span className="meridian-form__label">Command</span>
            <input
              className="meridian-form__input meridian-form__input--wire"
              type="text"
              required
              autoComplete="off"
              spellCheck={false}
              value={command}
              onChange={(event) => {
                setCommand(event.currentTarget.value);
              }}
            />
          </label>
          <div className="meridian-form__field">
            <label className="meridian-form__label" htmlFor={fieldId("arguments")}>
              Arguments
            </label>
            {draft.arguments?.map((argument, index) => (
              <RegistryValue
                key={index}
                field={argument}
                {...(argument.value ? { template: argument.value } : {})}
                values={heldValues}
              />
            ))}
            <TextBox
              id={fieldId("arguments")}
              className="meridian-form__input meridian-form__input--wire"
              fieldClassName="meridian-form__text-area"
              rows={2}
              // One line for each argument and one to type the next in, with no cap.
              maxRows={argumentLines.split("\n").length + 1}
              placeholder={
                edit?.hasSecretArgs
                  ? "Leave blank to keep saved arguments"
                  : "One per line, in order"
              }
              spellCheck={false}
              value={argumentLines}
              onChange={(event) => {
                setArgumentLines(event.currentTarget.value);
              }}
            />
          </div>
        </>
      ) : null}
      {runKind === "address" && draft.addressTemplate ? (
        <div className="meridian-form__field">
          <span className="meridian-form__label">Address</span>
          <RegistryValue template={draft.addressTemplate} values={heldValues} />
        </div>
      ) : runKind === "address" ? (
        <label className="meridian-form__field">
          <span className="meridian-form__label">Address</span>
          <input
            ref={addressInput}
            className="meridian-form__input meridian-form__input--wire"
            // A typed password can precede the @ that identifies it in an address.
            type="password"
            required={!edit}
            autoComplete="off"
            spellCheck={false}
            placeholder={edit ? draft.address : undefined}
            defaultValue={edit ? "" : draft.address}
          />
        </label>
      ) : null}
      {declares("startupTimeoutSec") ? (
        <label className="meridian-form__field">
          <span className="meridian-form__label">Start-up timeout</span>
          <span className="meridian-mcp__figure-field">
            <input
              className="meridian-form__input"
              type="number"
              min={1}
              step={1}
              value={startupTimeout}
              onChange={(event) => {
                setStartupTimeout(event.currentTarget.value);
              }}
            />
            <span className="meridian-settings-page__aside">seconds</span>
          </span>
        </label>
      ) : null}
      {declares("required") ? (
        <div className="meridian-form__field">
          <Switch
            label="Must start for a run to start"
            checked={mustStart}
            onCheckedChange={setMustStart}
          />
        </div>
      ) : null}
      {runKind && (
        <NameValuePairs
          key={`${runKind}-${section?.provider}`}
          kind={runKind === "command" ? "environment" : "headers"}
          askedNames={runKind === "command" ? draft.environmentVariables : draft.headers}
          addedNames={addedNames}
          retainedNames={retainedNames}
          heldValues={heldValues}
          onNameAdded={(name) => {
            setAddedNames((held) => (held.includes(name) ? held : [...held, name]));
          }}
          onRemove={(name) => {
            setRetainedNames((held) => held.filter((existing) => existing !== name));
            setAddedNames((held) => held.filter((existing) => existing !== name));
          }}
        />
      )}
      <span className="meridian-mcp__add-actions">
        <button
          type="submit"
          className={
            "meridian-settings-page__action " +
            "meridian-settings-page__action--primary meridian-action-button"
          }
          disabled={isSendHeld}
        >
          {edit ? "Save changes" : "Add the server"}
        </button>
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button"
          onClick={onCancel}
        >
          Cancel
        </button>
      </span>
      <MutationOutcomeLine
        outcome={outcome}
        sessionDirectory={sessionDirectory}
        clock={clock}
        refusalLineFor={
          edit
            ? (refusal) => ({
                code: "mcp-edit-refused",
                detail: refusedActWords("save changes", refusal),
              })
            : addServerRefusalLine
        }
      />
    </form>
  );
}

/** The words `How it runs` offers each run kind in. */
const RUN_KIND_WORDS: Readonly<Record<McpServerRunKind, string>> = {
  command: SERVER_TRANSPORT_WORDS.stdio,
  address: SERVER_TRANSPORT_WORDS.http,
};

/** How a provider's servers may run, by the transports its driver declares. */
function runKindsOf(section: ProviderSection): readonly McpServerRunKind[] {
  const { transports } = section.mcp;
  return [
    ...(transports.includes("stdio") ? (["command"] as const) : []),
    ...(transports.some((transport) => transport !== "stdio") ? (["address"] as const) : []),
  ];
}

/**
 * The transport an address is reached over: the one a registry result names where the provider
 * takes it, otherwise `http` where the provider takes it, otherwise the provider's other one.
 */
function addressTransportOf(
  section: ProviderSection,
  draft: ServerDraft,
): McpAddressTransport | undefined {
  const offered = section.mcp.transports.filter(
    (transport): transport is McpAddressTransport => transport !== "stdio",
  );
  if (draft.addressTransport !== undefined && offered.includes(draft.addressTransport)) {
    return draft.addressTransport;
  }
  return offered.includes("http") ? "http" : offered[0];
}

/** The binding the form writes: none for a project's scope until a project is attached. */
function bindingOf(
  provider: ProviderId,
  scope: McpWritableScope,
  serverName: string,
  project: ProjectListEntry | undefined,
): McpWritableBindingRef | undefined {
  if (scope === "user") {
    return { scope, provider, serverName };
  }
  if (project === undefined) {
    return undefined;
  }
  return {
    scope,
    provider,
    scopeRef: project.folderPath,
    ...(typeof project.place === "object" ? { place: project.place } : {}),
    serverName,
  };
}
