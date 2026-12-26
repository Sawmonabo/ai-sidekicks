import { useCallback, useMemo, useSyncExternalStore } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { Unsubscribe } from "#shared/preload-api.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useKeyBoundValue } from "#renderer/hooks/useKeyBoundValue.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { isSingleNameIdentifierShaped } from "#renderer/lib/identifier-grammar.js";
import { KeyBoundHolder } from "#renderer/lib/key-bound-holder.js";
import { DurableViewState } from "#renderer/store/persistence/durable-view-state.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import type { SessionFoldLookup, SessionSection } from "../rows/session-list-order.js";

const projectFolds = new KeyBoundHolder((store: UiStateStore) => new ProjectFolds(store));

/** Project folds follow the device. Groups and the archive belong to this list alone. */
export function useSessionFolds(store: UiStateStore, needle: string): SessionFolds {
  const { value, acquire, subscribe } = useKeyBoundValue(projectFolds, store, hydrate);
  const saved = useSyncExternalStore(subscribe, () => value?.value);
  const projects = useMemo(() => new Set(saved), [saved]);
  const local = useSubjectScopedState(store, undefined, () => new Set(["archived"]));
  const search = useSubjectScopedState(store, needle, () => new Set<string>());
  const isFolded = useCallback<SessionFoldLookup>(
    (key, hasMatches, projectId) => {
      if (needle && hasMatches && !search.value.has(key)) return false;
      return projectId === undefined ? local.value.has(key) : projects.has(projectId);
    },
    [local.value, needle, projects, search.value],
  );

  function toggle(section: SessionSection): void {
    const { key, folded } = section;
    const projectId = section.group === undefined ? section.project?.projectId : undefined;
    if (projectId === undefined) {
      local.publish((previous) => changedFolds(previous, key, !folded));
    } else {
      const owner = acquire();
      // A search may have opened the project without changing its stored fold.
      owner.setFolded(projectId, needle ? !folded : !owner.value.includes(projectId));
    }
    if (needle) search.publish((previous) => changedFolds(previous, key, !folded));
  }

  return { isFolded, toggle };
}

interface SessionFolds {
  readonly isFolded: SessionFoldLookup;
  readonly toggle: (section: SessionSection) => void;
}

function hydrate(state: ProjectFolds): void {
  state.hydrate();
}

// All windows see presses immediately. Before the read, remember explicit opens too,
// so a late record cannot fold a project the person has already reopened.
class ProjectFolds {
  readonly #store: UiStateStore;
  readonly #changes = new Emitter<void>("project folds");
  readonly #pending = new Map<ProjectId, boolean>();
  #draft: readonly string[] = [];
  #record: DurableViewState<readonly string[]> | undefined;
  #hydration: Promise<void> | undefined;
  #disposed = false;

  public constructor(store: UiStateStore) {
    this.#store = store;
  }

  public get value(): readonly string[] {
    return this.#record?.value ?? this.#draft;
  }

  public subscribe(sink: () => void): Unsubscribe {
    return this.#changes.subscribe(sink);
  }

  public hydrate(): void {
    if (this.#hydration) return;
    this.#hydration = this.#read();
    if (this.#pending.size) void pendingSaves.writing(this.#hydration);
  }

  public setFolded(projectId: ProjectId, folded: boolean): void {
    const next = [...changedFolds(this.value, projectId, folded)];
    if (this.#record) {
      void pendingSaves.writing(this.#record.commit(next));
    } else {
      this.#draft = next;
      if (this.#hydration && !this.#pending.size) void pendingSaves.writing(this.#hydration);
      this.#pending.set(projectId, folded);
      this.hydrate();
    }
    this.#changes.emit();
  }

  public dispose(): void {
    this.#disposed = true;
    this.#pending.clear();
    this.#changes.clear();
    this.#record?.dispose();
  }

  async #read(): Promise<void> {
    const record = new DurableViewState<readonly string[]>({
      store: this.#store,
      key: "folded-projects",
      valueClass: "expansion",
      initial: [],
      narrow: (raw) =>
        Array.isArray(raw) &&
        raw.every((id) => typeof id === "string" && isSingleNameIdentifierShaped(id))
          ? raw
          : undefined,
    });
    await record.hydrate();
    if (this.#disposed || record.lastRefusal) {
      // A failed read cannot authorize replacing unseen folds. Retry on the next press or mount.
      this.#hydration = undefined;
      record.dispose();
      return;
    }
    this.#record = record;
    this.#draft = [];
    if (!this.#pending.size) {
      this.#changes.emit();
      return;
    }
    const merged = new Set(record.value);
    for (const [projectId, folded] of this.#pending) applyFold(merged, projectId, folded);
    this.#pending.clear();
    const write = record.commit([...merged]);
    this.#changes.emit();
    await write;
  }
}

function changedFolds(previous: Iterable<string>, key: string, fold: boolean): Set<string> {
  const next = new Set(previous);
  applyFold(next, key, fold);
  return next;
}

function applyFold(folds: Set<string>, key: string, fold: boolean): void {
  if (fold) folds.add(key);
  else folds.delete(key);
}
