// Keep the line diff off the conversation's thread. Return only coordinates into the two
// versions the pane already holds, with one byte per line for the change kind.
import { diffLines } from "diff/lib/diff/line.js";

/** The two consecutive file versions selected in the reader. */
export interface VersionPair {
  readonly previous: string;
  readonly current: string;
}

/** Each displayed line's zero-based source index and change (-1 removed, 0 kept, 1 added). */
export interface LineComparison {
  readonly lines: Uint32Array;
  readonly changes: Int8Array;
}

interface ComparisonScope {
  onmessage: (event: MessageEvent<VersionPair>) => void;
  postMessage(result: LineComparison, transfer: Transferable[]): void;
}

const scope = globalThis as unknown as ComparisonScope;
scope.onmessage = ({ data }) => {
  const runs = diffLines(data.previous, data.current);
  const count = runs.reduce((sum, run) => sum + run.count, 0);
  const lines = new Uint32Array(count);
  const changes = new Int8Array(count);
  let previous = 0;
  let current = 0;
  let offset = 0;
  for (const run of runs) {
    const start = run.removed ? previous : current;
    changes.fill(run.removed ? -1 : run.added ? 1 : 0, offset, offset + run.count);
    for (let index = 0; index < run.count; index++) lines[offset++] = start + index;
    if (!run.added) previous += run.count;
    if (!run.removed) current += run.count;
  }
  scope.postMessage({ lines, changes }, [lines.buffer, changes.buffer]);
};
