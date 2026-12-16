import type { SkillListEntry } from "@ai-sidekicks/contracts/skill";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { LeaveQuestion } from "#renderer/components/LeaveQuestion/LeaveQuestion.js";
import { SKILL_ENTRY_PATH } from "#renderer/lib/skill-entry.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { SkillListReading } from "#renderer/store/skills/hooks/useSkillListState.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { CallForms } from "../components/CallForms.js";
import { SkillAvailability } from "../components/SkillAvailability.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { SkillIcon } from "../components/SkillIcon.js";
import { folderLabel } from "../folder.js";
import { editFile } from "./draft.js";
import { FileBody } from "./FileBody.js";
import { FilesPanel } from "./FilesPanel.js";
import { ProjectScope } from "#renderer/registries/screens/ProjectScope.js";
import { type FolderRoute, useFolderEditor } from "./hooks/useFolderEditor.js";

/** One mounted editor per folder. A missing feed never drops text that has been edited. */
export function SkillEditor({
  route,
  frameStore,
  reading,
  saved,
  onSaved,
}: {
  readonly saved: SkillListEntry | undefined;
  readonly onSaved: (skill: SkillListEntry) => void;
  readonly route: FolderRoute;
  readonly frameStore: WindowStore;
  readonly reading: SkillListReading;
}): React.JSX.Element {
  const clock = useClock();
  const scrollbar = useDrawOverlayScrollbar<HTMLDivElement>();
  const sections = useProviderSections();
  const state = reading.state;
  const listed =
    route.folder === "existing" && state.status === "served"
      ? saved?.skillId === route.skillId
        ? saved
        : state.skills.find((entry) => entry.skillId === route.skillId && !entry.orphaned)
      : undefined;
  const editor = useFolderEditor(route, listed, frameStore, onSaved);
  const { draft, change, open, openPath, skill, preview, question, askFile, isReadOnly, changes } =
    editor;
  const file = draft.files.find((entry) => entry.path === openPath);
  const unavailable = route.folder === "existing" && listed === undefined;
  const path = preview.result ?? skill;
  const refusedPath = editor.failure?.skillPath;
  const refusedFile =
    refusedPath === undefined
      ? undefined
      : draft.files.find(
          (entry) => entry.path === refusedPath || entry.originalPath === refusedPath,
        );
  const saveHeld =
    editor.isSaving ||
    preview.isReading ||
    editor.isStale ||
    unavailable ||
    question !== undefined ||
    (skill !== undefined && !editor.isDirty);
  const pathVerb =
    skill === undefined
      ? "Written to"
      : skill.origin === "provider"
        ? "Edited in place at"
        : isReadOnly
          ? "Installed at"
          : "Saved to";
  return (
    <>
      <header className="meridian-skills-header" inert={editor.isLeaving}>
        <button
          type="button"
          disabled={editor.isSaving}
          className="meridian-link-button"
          onClick={editor.goBack}
        >
          All skills
        </button>
        <h1>{draft.name || (route.folder === "new" ? "New skill" : "Skills")}</h1>
        {editor.isDirty && (
          <span className="meridian-skills-note">
            {formatCount(changes.length)} unsaved {changes.length === 1 ? "change" : "changes"}
          </span>
        )}
        {!isReadOnly && (!unavailable || editor.isDirty) && (
          <>
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={editor.isSaving}
              onClick={editor.goBack}
            >
              Cancel
            </button>
            <button
              type="button"
              className="meridian-action-button meridian-action-button--compact meridian-skills-primary"
              disabled={saveHeld}
              onClick={editor.save}
            >
              {editor.isSaving ? "Saving…" : "Save"}
            </button>
          </>
        )}
      </header>
      {editor.isLeaving && (
        <LeaveQuestion
          changes={changes}
          onAnswer={editor.answer}
          held={saveHeld}
          busy={editor.isSaving}
          onSave={editor.save}
        />
      )}
      <div
        ref={scrollbar}
        className="meridian-skills-scroll"
        inert={editor.isLeaving || editor.isSaving}
      >
        {unavailable &&
          (state.status === "reading" ? (
            <LoadingNotice clock={clock} title="Loading…" />
          ) : state.status === "failed" ? (
            <CatalogFailure
              words={refusedActWords("load skills", state.refusal)}
              retry={state.retryStanding === "spent" ? reading.readAgain : undefined}
            />
          ) : (
            <CatalogFailure words="This skill folder is no longer available." />
          ))}
        {editor.isStale && !editor.isSaving && (
          <CatalogFailure words="The folder changed on disk. Copy any edits to keep, then reopen it to see the changes." />
        )}
        {editor.failure && !refusedFile && <CatalogFailure words={editor.failure.detail} />}
        {(!unavailable || editor.isDirty) && (
          <div className="meridian-skills-editor">
            {isReadOnly && (
              <p>
                Installed by a plugin. Update or remove it in{" "}
                <button
                  type="button"
                  className="meridian-link-button"
                  onClick={() => frameStore.navigate({ kind: "sidekicks-plugins" })}
                >
                  Browse plugins
                </button>
                .
              </p>
            )}
            <div className="meridian-skills-fields">
              <div className="meridian-skills-stack">
                {skill !== undefined && skill.origin !== "ours" ? (
                  <>
                    <strong>Name</strong>
                    <code>{draft.name}</code>
                  </>
                ) : (
                  <label className="meridian-form__field">
                    Name
                    <input
                      className="meridian-form__input meridian-form__input--wire"
                      type="text"
                      value={draft.name}
                      aria-invalid={!!editor.nameError}
                      onChange={(event) => change({ ...draft, name: event.currentTarget.value })}
                    />
                  </label>
                )}
                {editor.nameError && (
                  <CatalogFailure
                    words={editor.nameError}
                    {...(preview.retry === undefined ? {} : { retry: preview.retry })}
                  />
                )}
                {preview.result?.collision && (
                  <div className="meridian-skills-warning">
                    This name also belongs to <code>{folderLabel(preview.result.collision)}</code>.
                    Both folders will be available. This folder{" "}
                    <CallForms forms={preview.result.callForms} /> Other folder{" "}
                    <CallForms forms={preview.result.collision.callForms} />
                  </div>
                )}
              </div>
              <div className="meridian-skills-stack">
                {isReadOnly ? (
                  <>
                    <strong>Description</strong>
                    <span>{draft.description}</span>
                  </>
                ) : (
                  <label className="meridian-form__field">
                    Description
                    <TextBox
                      className="meridian-form__input"
                      rows={2}
                      value={draft.description}
                      placeholder="When should a sidekick use this skill?"
                      aria-invalid={!!editor.descriptionError}
                      onChange={(event) =>
                        change({ ...draft, description: event.currentTarget.value })
                      }
                    />
                  </label>
                )}
                {editor.descriptionError && <CatalogFailure words={editor.descriptionError} />}
              </div>
            </div>
            <span className="meridian-skills-note">
              Name and description come from the front matter in SKILL.md. Sidekicks keeps the icon
              in its own record.
            </span>
            <div className="meridian-skills-inline">
              <strong>Icon</strong>
              {isReadOnly ? (
                <SkillIcon icon={draft.icon} />
              ) : (
                <SkillIcon icon={draft.icon} onPick={(icon) => change({ ...draft, icon })} />
              )}
            </div>
            {skill === undefined && (
              <ProjectScope
                label="Where"
                description="Global skills stay on this computer. Project skills travel with the repository."
                projectId={draft.projectId}
                frameStore={frameStore}
                onPick={(projectId) => change({ ...draft, projectId })}
              />
            )}
            <span className="meridian-skills-note">
              {pathVerb}{" "}
              {preview.isReading ? (
                <LoadingNotice title="Loading…" clock={clock} placement="inline" />
              ) : path !== undefined ? (
                <code>{folderLabel(path)}</code>
              ) : (
                <code>{draft.projectId === undefined ? "~" : "Project"}/.ai-sidekicks/skills/</code>
              )}
            </span>
            <div className="meridian-skills-columns">
              <FilesPanel
                draft={draft}
                refusal={
                  refusedFile && editor.failure
                    ? { path: refusedFile.path, reason: editor.failure.detail }
                    : undefined
                }
                question={question}
                openPath={openPath}
                onAsk={askFile}
                onOpen={open}
                onChange={(next, path) => {
                  change(next);
                  askFile(undefined);
                  open(path, true);
                }}
              />
              {file === undefined ? (
                <div>
                  This file is no longer in the folder.{" "}
                  <button
                    type="button"
                    className="meridian-link-button"
                    onClick={() => open(SKILL_ENTRY_PATH, true)}
                  >
                    Open SKILL.md
                  </button>
                </div>
              ) : (
                <FileBody
                  key={structuralKey([
                    draft.base?.folderRevision ?? "",
                    file.originalPath ?? file.path,
                  ])}
                  skillId={draft.base?.skillId}
                  file={file}
                  isReadOnly={isReadOnly}
                  onEdit={(initial, text) => change(editFile(draft, file, initial, text))}
                />
              )}
            </div>
            {skill !== undefined ? (
              <SkillAvailability
                skill={skill}
                forms={preview.result?.callForms ?? skill.callForms}
              />
            ) : (
              <div className="meridian-skills-stack">
                <span>Available on: {sections.map((section) => section.name).join(" · ")}</span>
                {preview.result && <CallForms forms={preview.result.callForms} />}
              </div>
            )}
            {!isReadOnly && (
              <span className="meridian-skills-note">
                {skill?.origin === "provider"
                  ? "Sidekicks keeps only the icon and where this skill is available in its own record."
                  : "Sidekicks saves the folder in its own tree and includes it in each provider’s pack at launch. Nothing is copied into the provider’s tree."}
              </span>
            )}
          </div>
        )}
      </div>
    </>
  );
}
