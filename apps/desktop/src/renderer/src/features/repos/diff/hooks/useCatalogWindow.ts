import { useLayoutEffect, useRef } from "react";
import { DIFF_FILE_GROUP } from "@ai-sidekicks/contracts/git/local";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { comparisonReadFailure } from "#renderer/services/daemon/session/comparison.js";
import { type DiffFile, type DiffModel, fileCount } from "../model.js";
import { groupStart } from "../catalog.js";
import { projectFiles } from "../read-model.js";
import { DIFF_WINDOW_OVERSCAN_ROWS } from "../measures.js";

/** Global ordinals describe the requested file, local ordinals address the mounted row index. */
export interface FileNavigation {
  readonly restoring: boolean;
  interrupt(): void;
  viewport(first: number, last: number): void;
  neighbor(index: number): void;
  edge(end: boolean): void;
}

/** Keep the current window drawn while a move or prefetch is in flight.
 * A deliberate jump supersedes a prefetch and every previous jump. */
export function useCatalogWindow(initial: DiffModel): {
  readonly model: DiffModel;
  readonly seek: (
    target: string | number,
    ready: (file: DiffFile | undefined) => void,
    through?: number,
  ) => (() => void) | undefined;
  readonly viewport: FileNavigation["viewport"];
  readonly stop: () => void;
  readonly failure: State["failure"];
} {
  const { catalog } = initial;
  const owner = catalog ?? initial;
  const scope = useReadScope(owner, undefined);
  const { value: state, publish } = useSubjectScopedState<State>(owner, undefined, () => ({
    model: catalog?.current ?? initial,
  }));
  const foreground = useRef<AbortSignal | undefined>(undefined);
  const { model } = state;
  const first = model.firstFile ?? 0;
  const count = fileCount(model);
  const end = first + model.files.length;
  useLayoutEffect(() => {
    if (catalog) catalog.current = model;
  }, [catalog, model]);

  function seek(
    target: string | number,
    ready: (file: DiffFile | undefined) => void,
    through?: number,
  ): (() => void) | undefined {
    const round = scope.openRound();
    if (round.signal.aborted) return;
    foreground.current = undefined;
    const local =
      typeof target === "string"
        ? model.files.find((file) => file.path === target)
        : model.files[target - first];
    if (!catalog || (local && through === undefined)) {
      if (state.pending || state.failure) publish({ model });
      ready(local);
      return;
    }
    if (through === undefined) foreground.current = round.signal;
    publish({ model, pending: true });
    function settle(apply: () => void): void {
      round.settle(() => {
        // A committed move no longer belongs to the opening effect's cleanup.
        if (foreground.current === round.signal) foreground.current = undefined;
        apply();
      });
    }
    async function move(): Promise<void> {
      if (!catalog) return;
      const ordinal =
        typeof target === "number" ? target : await catalog.find(target, round.signal);
      if (ordinal === undefined || ordinal < 0 || ordinal >= catalog.count) {
        settle(() => {
          publish({ model });
          ready(undefined);
        });
        return;
      }
      const start = Math.max(0, groupStart(ordinal) - DIFF_FILE_GROUP);
      const until = groupStart(through ?? ordinal) + DIFF_FILE_GROUP * 2;
      if (start === first && Math.min(until, catalog.count) === end) {
        settle(() => {
          publish({ model });
          ready(model.files[ordinal - first]);
        });
        return;
      }
      const next = await projectFiles(catalog, start, until, round.signal, model);
      const file = next.files[ordinal - start];
      if (!file || (typeof target === "string" && file.path !== target))
        throw new Error("The changed path is unavailable.");
      settle(() => {
        const visible = catalog.viewport;
        const anchor = model.files.findIndex((file) => file.path === catalog.anchor);
        if (
          through !== undefined &&
          ((visible && (visible.first < start || visible.last >= until)) ||
            (anchor >= 0 && (first + anchor < start || first + anchor >= until)))
        ) {
          publish({ model });
          return;
        }
        publish({ model: next });
        ready(file);
      });
    }
    void move().catch((error: unknown) => {
      settle(() => publish({ model, failure: comparisonReadFailure(error) }));
    });
    return () => {
      if (foreground.current === round.signal) stop();
    };
  }

  function viewport(top: number, bottom: number): void {
    if (!catalog) return;
    if (catalog.viewport?.first !== first + top || catalog.viewport.last !== first + bottom)
      catalog.viewport = { first: first + top, last: first + bottom };
    if (state.pending || state.failure || (foreground.current && !foreground.current.aborted))
      return;
    if (
      (first > 0 && top < DIFF_WINDOW_OVERSCAN_ROWS) ||
      (end < count && bottom + DIFF_WINDOW_OVERSCAN_ROWS >= model.files.length)
    )
      seek(first + top, () => undefined, first + bottom);
  }

  function stop(): void {
    if (foreground.current && !foreground.current.aborted) {
      foreground.current = undefined;
      scope.openRound();
      publish({ model });
    }
  }
  return { model, seek, viewport, stop, failure: state.failure };
}

interface State {
  readonly model: DiffModel;
  readonly pending?: boolean;
  readonly failure?: ReturnType<typeof comparisonReadFailure>;
}
