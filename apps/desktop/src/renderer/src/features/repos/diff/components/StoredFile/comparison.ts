// A single bounded stretch of two immutable versions, including each line's terminator.
// The host keeps the seek positions, so a worker never needs the whole file.

import { alignedRuns, type AlignedRun } from "../../alignment.js";

/** Tokens include their line endings. Long-line candidates are verified before painting. */
export interface VersionPair {
  readonly previous: readonly string[];
  readonly current: readonly string[];
}

interface ComparisonScope {
  onmessage: (event: MessageEvent<VersionPair>) => void;
  postMessage(result: AlignedRun[]): void;
}

const scope = globalThis as unknown as ComparisonScope;
scope.onmessage = ({ data }) => {
  scope.postMessage(alignedRuns(data.previous, data.current));
};
