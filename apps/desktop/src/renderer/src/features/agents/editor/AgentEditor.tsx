import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { LeaveDecision } from "#renderer/routing/leave-guard.js";
import { useDraftProviderFailure } from "#renderer/store/providers/hooks/useProviderSections.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useLayoutEffect, useMemo, useRef, useState } from "react";
import { foldName } from "@ai-sidekicks/contracts/name-fold";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { CatalogHeader } from "#renderer/components/CatalogHeader/CatalogHeader.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { LeaveQuestion } from "#renderer/components/LeaveQuestion/LeaveQuestion.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { matchesApplicationKey } from "#renderer/registries/keybindings/chord.js";
import { ProjectVisibility } from "#renderer/registries/screens/ProjectVisibility.js";
import { useDestinationKeys } from "#renderer/store/window/hooks/useDestinationKeys.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { saveDefinition } from "#renderer/services/daemon/definitions.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { AgentDefinitionReading } from "#renderer/store/agents/hooks/useAgentDefinitions.js";
import { catalogOrigin } from "#renderer/store/catalog-origin.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { definitionChanged, definitionSelection } from "../definitions/selection.js";
import { DeleteQuestion } from "../components/DeleteQuestion.js";
import { nativeProviderOf } from "#renderer/lib/provider-binding/driver-catalog.js";
import { definitionPath } from "../library/view.js";
import { DefinitionFields } from "./components/DefinitionFields.js";
import { ProviderBindings } from "./components/ProviderBindings.js";
import { TryIt } from "./components/TryIt.js";
import {
  definitionNames,
  definitionWrite,
  editedFields,
  openDefinition,
  type DefinitionDraft,
} from "./draft.js";
import { useBindingCatalog } from "#renderer/services/provider-models/hooks/useBindingCatalog.js";
import "./AgentEditor.css";

/** Follow the live list until the first edit. Hold dirty text through a refresh or lost feed. */
export function AgentEditor(props: EditorProps): React.JSX.Element {
  const { frameStore, reading, definitionId, source } = props;
  const { hasServiceAnswered } = props.context;
  const { state } = reading;
  const folded = useWindowStore(frameStore, (state) => state.isFrameFolded);
  const bridge = usePlatformBridge();
  const clock = useClock();
  const scrollbar = useDrawOverlayScrollbar<HTMLDivElement>();
  const providerFailure = useDraftProviderFailure();
  const providers = useBindingCatalog(hasServiceAnswered);
  const onlyProvider =
    providers.sections.length === 1 ? providers.sections[0]?.provider : undefined;
  const entries = state.status === "served" ? state.definitions : undefined;
  const current =
    entries && props.committed?.definitionId === definitionId
      ? props.committed
      : entries?.find((entry) => entry.definitionId === definitionId);
  const listed = current?.orphaned === true ? undefined : current;
  const [edit, setEdit] = useState<Edit | undefined>(() =>
    source?.copyName === undefined
      ? undefined
      : {
          saved: undefined,
          base: openDefinition(undefined, onlyProvider),
          draft: { ...openDefinition(source, undefined), name: source.copyName },
        },
  );
  const saved = edit?.saved ?? listed;
  const unavailable = definitionId !== undefined && listed === undefined;
  const stale = saved !== undefined && listed !== undefined && definitionChanged(saved, listed);
  const base = useMemo(
    () => edit?.base ?? openDefinition(listed, onlyProvider),
    [edit, listed, onlyProvider],
  );
  const draft = edit?.draft ?? base;
  const changes = useMemo(() => editedFields(base, draft), [base, draft]);
  const readOnly = saved?.origin === "plugin";
  const [failure, setFailure] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [deleteEntry, setDeleteEntry] = useState<AgentDefinitionListEntry>();
  const deleting = deleteEntry !== undefined;
  const [leave, setLeave] = useState<(allowed: LeaveDecision) => void>();
  const leaving = leave !== undefined;
  const dirty = changes.length !== 0;
  const canSave =
    hasServiceAnswered &&
    !providerFailure &&
    !busy &&
    !unavailable &&
    !readOnly &&
    !stale &&
    dirty &&
    !deleting;
  const status = useLatestRef({ busy, dirty, draft });
  const committed = useRef(false);
  const interrupt = useRef<(() => void) | undefined>(undefined);
  const names = useMemo(
    () => (readOnly || !entries ? undefined : definitionNames(entries, draft.projectId, saved)),
    [readOnly, entries, draft.projectId, saved],
  );
  const conflict = names?.has(foldName(draft.name));
  useLayoutEffect(
    () =>
      frameStore.leaveGuard.register({
        inline: true,
        edit: () => status.current.draft,
        isStayingOn: (next) =>
          committed.current ||
          (!status.current.busy &&
            (!status.current.dirty ||
              (next.kind === "sidekicks" &&
                (next.definition === "new"
                  ? definitionId === undefined
                  : next.definition === "saved" && next.definitionId === definitionId)))),
        ask: () => {
          if (status.current.busy) return false;
          setDeleteEntry(undefined);
          return new Promise<LeaveDecision>((resolve) => setLeave(() => resolve));
        },
      }),
    [frameStore, status, definitionId],
  );

  function answer(decision: boolean): void {
    if (decision) props.onReturn(definitionId ?? source?.definitionId, false);
    leave?.(decision);
    setLeave(undefined);
  }
  function back(): void {
    if (!dirty) props.onReturn(definitionId ?? source?.definitionId, false);
    frameStore.navigate({ kind: "sidekicks" });
  }
  function change(patch: Partial<DefinitionDraft>): void {
    committed.current = false;
    const next = { ...draft, ...patch };
    setEdit(editedFields(base, next).length === 0 ? undefined : { saved, base, draft: next });
    setFailure(undefined);
  }
  function finish(id?: string): void {
    committed.current = true;
    props.onReturn(id, id !== undefined);
    if (leaving) {
      setLeave(undefined);
      leave(
        id !== undefined && definitionId === undefined
          ? () =>
              frameStore.replaceRoute({ kind: "sidekicks", definition: "saved", definitionId: id })
          : true,
      );
    } else frameStore.navigate({ kind: "sidekicks" });
  }
  async function save(): Promise<void> {
    if (!canSave) return;
    const request = definitionWrite(base, draft, saved, source);
    if ("error" in request) {
      answer(false);
      setFailure(request.error);
      return;
    }
    setBusy(true);
    setFailure(undefined);
    const result = await saveDefinition(bridge, request);
    setBusy(false);
    if (result.status === "committedWithoutDetails") {
      answer(false);
      setFailure("Couldn't load the saved Sidekick · Check the library before saving again");
      return;
    }
    if (result.status === "refused") {
      answer(false);
      setFailure(refusedActWords("save " + draft.name, result.refusal));
      return;
    }
    const entry = result.value.definition;
    props.onSaved(entry);
    setEdit(undefined);
    frameStore.showToast({
      title: `Saved ${entry.name}`,
      ink: "settled",
      leaving: { kind: "fade" },
    });
    finish(entry.definitionId);
  }
  useDestinationKeys(frameStore, (event) => {
    if (event.shiftKey) return;
    if (matchesApplicationKey(event, "s")) {
      event.preventDefault();
      void save();
    }
    if (event.key !== "Escape" || event.ctrlKey || event.metaKey) return;
    event.preventDefault();
    if (busy) return;
    if (interrupt.current !== undefined) interrupt.current();
    else if (leaving) answer(false);
    else if (deleting) setDeleteEntry(undefined);
    else back();
  });
  return (
    <>
      <CatalogHeader
        foldedBack={folded ? { label: "Sidekicks", onBack: back } : undefined}
        title={draft.name || (definitionId === undefined ? "New sidekick" : "Sidekicks")}
        inert={leaving || deleting}
        detail={
          saved !== undefined && (
            <span className="meridian-agent-chip">{catalogOrigin(saved, providers.sections)}</span>
          )
        }
        editor={{
          backLabel: "All sidekicks",
          onBack: back,
          changes: changes.length,
          isSaving: busy && !deleting,
          canSave,
          onSave: readOnly || (unavailable && !dirty) ? undefined : () => void save(),
        }}
      >
        {!readOnly && saved !== undefined && !unavailable && (
          <button
            type="button"
            className="meridian-action-button meridian-action-button--compact meridian-action-button--raised meridian-action-button--destructive"
            disabled={!hasServiceAnswered || busy || stale || deleting}
            onClick={() => setDeleteEntry(saved)}
          >
            Delete
          </button>
        )}
      </CatalogHeader>
      {leaving && (
        <LeaveQuestion
          hasServiceAnswered={hasServiceAnswered}
          held={!canSave}
          busy={busy}
          changes={changes}
          onAnswer={answer}
          onSave={() => {
            void save();
          }}
        >
          {providerFailure && <InlineRefusal isQuiet {...providerFailure} />}
        </LeaveQuestion>
      )}
      {hasServiceAnswered && deleting && (
        <DeleteQuestion
          entry={deleteEntry}
          current={current}
          onCancel={() => setDeleteEntry(undefined)}
          onDeleted={() => finish()}
          busy={busy}
          onBusy={setBusy}
        />
      )}
      {!leaving && providerFailure && <InlineRefusal isQuiet {...providerFailure} />}
      {failure !== undefined && <CatalogFailure words={failure} />}
      {state.status === "failed" && (
        <CatalogFailure
          words={refusedActWords("load sidekicks", state.refusal)}
          retry={state.retryStanding === "spent" ? reading.readAgain : undefined}
        />
      )}
      {unavailable && state.status === "served" && (
        <CatalogFailure words="This sidekick is no longer in the library" />
      )}
      {unavailable && state.status === "reading" && (
        <LoadingNotice clock={clock} title="Loading…" />
      )}
      {stale && (
        <div className="meridian-agent-inline">
          <CatalogFailure words="The saved sidekick changed while this edit was open" />
          <button
            type="button"
            className="meridian-link-button"
            disabled={busy || leaving || deleting}
            onClick={() => {
              setEdit(undefined);
              setFailure(undefined);
            }}
          >
            Discard edits and reload
          </button>
        </div>
      )}
      {(!unavailable || dirty) && (
        <div className="meridian-agent-editor" inert={leaving || deleting || busy}>
          <div className="meridian-agent-scroll" ref={scrollbar}>
            {/* A replacement starts with fresh field state, including the Markdown undo history. */}
            <div
              className="meridian-agent-fields"
              key={saved && JSON.stringify(definitionSelection(saved))}
            >
              {readOnly && (
                <span>
                  Installed by a plugin · Update or remove it in{" "}
                  <button
                    type="button"
                    className="meridian-link-button"
                    onClick={() => frameStore.navigate({ kind: "sidekicks-plugins" })}
                  >
                    Browse plugins
                  </button>
                </span>
              )}
              {saved !== undefined && (
                <>
                  <code>{definitionPath(saved)}</code>
                  {hasServiceAnswered && <ProjectVisibility exceptions={saved.projectVisibility} />}
                </>
              )}
              {conflict && (
                <span className="meridian-agent-warning">
                  A sidekick here already has this name
                </span>
              )}
              <DefinitionFields
                hasServiceAnswered={hasServiceAnswered}
                draft={draft}
                frameStore={frameStore}
                isNew={definitionId === undefined}
                source={saved ?? source}
                change={readOnly ? undefined : change}
              />
              <ProviderBindings
                reading={providers}
                bindings={draft.bindings}
                nativeProvider={nativeProviderOf(saved ?? source)}
                onChange={
                  readOnly || providerFailure || !hasServiceAnswered
                    ? undefined
                    : (bindings) => change({ bindings })
                }
              />
            </div>
          </div>
          <TryIt
            definition={listed}
            isUnavailable={unavailable}
            dirty={dirty}
            reading={providers}
            context={props.context}
            interrupt={interrupt}
          />
        </div>
      )}
    </>
  );
}

interface EditorProps {
  readonly committed: AgentDefinitionListEntry | undefined;
  readonly onSaved: (entry: AgentDefinitionListEntry) => void;
  readonly reading: AgentDefinitionReading;
  readonly frameStore: WindowStore;
  readonly context: ScreenContext;
  readonly definitionId: string | undefined;
  readonly source: AgentDefinitionListEntry | undefined;
  readonly onReturn: (id: string | undefined, saved: boolean) => void;
}

interface Edit {
  readonly saved: AgentDefinitionListEntry | undefined;
  readonly base: DefinitionDraft;
  readonly draft: DefinitionDraft;
}
