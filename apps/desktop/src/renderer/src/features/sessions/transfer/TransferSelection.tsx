import { useId, useMemo } from "react";
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  SessionTransferPreviewResponse,
  SessionTransferStartRequest,
} from "@ai-sidekicks/contracts/session/transfer";
import type { WorkspaceTransferFile } from "@ai-sidekicks/contracts/repo/transfer";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { placeName } from "#renderer/lib/place.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { historicalProviderName } from "#renderer/store/providers/name.js";
import type { useTransferIntent } from "./hooks/useTransferIntent.js";
import { TransferFiles } from "./TransferFiles.js";

/** Keep the provider choice independent of the destination’s current account. */
export function TransferSelection({
  sessionId,
  machine,
  source,
  choices,
  preview,
  confirm,
  failure,
  close,
  refresh,
}: {
  readonly sessionId: SessionId;
  readonly machine: MachineEntry;
  readonly source: MachineEntry;
  readonly choices: ReturnType<typeof useTransferIntent>;
  readonly preview: SessionTransferPreviewResponse;
  readonly confirm: (request: SessionTransferStartRequest) => void;
  readonly failure: string | undefined;
  readonly close: () => void;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { intent, change, prepare } = choices;
  const { mode } = intent;
  const provider = historicalProviderName(useProviderSections(), preview.provider);
  const { accounts, transferId, revision, waiting } = preview;
  const workspace = preview.filesUnavailable === undefined ? preview.workspace : undefined;
  const projectSession = !!workspace || preview.filesUnavailable !== undefined;
  const include = !!workspace && (intent.include ?? workspace.git);
  const selected = useMemo(() => {
    const files = new Set<WorkspaceTransferFile["path"]>();
    if (!intent.selected) return files;
    for (const file of workspace?.files ?? []) {
      if (file.untracked && !file.ignored && intent.selected.has(file.path)) files.add(file.path);
    }
    return files;
  }, [intent.selected, workspace]);
  const projects = preview.projects.filter((entry) => !include || entry.git === workspace?.git);
  const matches = projects.filter((entry) => entry.matches);
  const mount = intent.mount ?? (matches.length === 1 ? matches[0]?.repoMountId : undefined);
  const project = projects.find((entry) => entry.repoMountId === mount);
  const pathId = useId();
  const current = preview.sourcePinned ? undefined : accounts.find((entry) => entry.isCurrent);
  const followCurrent =
    !preview.sourcePinned && (intent.account === null || intent.account === undefined);
  const pin = intent.account ?? (accounts.length === 1 ? accounts[0]?.accountId : undefined);
  const accountId = (followCurrent ? current : accounts.find((entry) => entry.accountId === pin))
    ?.accountId;
  const needsFiles = include && !workspace?.git && !selected.size;
  const ready = accountId && (!projectSession || project) && !needsFiles;
  const accountName = (entry: (typeof accounts)[number]) =>
    entry.label === provider ? provider : provider + " · " + entry.label;
  const title = mode === "move" ? "Move" : "Copy";
  function start(): void {
    if (!ready || !accountId) return;
    confirm({
      transferId,
      sessionId,
      revision,
      mode,
      accountId,
      followCurrent,
      machineId: machine.machineId,
      afterWork: waiting !== undefined,
      ...(project && { projectId: project.projectId, repoMountId: project.repoMountId }),
      ...(workspace &&
        include && { files: { revision: workspace.revision, files: [...selected] } }),
    });
  }
  return (
    <>
      {projectSession && (
        <>
          {projects.length > 0 && (
            <label className="meridian-session-transfer__field">
              <span className="meridian-form__label">Project</span>
              <select
                className="meridian-form__input"
                aria-describedby={project ? pathId : undefined}
                value={project?.repoMountId ?? ""}
                onChange={(event) =>
                  change({
                    ...intent,
                    mount: projects.find((entry) => entry.repoMountId === event.currentTarget.value)
                      ?.repoMountId,
                  })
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
                      entry !== project && entry.path,
                      entry.matches && "Matching repository",
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                  </option>
                ))}
              </select>
            </label>
          )}
          {project && (
            <bdi id={pathId} className="meridian-session-transfer__path">
              {project.path}
            </bdi>
          )}
          {!project && !matches.length && (
            <div className="meridian-session-transfer__line">
              <span>Open a folder or clone a repository in New session</span>
              <button
                type="button"
                className="meridian-clickable-word"
                onClick={() => {
                  close();
                  prepare("newSession");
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
            value={accountId ? (followCurrent ? "follow" : "pin:" + accountId) : ""}
            onChange={(event) => {
              const value = event.currentTarget.value;
              const pick = accounts.find((entry) => "pin:" + entry.accountId === value);
              if ((value === "follow" && current) || pick)
                change({ ...intent, account: pick?.accountId ?? null });
            }}
          >
            <option value="" disabled>
              Choose {provider} account…
            </option>
            {current && <option value="follow">Follow current · {accountName(current)}</option>}
            {accounts.map((entry) => (
              <option key={entry.accountId} value={"pin:" + entry.accountId}>
                Pin to {accountName(entry)}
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
              prepare("providers");
            }}
          >
            Open Providers on {machine.name}
          </button>
        </div>
      )}
      {preview.filesUnavailable !== undefined && (
        <span className="meridian-form__blocked">{preview.filesUnavailable}</span>
      )}
      {workspace && (
        <>
          <label>
            <input
              type="checkbox"
              checked={include}
              onChange={(event) => change({ ...intent, include: event.currentTarget.checked })}
            />{" "}
            {workspace.git ? "Include workspace changes" : "Copy selected files into a new folder"}
          </label>
          {include ? (
            <>
              <TransferFiles
                workspace={workspace}
                selected={selected}
                onChange={(files) => change({ ...intent, selected: files })}
              />
              {needsFiles && (
                <span className="meridian-form__blocked">Select files for the new folder</span>
              )}
              <span className="meridian-dialog__description">
                {workspace.git ? "New worktree" : "New folder"} on {machine.name}
              </span>
            </>
          ) : null}
        </>
      )}
      {project && !include && (
        <span className="meridian-dialog__description">Edits stay on {source.name}</span>
      )}
      {!projectSession && (
        <span className="meridian-dialog__description">
          {[title + " chat files with the session", placeName(preview.chatPlace)]
            .filter(Boolean)
            .join(" · ")}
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
