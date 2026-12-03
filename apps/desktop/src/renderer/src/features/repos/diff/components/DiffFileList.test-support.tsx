// The mount and readers for the diff file list.

import { render } from "@testing-library/react";

import { DiffFileList } from "./DiffFileList.js";
import { buildDiffFixture } from "#test/helpers/diff/fixture/model.js";
import { liveBridgeWrapper } from "#test/helpers/app/frame-fixtures.js";
import { type DiffModel } from "../model.js";

/**
 * A repository-wide patch: five thousand files, one changed line each. A windowing claim can
 * only be made against a change set this size, so it is built once for the whole suite.
 */
export const REPOSITORY_WIDE_DIFF: DiffModel = buildDiffFixture({
  fileCount: 5_000,
  hunksPerFile: 1,
  linesPerHunk: 1,
  precedingContextPerHunk: 0,
  extendedHeaderFiles: false,
  terminalNewlineFile: false,
});

/** Mount the list over one change set, with the selection the case is about. */
export function renderFileList(diff: DiffModel, selectedFilePath?: string): HTMLElement {
  return render(
    <DiffFileList
      diff={diff}
      selectedFilePath={selectedFilePath}
      onSelectFilePath={() => undefined}
    />,
    { wrapper: liveBridgeWrapper() },
  ).container;
}

/** The first mounted file entry. */
export function firstEntry(container: HTMLElement): HTMLElement {
  const entry = container.querySelector<HTMLElement>(".meridian-diff-files__entry");
  if (entry === null) {
    throw new Error("the list drew no entry");
  }
  return entry;
}
