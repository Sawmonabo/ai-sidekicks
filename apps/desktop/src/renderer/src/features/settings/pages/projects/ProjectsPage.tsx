import { projectLists } from "#renderer/store/projects/list.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import "./ProjectsPage.css";

import { useState, type ReactNode } from "react";

import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { MachineSettingRow } from "../../components/MachineSettingRow.js";
import { ProjectListStatus } from "../../components/ProjectListStatus.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { useEditorList } from "../../hooks/useEditorList.js";
import { useSettingsFileLoadingDelay } from "../../hooks/useSettingsFileLoadingDelay.js";
import { useSettingsProjects } from "../../hooks/useSettingsProjects.js";
import type { SettingsPageContext } from "../../types.js";
import { BranchNames, branchRefusalDetail } from "./BranchNames.js";
import { CloneFolder, FolderFailure } from "./CloneFolder.js";
import { PROJECT_CONTROLS, settingsProjectRows } from "./controls.js";
import { EnvironmentRows } from "./EnvironmentRows.js";
import { ProjectRow } from "./ProjectRow.js";

/** Projects, loaded when opened. A setup card can land directly in its project's fold. */
function ProjectsPage({ bridge }: SettingsPageContext): ReactNode {
  const clock = useClock();
  const preferences = useMachineSettings(bridge);
  const { settings } = preferences;
  const { projects, sessionDirectory } = useSettingsProjects(bridge);
  const { entries, active, archived } = settingsProjectRows(projects.state);
  // A fresh bridge can already have a list with the same project ids. Its
  // controls must not inherit drafts or pending edits from the previous one.
  const [visit, setVisit] = useState({ bridge, revision: 0 });
  if (visit.bridge !== bridge) setVisit({ bridge, revision: visit.revision + 1 });
  const isCurrent = (): boolean =>
    projects.state.status === "served" &&
    projects.state.isCurrent?.() !== false &&
    projectLists.stateOf(projectListFeedFor(bridge)) === projects.state;
  const { state: editors, readAgain } = useEditorList(bridge, clock);
  const projectOpen = useReadScope(bridge, "project-open");
  const editorId =
    editors.kind === "loaded"
      ? (editors.value.find((entry) => entry.id === settings.editorId && entry.installed)?.id ??
        null)
      : settings.editorId === null
        ? null
        : undefined;
  const machine = {
    preferences,
    isPastLoadingDelay: useSettingsFileLoadingDelay(preferences.snapshot, clock),
  };
  const row = {
    bridge,
    isCurrent,
    sessionDirectory,
    projects: entries,
    settings: preferences.snapshot.reading?.settings,
    editorId,
    beginOpen: () => projectOpen.openRound().signal,
    onEditorChanged: () => {
      preferences.readAgain();
      readAgain();
    },
  };
  const { clone, environment, branch, projects: list } = PROJECT_CONTROLS;
  return (
    <div className="meridian-settings-page">
      <MachineSettingRow
        {...machine}
        member="cloneFolder"
        control={clone}
        descriptionLines={[clone.hint]}
        renderWriteRefusal={(failure) => <FolderFailure failure={failure} />}
        renderControlRow={() => (
          <CloneFolder bridge={bridge} preferences={preferences} projectCount={entries.length} />
        )}
      />
      <section className="meridian-settings-page__block">
        <h3 className="meridian-settings-page__section-head">{environment.heading}</h3>
        <MachineSettingRow
          {...machine}
          member="environmentRows"
          control={environment}
          descriptionLines={[environment.hint]}
          renderControlRow={() => (
            <EnvironmentRows
              control={environment}
              rows={settings.environmentRows}
              pending={preferences.isPending("environmentRows")}
              onChange={(rows) => preferences.choose("environmentRows", rows)}
            />
          )}
        />
        <MachineSettingRow
          {...machine}
          member="branchNamePattern"
          control={branch}
          descriptionLines={[branch.hint]}
          renderWriteRefusal={(refusal) => (
            <InlineRefusal
              code={refusal.code}
              detail={branchRefusalDetail(refusal, entries)}
              attempt={refusal}
              onTryAgain={() => preferences.retry("branchNamePattern")}
            />
          )}
          renderControlRow={() => (
            <BranchNames
              bridge={bridge}
              pattern={settings.branchNamePattern}
              sessionCount={
                sessionDirectory.status === "served" ? sessionDirectory.sessions.length : 0
              }
              pending={preferences.isPending("branchNamePattern")}
              onChange={(pattern) => preferences.choose("branchNamePattern", pattern)}
            />
          )}
        />
      </section>
      <section className="meridian-settings-page__block">
        <h3
          className="meridian-settings-page__section-head"
          tabIndex={-1}
          {...settingsControlAnchor(list)}
        >
          {list.label}
        </h3>
        <ProjectListStatus projects={projects} clock={clock} />
        {editors.kind === "failed" && settings.editorId !== null ? (
          <InlineRefusal
            isQuiet
            code={editors.refusal.code}
            detail="Couldn't load editors"
            onTryAgain={editors.retryStanding === "spent" ? readAgain : undefined}
          />
        ) : null}
        {projects.state.status === "served" && entries.length === 0 ? (
          <p className="meridian-settings-page__aside">
            No project attached · attach one in the sessions list
          </p>
        ) : null}
        {active.map((project) => (
          <ProjectRow {...row} key={`${visit.revision}/${project.projectId}`} project={project} />
        ))}
      </section>
      {archived.length === 0 ? null : (
        <section className="meridian-settings-page__block">
          <h3 className="meridian-settings-page__section-head">Archived</h3>
          {archived.map((project) => (
            <ProjectRow {...row} key={`${visit.revision}/${project.projectId}`} project={project} />
          ))}
        </section>
      )}
    </div>
  );
}

/** The lazy settings registry's entry point. */
export { ProjectsPage as Body };
