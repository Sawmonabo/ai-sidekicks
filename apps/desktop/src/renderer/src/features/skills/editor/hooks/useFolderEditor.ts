import type { LeaveDecision } from "#renderer/routing/leave-guard.js";
import { useLayoutEffect, useMemo, useRef, useState } from "react";
import type {
  SkillListEntry,
  SkillProviderAvailability,
  SkillProviderStatus,
} from "@ai-sidekicks/contracts/skill";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { SKILL_ENTRY_PATH } from "#renderer/lib/skill-entry.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { matchesApplicationKey } from "#renderer/registries/keybindings/chord.js";
import { skillRoute } from "#renderer/routing/readers.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  useDraftProviderFailure,
  useProviderSections,
} from "#renderer/store/providers/hooks/useProviderSections.js";
import { useDestinationKeys } from "#renderer/store/window/hooks/useDestinationKeys.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { folderLabel } from "../../folder.js";
import { saveFolder } from "../../services/save.js";
import { changedFields, openFolder, type FolderDraft, type FileQuestion } from "../draft.js";
import { useNamePreview } from "./useNamePreview.js";

/** The two folder routes. A file move in a saved folder leaves the editor mounted. */
export type FolderRoute = Extract<AppRoute, { kind: "skills"; folder: "existing" | "new" }>;

/** Keep unsaved edits across file moves and feed changes. A clean editor follows the live list. */
export function useFolderEditor(
  route: FolderRoute,
  listed: SkillListEntry | undefined,
  frameStore: WindowStore,
  onSaved: (skill: SkillListEntry) => void,
  hasServiceAnswered: boolean,
): FolderEditor {
  const bridge = usePlatformBridge();
  const sections = useProviderSections();
  const providerFailure = useDraftProviderFailure();
  const [held, setHeld] = useState<FolderDraft>();
  const [newPath, setNewPath] = useState(SKILL_ENTRY_PATH);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  const [isSaving, setSaving] = useState(false);
  const [leave, setLeave] = useState<(decision: LeaveDecision) => void>();
  const [hasTried, setTried] = useState(false);
  const createKey = useRef<string | undefined>(undefined);
  const savedId = useRef<string | undefined>(undefined);
  const draft = useMemo(() => held ?? openFolder(listed), [held, listed]);
  const { base } = draft;
  const { value: question, publish: askFile } = useSubjectScopedState<FileQuestion | undefined>(
    frameStore,
    base?.folderRevision,
    () => undefined,
  );
  const skill = listed ?? base;
  const initial = useMemo(
    () =>
      skill?.availability ??
      sections.map(({ provider }) => ({ provider, available: true, explicit: false })),
    [skill, sections],
  );
  const availability = initial.map((choice) => {
    const edit = draft.availabilityChanges.find((item) => item.provider === choice.provider);
    return edit === undefined ? choice : { ...edit, explicit: true };
  });
  const preview = useNamePreview(draft, skill, hasServiceAnswered);
  const changes = useMemo(() => changedFields(draft), [draft]);
  const isDirty = changes.length > 0;
  const isReadOnly = base?.origin === "plugin";
  const isStale =
    failure?.reason === "folderChanged" ||
    (base !== undefined && listed !== undefined && base.folderRevision !== listed.folderRevision);
  const nameMissing = draft.name.trim() === "" && (base === undefined || base.origin === "ours");
  const descriptionMissing = base === undefined && draft.description.trim() === "";
  const nameRefused =
    failure?.code === "skill.nameTaken" ||
    failure?.code === "skill.nameTooLong" ||
    failure?.reason === "emptyName";
  const nameError =
    preview.error ??
    (nameRefused ? failure?.detail : hasTried && nameMissing ? "Enter a name." : undefined);
  const openPath = route.folder === "new" ? newPath : (route.filePath ?? SKILL_ENTRY_PATH);
  const skillId = route.folder === "existing" ? route.skillId : undefined;
  const status = useLatestRef({ isSaving, isDirty, draft });
  useLayoutEffect(
    () =>
      frameStore.leaveGuard.register({
        inline: true,
        edit: () => status.current.draft,
        isStayingOn: (next) => {
          if (
            next.kind === "skills" &&
            next.folder === "existing" &&
            next.skillId === savedId.current
          )
            return true;
          if (status.current.isSaving) return false;
          if (!status.current.isDirty) return true;
          if (next.kind !== "skills") return false;
          return next.folder === "new"
            ? skillId === undefined
            : next.folder === "existing" && next.skillId === skillId;
        },
        ask: () => {
          if (status.current.isSaving) return false;
          askFile(undefined);
          return new Promise<LeaveDecision>((resolve) => setLeave(() => resolve));
        },
      }),
    [askFile, frameStore, skillId, status],
  );

  function answer(decision: LeaveDecision): void {
    leave?.(decision);
    setLeave(undefined);
  }

  function change(next: FolderDraft): void {
    createKey.current = undefined;
    setHeld(changedFields(next).length > 0 ? next : undefined);
    setFailure(undefined);
  }

  function setAvailability(choice: SkillProviderAvailability): void {
    const edits = draft.availabilityChanges.filter((edit) => edit.provider !== choice.provider);
    const current = initial.find((item) => item.provider === choice.provider);
    if (choice.available !== current?.available) edits.push(choice);
    change({ ...draft, availabilityChanges: edits });
  }

  function open(path: string, replace = false): void {
    if (route.folder === "new") {
      setNewPath(path);
      return;
    }
    const next = skillRoute(route.skillId, path);
    if (replace) frameStore.replaceRoute(next);
    else frameStore.navigate(next);
  }

  function goBack(): void {
    frameStore.navigate({ kind: "skills" });
  }

  async function save(): Promise<void> {
    if (
      !hasServiceAnswered ||
      providerFailure ||
      isSaving ||
      isReadOnly ||
      preview.isReading ||
      isStale ||
      (route.folder === "existing" && !listed)
    )
      return;
    setTried(true);
    if (nameMissing || descriptionMissing || preview.error !== undefined || !isDirty) {
      answer(false);
      return;
    }
    setSaving(true);
    setFailure(undefined);
    // The same draft retries with the same key, even after losing the first reply.
    const reply = await saveFolder(bridge, draft, () => {
      createKey.current ??= crypto.randomUUID();
      return createKey.current;
    });
    setSaving(false);
    if (reply.status === "refused") {
      answer(false);
      setFailure(reply.refusal);
      return;
    }
    const saved = reply.value.skill;
    onSaved(saved);
    frameStore.showToast({
      title: `Saved ${quantity(saved.files.length, "file")} · ${saved.name}`,
      detail: folderLabel(saved),
      ink: "settled",
      leaving: { kind: "fade" },
    });
    setHeld(undefined);
    setTried(false);
    createKey.current = undefined;
    if (base === undefined) {
      savedId.current = saved.skillId;
      const promote = (): void => frameStore.replaceRoute(skillRoute(saved.skillId, openPath));
      if (leave) answer(promote);
      else promote();
    } else if (leave) answer(true);
  }

  useDestinationKeys(frameStore, (event) => {
    if (event.shiftKey) return;
    if (matchesApplicationKey(event, "s")) {
      event.preventDefault();
      if (question === undefined) void save();
    } else if (event.key === "Escape" && !event.ctrlKey && !event.metaKey) {
      event.preventDefault();
      if (isSaving) return;
      if (leave !== undefined) answer(false);
      else if (question !== undefined) askFile(undefined);
      else goBack();
    }
  });

  return {
    draft,
    skill,
    changes,
    isDirty,
    isReadOnly,
    isSaving,
    isStale,
    preview,
    providerFailure,
    availability,
    setAvailability,
    nameError,
    descriptionError: hasTried && descriptionMissing ? "Enter a description." : undefined,
    failure: nameRefused ? undefined : failure,
    question,
    askFile,
    openPath,
    open,
    change,
    goBack,
    isLeaving: leave !== undefined,
    answer,
    save: () => {
      void save();
    },
  };
}

interface FolderEditor {
  readonly draft: FolderDraft;
  readonly skill: SkillListEntry | undefined;
  readonly changes: readonly string[];
  readonly isDirty: boolean;
  readonly isReadOnly: boolean;
  readonly isSaving: boolean;
  readonly isStale: boolean;
  readonly providerFailure: ReturnType<typeof useDraftProviderFailure>;
  readonly preview: ReturnType<typeof useNamePreview>;
  readonly availability: readonly SkillProviderStatus[];
  readonly setAvailability: (choice: SkillProviderAvailability) => void;
  readonly nameError: string | undefined;
  readonly descriptionError: string | undefined;
  readonly failure: ExtendedRefusal | undefined;
  readonly question: FileQuestion | undefined;
  readonly askFile: (question: FileQuestion | undefined) => void;
  readonly openPath: string;
  readonly open: (path: string, replace?: boolean) => void;
  readonly change: (next: FolderDraft) => void;
  readonly goBack: () => void;
  readonly isLeaving: boolean;
  readonly answer: (decision: boolean) => void;
  readonly save: () => void;
}
