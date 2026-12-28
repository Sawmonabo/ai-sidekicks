import { Collapsible } from "@base-ui/react/collapsible";
import { useId, useState, type ReactNode } from "react";

import type { MachineSettings } from "@ai-sidekicks/contracts/machine/settings";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import { findEditor } from "#shared/editor-catalog.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useUntilNextAct } from "#renderer/hooks/useUntilNextAct.js";
import { placedPath } from "#renderer/lib/place.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { formatCount, formatWireString } from "#renderer/lib/wire/figures.js";
import {
  abandonedReadRefusal,
  callDaemon,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useCatalogEditor } from "#renderer/registries/screens/hooks/useCatalogEditor.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { ProjectRemoval } from "../../components/ProjectRemoval.js";
import { Rename } from "../../components/Rename.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import type { SettingsControl } from "../../types.js";
import { branchRefusalDetail, PatternField } from "./BranchNames.js";
import { projectControls, type ActiveProjectControls } from "./controls.js";
import { EnvironmentRows } from "./EnvironmentRows.js";
import { WorktreeSetup } from "./WorktreeSetup.js";

/** One attachment. Closing its fold keeps any unsaved setup draft and its refusal. */
export function ProjectRow(props: ProjectRowProps): ReactNode {
  const { project, bridge, settings, sessionDirectory, editorId, onEditorChanged } = props;
  const { name, place, projectId, repoMountId, sessionCount } = project;
  const archive = useRowEdit();
  const environment = useRowEdit({
    bridge,
    key: JSON.stringify(["environment", projectId, repoMountId]),
    saved: project.environmentRows,
    isCurrent: props.isCurrent,
  });
  const branch = useRowEdit({
    bridge,
    key: JSON.stringify(["branch", projectId, repoMountId]),
    saved: project.branchPattern ?? "",
    keepSupersededDraft: true,
    isCurrent: props.isCurrent,
  });
  const row = projectControls(project);
  const isCurrent = props.isCurrent();
  const setupKey = useCatalogEditor(
    bridge,
    row.kind === "active" ? projectId : undefined,
    isCurrent,
  );
  if (row.kind === "removed") {
    return (
      <div inert={!isCurrent} className="meridian-settings-projects__line">
        <WireFigure value={name} />
        <WireFigure value={`${row.distro} is no longer on this computer.`} />
        <ProjectRemoval
          bridge={bridge}
          project={project}
          sessionDirectory={sessionDirectory}
          control={row.controls.remove}
          label={row.controls.remove.label}
        />
      </div>
    );
  }
  const isArchived = row.kind === "archived";
  const folder = placedPath(project.folderPath, place);
  const sessions = `${formatCount(sessionCount)} ${sessionCount === 1 ? "session" : "sessions"}`;
  const count = isArchived ? `${sessions} kept` : sessions;
  const archiveAction = (
    <>
      <button
        {...settingsControlAnchor(row.controls.archive)}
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
        {row.controls.archive.label}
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
  const summary = (
    <>
      <WireFigure value={name} />
      <WireFigure value={folder} />
      <span className="meridian-settings-page__aside">{count}</span>
    </>
  );
  if (isArchived) {
    return (
      <div inert={!isCurrent} className="meridian-settings-projects__line">
        {summary}
        {archiveAction}
      </div>
    );
  }
  return (
    <Collapsible.Root
      defaultOpen={
        environment.pending ||
        branch.pending ||
        !!environment.refusal ||
        !!branch.refusal ||
        branch.draft !== undefined ||
        branch.supersededDraft !== undefined
      }
    >
      <Collapsible.Trigger className="meridian-settings-projects__line meridian-settings-projects__trigger meridian-disclosure-trigger">
        {summary}
      </Collapsible.Trigger>
      <Collapsible.Panel hiddenUntilFound>
        <div
          inert={!isCurrent}
          className="meridian-settings-page__block meridian-settings-projects__details"
        >
          {setupKey !== undefined && (
            <WorktreeSetup
              key={setupKey}
              isCurrent={props.isCurrent}
              bridge={bridge}
              project={project}
              controls={row.controls}
            />
          )}
          {settings === undefined ? null : (
            <Overrides
              key={repoMountId}
              {...props}
              settings={settings}
              controls={row.controls}
              environment={environment}
              branch={branch}
            />
          )}
          <div className="meridian-settings-projects__line">
            <Rename
              control={row.controls.rename}
              name={name}
              label="Project name"
              canSubmit={(draft) => draft.trim() !== ""}
              rename={(name) => callDaemon(bridge, "project.rename", { projectId, name })}
            />
            {!bridge.native.openInEditor ||
            repoMountId === null ||
            settings === undefined ||
            editorId === undefined ? null : (
              <OpenInEditor
                control={row.controls.editor}
                key={repoMountId}
                bridge={bridge}
                repoMountId={repoMountId}
                folder={folder}
                editorId={editorId}
                beginOpen={props.beginOpen}
                onEditorChanged={onEditorChanged}
              />
            )}
            {archiveAction}
            <ProjectRemoval
              bridge={bridge}
              project={project}
              sessionDirectory={sessionDirectory}
              control={row.controls.remove}
              label={row.controls.remove.label}
            />
          </div>
        </div>
      </Collapsible.Panel>
    </Collapsible.Root>
  );
}

interface ProjectRowProps {
  readonly isCurrent: () => boolean;
  readonly bridge: PlatformBridge;
  readonly project: ProjectListEntry;
  readonly projects: readonly ProjectListEntry[];
  readonly sessionDirectory: SessionDirectoryState;
  readonly settings: MachineSettings | undefined;
  readonly editorId: string | null | undefined;
  readonly beginOpen: () => AbortSignal;
  readonly onEditorChanged: () => void;
}

function Overrides(
  props: ProjectRowProps & {
    readonly settings: MachineSettings;
    readonly controls: ActiveProjectControls;
    readonly environment: ReturnType<typeof useRowEdit>;
    readonly branch: ReturnType<typeof useRowEdit>;
  },
): ReactNode {
  const { project, bridge, settings, projects, environment, branch } = props;
  const { projectId, branchPattern } = project;
  const id = useId();
  return (
    <>
      <EnvironmentRows
        control={props.controls.environment}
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
          code={environment.refusal.code}
          detail={environment.refusal.detail}
          attempt={environment.refusal}
          onTryAgain={environment.retry}
        />
      )}
      <div
        className="meridian-settings-projects__line"
        {...settingsControlAnchor(props.controls.branch)}
      >
        <label htmlFor={id}>{props.controls.branch.label}</label>
        <PatternField
          id={id}
          pattern={branchPattern ?? ""}
          edit={branch}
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
          code={branch.refusal.code}
          detail={branchRefusalDetail(branch.refusal, projects)}
          attempt={branch.refusal}
          onTryAgain={branch.retry}
        />
      )}
    </>
  );
}

function editorName(id: string | null): string {
  return (id === null ? undefined : findEditor(id)?.label) ?? "System default";
}

const ABANDONED_OPEN = { status: "refused", refusal: abandonedReadRefusal() } as const;

interface OpenInEditorProps extends Pick<
  ProjectRowProps,
  "bridge" | "beginOpen" | "onEditorChanged"
> {
  readonly repoMountId: RepoMountId;
  readonly control: SettingsControl;
  readonly folder: string;
  readonly editorId: string | null;
}

function OpenInEditor(props: OpenInEditorProps): ReactNode {
  const { bridge, repoMountId, folder, editorId, onEditorChanged } = props;
  const rowOpen = useReadScope(bridge, repoMountId);
  const { submit, pending, refusal } = useRowEdit();
  const [receipt, setReceipt] = useState<{ words: string; press: number }>();
  const showReceipt = useUntilNextAct(receipt?.press.toString());
  const open = async (): Promise<DaemonReply<string>> => {
    // A different project press or the row leaving ends the lookup before the native handoff.
    const signal = AbortSignal.any([props.beginOpen(), rowOpen.openRound().signal]);
    const reply = await callDaemon(bridge, "repoMount.read", { repoMountId }, { signal });
    if (isReadAbandoned(signal)) return ABANDONED_OPEN;
    if (reply.status === "refused") return reply;
    const { canonicalRoot, place } = reply.value;
    const ref = reply.fileRefs?.[canonicalRoot];
    if (ref === undefined || !bridge.native.openInEditor) {
      return {
        status: "refused",
        refusal: refuse(
          "project-editor",
          "no-folder",
          "Couldn't open the project folder. Its path is unavailable.",
        ),
      };
    }
    let opened: string | null;
    try {
      opened = await bridge.native.openInEditor(ref);
    } catch {
      if (isReadAbandoned(signal)) return ABANDONED_OPEN;
      return {
        status: "refused",
        refusal: refuse(
          "project-editor",
          "open-failed",
          "Couldn't open the project folder. Check your editor in General.",
        ),
      };
    }
    if (isReadAbandoned(signal)) return ABANDONED_OPEN;
    if (opened !== editorId) onEditorChanged();
    const path = formatWireString(placedPath(canonicalRoot, place));
    return { status: "served", value: `${path} was handed to ${editorName(opened)}.` };
  };
  return (
    <>
      <HoverLabel
        text={`Opens ${formatWireString(folder)} in ${editorName(editorId)}`}
        textRole="description"
      >
        <button
          {...settingsControlAnchor(props.control)}
          type="button"
          className="meridian-clickable-word"
          disabled={pending}
          onClick={() => {
            submit(open, (words) => {
              setReceipt((last) => ({ words, press: (last?.press ?? 0) + 1 }));
            });
          }}
        >
          {props.control.label}
        </button>
      </HoverLabel>
      {receipt === undefined || !showReceipt ? null : (
        <AnnouncedLine element="span" words={receipt.words} politeness="polite" />
      )}
      {refusal === undefined || refusal.code === ABANDONED_OPEN.refusal.code ? null : (
        <InlineRefusal code={refusal.code} detail={refusal.detail} attempt={refusal} />
      )}
    </>
  );
}
