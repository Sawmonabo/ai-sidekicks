import { useState } from "react";
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  SessionTransferMode,
  SessionTransferPreviewResponse,
  SessionTransferStartRequest,
} from "@ai-sidekicks/contracts/session/transfer";
import type { WorkspaceTransferFile } from "@ai-sidekicks/contracts/repo/transfer";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { placeName } from "#renderer/lib/place.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { historicalProviderName } from "#renderer/store/providers/name.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { TransferFiles } from "./TransferFiles.js";

/** Only an unambiguous repository match or a single eligible account can be preselected. */
export function TransferSelection({
  sessionId,
  machine,
  source,
  mode,
  preview,
  confirm,
  failure,
  close,
  refresh,
}: {
  readonly sessionId: SessionId;
  readonly machine: MachineEntry;
  readonly source: MachineEntry;
  readonly mode: SessionTransferMode;
  readonly preview: SessionTransferPreviewResponse;
  readonly confirm: (request: SessionTransferStartRequest) => void;
  readonly failure: string | undefined;
  readonly close: () => void;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { bridge } = useSessionActions();
  const provider = historicalProviderName(useProviderSections(), preview.provider);
  const { workspace, accounts, transferId, revision, waiting } = preview;
  const [include, setInclude] = useState(workspace?.git ?? false);
  const [selected, setSelected] = useState<ReadonlySet<WorkspaceTransferFile["path"]>>(
    () => new Set(),
  );
  const projects = preview.projects.filter((entry) => !include || entry.git === workspace?.git);
  const matches = projects.filter((entry) => entry.matches);
  const [mount, setMount] = useState(() =>
    matches.length === 1 ? matches[0]?.repoMountId : undefined,
  );
  const project = projects.find((entry) => entry.repoMountId === mount);
  const [accountId, setAccountId] = useState(() =>
    accounts.length === 1 ? accounts[0]?.accountId : undefined,
  );
  const place = placeName(project?.place ?? preview.chatPlace);
  const needsFiles = include && workspace && !workspace.git && !selected.size;
  const ready = accountId && (!workspace || project) && !needsFiles;
  const title = mode === "move" ? "Move" : "Copy";
  function start(): void {
    if (!ready || !accountId) return;
    confirm({
      transferId,
      sessionId,
      revision,
      mode,
      accountId,
      machineId: machine.machineId,
      afterWork: waiting !== undefined,
      ...(project && { projectId: project.projectId, repoMountId: project.repoMountId }),
      ...(workspace &&
        include && { files: { revision: workspace.revision, files: [...selected] } }),
    });
  }
  return (
    <>
      {workspace && (
        <>
          {projects.length > 0 && (
            <label className="meridian-session-transfer__field">
              <span className="meridian-form__label">Project</span>
              <select
                className="meridian-form__input"
                value={project?.repoMountId ?? ""}
                onChange={(event) =>
                  setMount(
                    projects.find((entry) => entry.repoMountId === event.currentTarget.value)
                      ?.repoMountId,
                  )
                }
              >
                <option value="" disabled>
                  Choose project…
                </option>
                {projects.map((entry) => (
                  <option key={entry.repoMountId} value={entry.repoMountId}>
                    {[
                      entry.label,
                      placeName(entry.place),
                      entry.path,
                      entry.matches && "Matching repository",
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                  </option>
                ))}
              </select>
            </label>
          )}
          {project ? (
            <span className="meridian-dialog__description">
              {[place, project.path].filter(Boolean).join(" · ")}
            </span>
          ) : (
            <div className="meridian-session-transfer__line">
              <span>Open a folder or clone a repository in New session</span>
              <button
                type="button"
                className="meridian-clickable-word"
                onClick={() => {
                  close();
                  bridge.machines?.openOn(machine.machineId, { kind: "sessions" });
                }}
              >
                Set up on {machine.name}…
              </button>
            </div>
          )}
        </>
      )}
      {accounts.length > 0 ? (
        <label className="meridian-session-transfer__field">
          <span className="meridian-form__label">Provider</span>
          <select
            className="meridian-form__input"
            value={accountId ?? ""}
            onChange={(event) =>
              setAccountId(
                accounts.find((entry) => entry.accountId === event.currentTarget.value)?.accountId,
              )
            }
          >
            <option value="" disabled>
              Choose {provider} account…
            </option>
            {accounts.map((entry) => (
              <option key={entry.accountId} value={entry.accountId}>
                {entry.label === provider ? provider : provider + " · " + entry.label}
              </option>
            ))}
          </select>
        </label>
      ) : (
        <div className="meridian-session-transfer__line">
          <span>
            Sign in to {provider} on {machine.name}
          </span>
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => {
              close();
              bridge.machines?.openOn(machine.machineId, { kind: "settings", page: "providers" });
            }}
          >
            Open Providers on {machine.name}
          </button>
        </div>
      )}
      {workspace ? (
        <>
          <label>
            <input
              type="checkbox"
              checked={include}
              onChange={(event) => setInclude(event.currentTarget.checked)}
            />{" "}
            {workspace.git ? "Include workspace changes" : "Copy selected files into a new folder"}
          </label>
          {include ? (
            <>
              <TransferFiles workspace={workspace} selected={selected} onChange={setSelected} />
              {needsFiles && (
                <span className="meridian-form__blocked">Select files for the new folder</span>
              )}
              <span className="meridian-dialog__description">
                {workspace.git ? "New worktree" : "New folder"} on {machine.name}
              </span>
            </>
          ) : (
            project && (
              <span className="meridian-dialog__description">
                Use {project.path} · Edits stay on {source.name}
              </span>
            )
          )}
        </>
      ) : (
        <span className="meridian-dialog__description">
          {[title + " chat files with the session", place].filter(Boolean).join(" · ")}
        </span>
      )}
      {waiting && <span>{waiting}</span>}
      {failure && (
        <InlineRefusal isQuiet code="transfer-failed" detail={failure} onTryAgain={refresh} />
      )}
      <div className="meridian-dialog__actions">
        <button type="button" className="meridian-clickable-word" onClick={close}>
          Cancel
        </button>
        <button
          type="button"
          className="meridian-action-button meridian-action-button--regular meridian-accent-fill"
          disabled={!ready}
          onClick={start}
        >
          {waiting ? title + " after current work" : title + " to " + machine.name}
        </button>
      </div>
    </>
  );
}
