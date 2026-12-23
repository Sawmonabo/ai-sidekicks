import { Collapsible } from "@base-ui/react/collapsible";
import { useId, useState, type ReactNode } from "react";

import type { MachineSettings } from "@ai-sidekicks/contracts/machine/settings";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { placedPath } from "#renderer/lib/place.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { ProjectRemoval } from "../../components/ProjectRemoval.js";
import { Rename } from "../../components/Rename.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { useRowEdit } from "../../hooks/useRowEdit.js";
import { branchRefusalDetail, PatternField } from "./BranchNames.js";
import { EnvironmentRows } from "./EnvironmentRows.js";
import { WorktreeSetup } from "./WorktreeSetup.js";

/** One attachment. Closing its fold keeps any unsaved setup draft and its refusal. */
export function ProjectRow(props: ProjectRowProps): ReactNode {
  const { project, bridge, settings, sessionDirectory, editor } = props;
  const { name, place, projectId, repoMountId, sessionCount } = project;
  const archive = useRowEdit();
  const isArchived = project.state === "archived";
  const folder = placedPath(project.folderPath, place);
  const sessions = `${formatCount(sessionCount)} ${sessionCount === 1 ? "session" : "sessions"}`;
  const count = isArchived ? `${sessions} kept` : sessions;
  const archiveAction = (
    <>
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={archive.pending}
        onClick={() =>
          archive.submit(() =>
            callDaemon(bridge, isArchived ? "project.reactivate" : "project.archive", {
              projectId,
            }),
          )
        }
      >
        {isArchived ? "Unarchive" : "Archive"}
      </button>
      {archive.refusal === undefined ? null : (
        <InlineRefusal
          code={archive.refusal.code}
          detail={archive.refusal.detail}
          attempt={archive.refusal}
        />
      )}
    </>
  );
  if (project.isDistributionRemoved === true && typeof place === "object") {
    return (
      <div className="meridian-settings-projects__line">
        <WireFigure value={name} />
        <WireFigure value={`${place.distro} is no longer on this computer.`} />
        <ProjectRemoval
          bridge={bridge}
          project={project}
          sessionDirectory={sessionDirectory}
          label="Remove"
        />
      </div>
    );
  }
  const summary = (
    <>
      <WireFigure value={name} />
      <WireFigure value={folder} />
      <span className="meridian-settings-page__aside">{count}</span>
    </>
  );
  if (isArchived) {
    return (
      <div className="meridian-settings-projects__line">
        {summary}
        {archiveAction}
      </div>
    );
  }
  return (
    <Collapsible.Root>
      <Collapsible.Trigger className="meridian-settings-projects__line meridian-settings-projects__trigger meridian-disclosure-trigger">
        {summary}
      </Collapsible.Trigger>
      <Collapsible.Panel hiddenUntilFound>
        <div
          className="meridian-settings-page__block meridian-settings-projects__details"
          {...settingsControlAnchor({ id: projectId, label: name })}
        >
          <WorktreeSetup bridge={bridge} project={project} />
          {settings === undefined ? null : <Overrides {...props} settings={settings} />}
          <div className="meridian-settings-projects__line">
            <Rename
              name={name}
              label="Project name"
              canSubmit={(draft) => draft.trim() !== ""}
              rename={(name) => callDaemon(bridge, "project.rename", { projectId, name })}
            />
            {repoMountId === null || settings === undefined || editor === undefined ? null : (
              <OpenInEditor
                bridge={bridge}
                repoMountId={repoMountId}
                folder={folder}
                editor={editor}
              />
            )}
            {archiveAction}
            <ProjectRemoval
              bridge={bridge}
              project={project}
              sessionDirectory={sessionDirectory}
              label="Delete"
            />
          </div>
        </div>
      </Collapsible.Panel>
    </Collapsible.Root>
  );
}

interface ProjectRowProps {
  readonly bridge: PlatformBridge;
  readonly project: ProjectListEntry;
  readonly projects: readonly ProjectListEntry[];
  readonly sessionDirectory: SessionDirectoryState;
  readonly settings: MachineSettings | undefined;
  readonly editor: string | undefined;
}

function Overrides(props: ProjectRowProps & { readonly settings: MachineSettings }): ReactNode {
  const { project, bridge, settings, projects } = props;
  const { projectId, branchPattern } = project;
  const environment = useRowEdit();
  const branch = useRowEdit();
  const id = useId();
  return (
    <>
      <EnvironmentRows
        rows={project.environmentRows}
        inherited={settings.environmentRows}
        pending={environment.pending}
        onChange={(environmentRows) =>
          environment.submit(() =>
            callDaemon(bridge, "project.environment.update", { projectId, environmentRows }),
          )
        }
      />
      {environment.refusal === undefined ? null : (
        <InlineRefusal
          isQuiet
          code={environment.refusal.code}
          detail={environment.refusal.detail}
          attempt={environment.refusal}
        />
      )}
      <div className="meridian-settings-projects__line">
        <label htmlFor={id}>Branch names for this project</label>
        <PatternField
          id={id}
          pattern={branchPattern ?? ""}
          inherited={settings.branchNamePattern}
          pending={branch.pending}
          onChange={(pattern) =>
            branch.submit(() =>
              callDaemon(bridge, "project.branchPattern.update", {
                projectId,
                pattern: pattern === "" ? null : pattern,
              }),
            )
          }
        />
        {branchPattern === null ? null : (
          <span className="meridian-settings-page__aside">
            Overrides the Every project setting.
          </span>
        )}
      </div>
      {branch.refusal === undefined ? null : (
        <InlineRefusal
          isQuiet
          code={branch.refusal.code}
          detail={branchRefusalDetail(branch.refusal, projects)}
          attempt={branch.refusal}
        />
      )}
    </>
  );
}

function OpenInEditor(props: {
  readonly bridge: PlatformBridge;
  readonly repoMountId: RepoMountId;
  readonly folder: string;
  readonly editor: string;
}): ReactNode {
  const { bridge, repoMountId, folder, editor } = props;
  const { submit, pending, refusal } = useRowEdit();
  const [receipt, setReceipt] = useState<string>();
  const open = async (): Promise<DaemonReply<void>> => {
    const reply = await callDaemon(bridge, "repoMount.read", { repoMountId });
    if (reply.status === "refused") return reply;
    const ref = reply.fileRefs?.[reply.value.canonicalRoot];
    try {
      if (ref === undefined) throw new Error("Couldn't open this folder");
      await bridge.native.openInEditor(ref);
      return { status: "served", value: undefined };
    } catch (error) {
      return { status: "refused", refusal: normalizeWireRejection("project-editor", error) };
    }
  };
  return (
    <>
      <HoverLabel text={`Opens ${folder} in ${editor}`} textRole="description">
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending}
          onClick={() => {
            setReceipt(undefined);
            submit(open, () => setReceipt(`${folder} was handed to ${editor}.`));
          }}
        >
          Open in editor
        </button>
      </HoverLabel>
      {receipt === undefined ? null : (
        <AnnouncedLine element="span" words={receipt} politeness="polite" />
      )}
      {refusal === undefined ? null : (
        <InlineRefusal code={refusal.code} detail={refusal.detail} attempt={refusal} />
      )}
    </>
  );
}
