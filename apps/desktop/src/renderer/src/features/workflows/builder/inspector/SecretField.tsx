import { refusedActWords } from "#renderer/lib/code-words.js";
import { useState } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type {
  WorkflowSecretCreateRequest,
  WorkflowSecretId,
} from "@ai-sidekicks/contracts/workflow/secret";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { ActionButton } from "../../components/ActionButton.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import { useWorkflowQuery } from "../../hooks/useWorkflowQuery.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import type { Inspection } from "./context.js";

/** Store only the selected secret's name and scope on the node. */
export function SecretField(props: {
  readonly inspection: Inspection;
  readonly label: string;
  readonly value: unknown;
  readonly set: (value: unknown) => void;
}): React.JSX.Element {
  const { inspection, label, value, set } = props;
  const { bridge } = inspection.location.sources;
  const project = inspection.editing.document.trigger?.params["project"];
  const [secretValue, setValue] = useState("");
  const [name, setName] = useState("");
  const [shared, setShared] = useState(true);
  const [open, setOpen] = useState(false);
  const { state, retry } = useWorkflowQuery(bridge, "workflow.secret.list", async (signal) =>
    unwrapDaemonReply(await callDaemon(bridge, "workflow.secret.list", {}, { signal })),
  );
  const choices =
    state.kind === "loaded"
      ? state.value.secrets.filter(
          (secret) => secret.scope === "shared" || secret.scopeRef === project,
        )
      : [];
  const selected = choices.find((row) => value === `secret://${row.scope}/${row.name}`);
  const close = (): void => {
    setValue("");
    setOpen(false);
    retry();
  };
  const create = useWorkflowCall(
    (request: WorkflowSecretCreateRequest) => callDaemon(bridge, "workflow.secret.create", request),
    (_result, request) => {
      set(`secret://${request.scope}/${request.name}`);
      close();
    },
  );
  const update = useWorkflowCall(
    (secretId: WorkflowSecretId) =>
      callDaemon(bridge, "workflow.secret.update", { secretId, secretValue }),
    close,
  );
  const remove = useWorkflowCall(
    (secretId: WorkflowSecretId) => callDaemon(bridge, "workflow.secret.delete", { secretId }),
    () => {
      set(undefined);
      close();
    },
  );
  return (
    <fieldset>
      <legend>{label}</legend>
      <select
        aria-label={label}
        value={typeof value === "string" ? value : ""}
        onChange={(event) => {
          set(event.target.value || undefined);
        }}
      >
        <option value="">Choose a secret</option>
        {choices.map((row) => (
          <option key={row.secretId} value={`secret://${row.scope}/${row.name}`}>
            {row.name} · {row.scope}
          </option>
        ))}
      </select>
      {state.kind === "failed" && (
        <small role="alert">
          {refusedActWords("load secrets", state.refusal)}
          <ActionButton onClick={retry}>Try again</ActionButton>
        </small>
      )}
      <WorkflowPopover
        label={selected === undefined ? "New secret" : "Manage secret"}
        open={open}
        onOpenChange={(next) => {
          setOpen(next);
          setValue("");
        }}
      >
        {selected === undefined && (
          <>
            <label>
              Name
              <input
                value={name}
                autoComplete="off"
                onChange={(event) => {
                  setName(event.target.value);
                }}
              />
            </label>
            <label>
              Scope
              <select
                value={shared ? "shared" : "project"}
                onChange={(event) => {
                  setShared(event.target.value === "shared");
                }}
              >
                <option value="shared">Shared</option>
                <option disabled={typeof project !== "string"} value="project">
                  Project
                </option>
              </select>
            </label>
          </>
        )}
        <label>
          Secret value
          <input
            type="password"
            autoComplete="new-password"
            value={secretValue}
            onChange={(event) => {
              setValue(event.target.value);
            }}
          />
        </label>
        <ActionButton
          disabled={!secretValue}
          onClick={() => {
            if (selected !== undefined) update.take(selected.secretId);
            else
              create.take(
                shared
                  ? { scope: "shared", name, secretValue }
                  : { scope: "project", scopeRef: project as ProjectId, name, secretValue },
              );
          }}
        >
          {selected === undefined ? "Create secret" : "Replace secret"}
        </ActionButton>
        {selected !== undefined && (
          <WorkflowPopover label="Delete secret" title={`Delete ${selected.name}?`}>
            <ActionButton
              onClick={() => {
                remove.take(selected.secretId);
              }}
            >
              Delete
            </ActionButton>
          </WorkflowPopover>
        )}
        {[create.state, update.state, remove.state].map((result, i) =>
          result.kind === "refused" ? (
            <small key={i} role="alert">
              {refusedActWords("change this secret", result.refusal)}
            </small>
          ) : null,
        )}
      </WorkflowPopover>
    </fieldset>
  );
}
