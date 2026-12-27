import { Popover } from "@base-ui/react/popover";
import { useState } from "react";
import type {
  WorkflowSecretCreateRequest,
  WorkflowSecretId,
  WorkflowSecretUpdateRequest,
} from "@ai-sidekicks/contracts/workflow/secret";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { ActionButton } from "../../components/ActionButton.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import { WorkflowRefusal } from "../../components/WorkflowRefusal.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import { secretReference, type WorkflowSecrets } from "../hooks/useWorkflowSecrets.js";
import type { Inspection } from "./context.js";

/** Select a reference for the step. Only the management form targets a particular record. */
export function SecretField(props: {
  readonly inspection: Inspection;
  readonly secrets: WorkflowSecrets;
  readonly help: string | undefined;
  readonly label: string;
  readonly value: unknown;
  readonly set: (value: unknown) => void;
}): React.JSX.Element {
  const { inspection, label, value, set, secrets } = props;
  const { bridge } = inspection.location.sources;
  const { choices, owners, projects, state, retry } = secrets;
  const selected = typeof value === "string" ? choices.get(value) : undefined;
  const [name, setName] = useState("");
  const [destination, setDestination] = useState("");
  const [editor, show] = useState<"create" | "manage">();
  const [recordId, chooseRecord] = useState<WorkflowSecretId>();
  const project = [...owners.keys()].find((id) => id === destination);
  const record = selected?.records.find(
    ({ secret, status }) =>
      secret.secretId === recordId && (status === "active" || status === "removed"),
  );

  function ownerCurrent(): boolean {
    if (record?.secret.scope === "shared" || secrets.projectsCurrent()) return true;
    secrets.retryProjects();
    inspection.editing.report("Projects changed. Check the owner and try again.");
    return false;
  }

  function close(): void {
    show(undefined);
    retry();
  }
  const create = useWorkflowCall(
    ({ request }: { request: WorkflowSecretCreateRequest; node: Inspection["node"] }) =>
      callDaemon(bridge, "workflow.secret.create", request),
    (created, { node }) => {
      // A collection row can move while the credential store is answering.
      if (node.params !== inspection.node.params) {
        inspection.editing.report("Secret created · The step changed. Choose the secret again.");
      } else if (value !== secretReference(created)) {
        set(secretReference(created));
      }
      close();
    },
  );
  const update = useWorkflowCall(
    (request: WorkflowSecretUpdateRequest) => callDaemon(bridge, "workflow.secret.update", request),
    close,
  );
  const remove = useWorkflowCall(
    (secretId: WorkflowSecretId) => callDaemon(bridge, "workflow.secret.delete", { secretId }),
    // The same project reference may be used in other repositories. Only an
    // explicit selection in the field changes it.
    close,
  );
  const busy = [create.state, update.state, remove.state].some((act) => act.kind === "sending");
  return (
    <fieldset>
      <legend>{label}</legend>
      <select
        aria-label={label}
        value={
          typeof value !== "string" || value === ""
            ? ""
            : selected === undefined
              ? "missing"
              : value
        }
        disabled={busy}
        onChange={(event) => {
          show(undefined);
          set(event.target.value || undefined);
        }}
      >
        <option value="">Choose a secret</option>
        {typeof value === "string" && value !== "" && selected === undefined && (
          <option value="missing" disabled>
            {state.kind === "loaded" ? "Unavailable secret" : "Saved secret"}
          </option>
        )}
        {[...choices].map(([reference, group]) => (
          <option key={reference} value={reference}>
            {group.name} · {group.records.map(({ owner }) => owner).join(", ")}
          </option>
        ))}
      </select>
      {props.help !== undefined && <small>{props.help}</small>}
      {state.kind === "failed" && (
        <WorkflowRefusal
          action="load secrets"
          refusal={state.refusal}
          onTryAgain={state.retryStanding === "spent" ? retry : undefined}
        />
      )}
      {projects.status === "failed" && (
        <InlineRefusal
          isQuiet
          code="projects-unavailable"
          detail="Couldn’t load projects"
          attempt={projects}
          onTryAgain={projects.retryStanding === "spent" ? secrets.retryProjects : undefined}
        />
      )}
      <WorkflowPopover
        label="New secret"
        open={editor === "create"}
        disabled={busy && editor !== "create"}
        onOpenChange={(next) => {
          if (busy) return;
          show(next ? "create" : undefined);
          create.reset();
          if (next) {
            const { trigger, nodeHandles } = inspection.editing.graph;
            const parameter = trigger && nodeHandles[trigger.id]?.repositoryParam;
            const initial = parameter === undefined ? undefined : trigger?.params[parameter];
            setDestination(typeof initial === "string" ? initial : "");
            setName("");
          }
        }}
      >
        <label>
          Name
          <input
            value={name}
            disabled={busy}
            autoComplete="off"
            onChange={(event) => setName(event.target.value)}
          />
        </label>
        <label>
          Shared, or which project?
          <select
            value={destination}
            disabled={busy}
            onChange={(event) => {
              setDestination(event.target.value);
              create.reset();
            }}
          >
            <option value="">Shared</option>
            {destination !== "" && project === undefined && (
              <option value={destination} disabled>
                {projects.status === "reading" ? "Loading project…" : "Unavailable project"}
              </option>
            )}
            {[...owners].map(([id, owner]) => (
              <option key={id} value={id}>
                {owner}
              </option>
            ))}
          </select>
        </label>
        {editor === "create" && !busy && (destination === "" || project !== undefined) && (
          <SecretValue
            key={destination}
            label="Create secret"
            disabled={!name}
            submit={(secretValue) => {
              const { node } = inspection;
              if (destination === "")
                create.take({ node, request: { scope: "shared", name, secretValue } });
              else if (project !== undefined)
                create.take({
                  node,
                  request: { scope: "project", scopeRef: project, name, secretValue },
                });
            }}
          />
        )}
        {create.state.kind === "refused" && (
          <WorkflowRefusal action="create secret" refusal={create.state.refusal} />
        )}
      </WorkflowPopover>
      {selected !== undefined && (
        <WorkflowPopover
          label="Manage secret"
          title={selected.name}
          open={editor === "manage"}
          disabled={busy && editor !== "manage"}
          onOpenChange={(next) => {
            if (busy) return;
            if (next) secrets.checkOwners(selected);
            show(next ? "manage" : undefined);
            update.reset();
            remove.reset();
            chooseRecord(
              selected.records.length === 1 ? selected.records[0]?.secret.secretId : undefined,
            );
          }}
        >
          <label>
            Owner
            <select
              value={record?.secret.secretId ?? ""}
              disabled={busy}
              onChange={(event) => {
                const choice = selected.records.find(
                  ({ secret }) => secret.secretId === event.target.value,
                );
                chooseRecord(choice?.secret.secretId);
                update.reset();
                remove.reset();
              }}
            >
              <option value="" disabled>
                Choose a project
              </option>
              {selected.records.map(({ secret, owner, status }) => (
                <option
                  key={secret.secretId}
                  value={secret.secretId}
                  disabled={status === "unknown" || status === "ambiguous"}
                >
                  {owner}
                </option>
              ))}
            </select>
          </label>
          {selected.records.some(({ status }) => status === "ambiguous") && (
            <small>
              Some removed projects have secrets with the same name and creation time. Deletion is
              unavailable for those secrets.
            </small>
          )}
          {record !== undefined && (
            <>
              {editor === "manage" && !busy && record.status === "active" && (
                <SecretValue
                  key={record.secret.secretId}
                  label="Replace value"
                  submit={(secretValue) => {
                    if (ownerCurrent())
                      update.take({ secretId: record.secret.secretId, secretValue });
                  }}
                />
              )}
              <WorkflowPopover
                key={`${record.secret.secretId}:${record.status}:${record.owner}`}
                label="Delete"
                disabled={busy}
                title={`Delete ${selected.name} · ${record.owner}?`}
              >
                <Popover.Close
                  disabled={busy}
                  onClick={() => {
                    if (ownerCurrent()) remove.take(record.secret.secretId);
                  }}
                >
                  Delete
                </Popover.Close>
              </WorkflowPopover>
            </>
          )}
          {update.state.kind === "refused" && (
            <WorkflowRefusal action="replace value" refusal={update.state.refusal} />
          )}
          {remove.state.kind === "refused" && (
            <WorkflowRefusal action="delete secret" refusal={remove.state.refusal} />
          )}
        </WorkflowPopover>
      )}
    </fieldset>
  );
}

// The masked value lives only in this open form for this owner.
function SecretValue(props: {
  readonly label: string;
  readonly disabled?: boolean;
  readonly submit: (value: string) => void;
}): React.JSX.Element {
  const [value, change] = useState("");
  return (
    <>
      <label>
        Secret value
        <input
          type="password"
          autoComplete="new-password"
          value={value}
          onChange={(event) => change(event.target.value)}
        />
      </label>
      <ActionButton
        disabled={props.disabled === true || !value}
        onClick={() => {
          change("");
          props.submit(value);
        }}
      >
        {props.label}
      </ActionButton>
    </>
  );
}
