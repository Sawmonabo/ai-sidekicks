import { useCallback, useState } from "react";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { comparisonReadFailure } from "#renderer/services/daemon/session/comparison.js";
import type { DiffFile, DiffModel } from "../model.js";
import { groupStart } from "../catalog.js";
import { catalogFile } from "../read-model.js";

const NO_MODEL = {};

/** Verify a note or draft against its pinned version even when it is outside the viewport. */
export function useCatalogPath(model: DiffModel | undefined, path: string | undefined): Lookup {
  const [revision, revise] = useState(0);
  const retry = useCallback(() => revise((current) => current + 1), []);
  const local = model?.files.find((file) => file.path === path);
  const catalog = model?.catalog;
  const { value } = useSubjectRead<Lookup, Lookup>(
    catalog ?? model ?? NO_MODEL,
    path,
    (_key, signal) => {
      if (!catalog || !path || local) return;
      return (async () => {
        try {
          const ordinal = await catalog.find(path, signal);
          if (ordinal === undefined) return {};
          const first = groupStart(ordinal);
          const entry = (await catalog.group(first, signal))[ordinal - first];
          if (entry?.file.path !== path) throw new Error("The selected path has changed.");
          return { file: catalogFile(entry.file), ordinal };
        } catch (error) {
          return { failure: comparisonReadFailure(error), retry };
        }
      })();
    },
    {
      unsettled: () => (local ? { file: local } : { pending: Boolean(catalog && path) }),
      settled: (result) => result,
    },
    revision,
  );
  return local ? { file: local } : value;
}

interface Lookup {
  readonly pending?: boolean;
  readonly retry?: () => void;
  readonly failure?: ReturnType<typeof comparisonReadFailure>;
  readonly file?: DiffFile;
  readonly ordinal?: number;
}
