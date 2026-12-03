// The changed-file list over the diff tests' fixture: what it mounts of a long change set, how
// the keyboard reaches entries the window has not mounted, and what survives a filter or a new
// change set. Every case states the pane height: the list is windowed and happy-dom reports every
// box as zero, so a bound on mounted rows would hold for an empty list.

import { fireEvent } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { DIFF_FILE_ROW_HEIGHT_PX, DIFF_WINDOW_OVERSCAN_ROWS } from "../measures.js";
import { buildDiffFixture } from "#test/helpers/diff/fixture/model.js";
import { SMALL_DIFF_SHAPE } from "#test/helpers/diff/fixture/shapes.js";
import {
  DIFF_FIXTURE_VIEWPORT_HEIGHT_PX,
  DiffLayoutFixture,
} from "#test/helpers/diff/layout-fixture.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { REPOSITORY_WIDE_DIFF, firstEntry, renderFileList } from "./DiffFileList.test-support.js";
const TEXTUAL_ONLY_DIFF = buildDiffFixture(SMALL_DIFF_SHAPE);

const layout = new DiffLayoutFixture();

beforeEach(() => {
  layout.install({ viewportHeightPx: DIFF_FIXTURE_VIEWPORT_HEIGHT_PX });
});

afterEach(() => {
  layout.restore();
});

describe("diff file list — a change set too long to mount", () => {
  /**
   * Mounted-entry ceiling one window may reach: the viewport's rows plus overscan on both
   * sides, plus the boundary row and the reset control.
   */
  const MAXIMUM_MOUNTED_ENTRY_COUNT =
    Math.ceil(DIFF_FIXTURE_VIEWPORT_HEIGHT_PX / DIFF_FILE_ROW_HEIGHT_PX) +
    DIFF_WINDOW_OVERSCAN_ROWS * 2 +
    2;

  function mountedEntryCount(container: HTMLElement): number {
    return container.querySelectorAll(".meridian-diff-files__entry").length;
  }

  it("mounts a window of a five-thousand-file change set rather than all of it", () => {
    // Past its threshold the list must not mount every matching file: a repository-wide patch
    // would cost thousands of buttons before the virtualized body could help.
    const container = renderFileList(REPOSITORY_WIDE_DIFF);

    expect(mountedEntryCount(container)).toBeLessThanOrEqual(MAXIMUM_MOUNTED_ENTRY_COUNT);
    // The reset control still counts every file, not the handful the window mounted.
    expect(container.querySelector(".meridian-diff-files__entry")?.textContent).toContain(
      formatCount(5000),
    );
  });
});

describe("diff file list — reaching an entry the window has not mounted", () => {
  function focusedEntryIndex(container: HTMLElement): number {
    const row = container.ownerDocument.activeElement?.closest(".meridian-diff-files__row");
    return Number(row?.getAttribute("data-index") ?? Number.NaN);
  }

  it("moves between entries on the arrow keys, because tab can only reach the window", () => {
    // Tab reaches only the mounted rows; the list is one tab stop with arrows inside it, which
    // keeps every entry reachable.
    //
    // This tier cannot see whether the focus ring moved: happy-dom focuses any element, an
    // `<li>` without `tabindex` included. This case asserts the index arithmetic.
    const container = renderFileList(TEXTUAL_ONLY_DIFF);
    firstEntry(container).focus();

    fireEvent.keyDown(firstEntry(container), { key: "ArrowDown" });
    expect(focusedEntryIndex(container)).toBe(1);

    fireEvent.keyDown(container.ownerDocument.activeElement!, { key: "ArrowUp" });
    expect(focusedEntryIndex(container)).toBe(0);
  });
});
