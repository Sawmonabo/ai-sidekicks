// A tool call's file with no patch to draw keeps its block: it says why in one line, draws a patch
// it cannot read as sent and copies that text as sent, and a moved empty file says where it moved
// from with no count of lines under it.

import type { TranscriptPatchFile } from "@ai-sidekicks/contracts/transcript/operations";
import { act, fireEvent, render, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { createStubBridge, type TextClipboardContent } from "#shared/preload-api.js";
import {
  WorkspaceFiles,
  type WorkspaceFileLinks,
} from "#renderer/components/Markdown/WorkspaceFile.js";
import { createLiveBridge } from "#renderer/services/platform/live-bridge.js";
import { FIXTURE_APP_META, FIXTURE_WINDOW_ID } from "#renderer/services/platform/bridge.fixture.js";
import { bridgeWrapper } from "#test/helpers/app/frame-fixtures.js";
import { withAlignmentWorker } from "#test/helpers/diff/alignment-worker.js";
import { diffModelFromPatchList } from "../read-model.js";
import { DiffFlowRowsByFile } from "../rows/flow.js";
import { InlineDiffBlock } from "./InlineDiffBlock.js";

/** A patch the provider sent in a form this version cannot read, with a byte no ASCII holds. */
const RAW_PATCH = "*** Begin Patch\n*** Update File: docs/café.md\r\n+naïve line\n*** End Patch\n";

/** The last file of a call, and every text the block's copies wrote. */
function drawBlock(
  file: TranscriptPatchFile,
  preceding: readonly TranscriptPatchFile[] = [],
  workspace?: WorkspaceFileLinks,
): {
  readonly block: HTMLElement;
  readonly copied: readonly string[];
} {
  const copied: string[] = [];
  const liveBridge = createLiveBridge(createStubBridge({ ...FIXTURE_APP_META }, FIXTURE_WINDOW_ID));
  const bridge = {
    ...liveBridge,
    native: {
      ...liveBridge.native,
      copyToClipboard: (content: TextClipboardContent) => {
        copied.push(content.text);
        return Promise.resolve();
      },
    },
  };
  const model = diffModelFromPatchList([{ files: [...preceding, file], next: null }], {
    baseRef: "main",
    headRef: "feature",
  });
  const { container } = render(
    <WorkspaceFiles value={workspace}>
      <InlineDiffBlock
        file={model.files[preceding.length] ?? expectFile()}
        rowKey="row-1"
        flowRows={new DiffFlowRowsByFile(model).rowsOf(preceding.length)}
        flowHeightPx={600}
        rowHeightPx={20}
        isOpen={false}
        onOpen={() => undefined}
      />
    </WorkspaceFiles>,
    { wrapper: withAlignmentWorker(bridgeWrapper(bridge)) },
  );
  const block = container.querySelector<HTMLElement>(".meridian-diff-block");
  if (block === null) {
    throw new Error("no block was drawn");
  }
  return { block, copied };
}

function expectFile(): never {
  throw new Error("the model holds no file");
}

function noteOf(block: HTMLElement): string | null | undefined {
  return block.querySelector(".meridian-diff-block__note")?.textContent;
}

describe("InlineDiffBlock — a file whose patch cannot be drawn", () => {
  it("says its stored text is damaged, with no lines and no Copy patch", () => {
    const { block } = drawBlock({ path: "src/torn.ts", unavailable: "damaged" });
    expect(noteOf(block)).toBe("this change's stored text is damaged");
    expect(block.querySelector(".meridian-diff-block__raw")).toBeNull();
    expect(block.querySelector(".meridian-diff-block__footer")).toBeNull();
  });

  it("draws a patch it cannot read as sent and copies it byte for byte", async () => {
    const { block, copied } = drawBlock({
      path: "docs/café.md",
      oldPath: "docs/cafe.md",
      unavailable: "unreadable",
      rawPatch: RAW_PATCH,
    });
    expect(noteOf(block)).toBe(
      "renamed from docs/cafe.md · this version cannot read this change — shown as sent",
    );
    expect(block.querySelector(".meridian-diff-block__raw")?.textContent).toBe(RAW_PATCH);
    const footer = block.querySelector<HTMLElement>(".meridian-diff-block__footer");
    // No count of lines: the text was never read as lines of a diff.
    expect(footer?.textContent).toBe("Copy patch");

    await act(async () => {
      fireEvent.click(within(block).getByRole("button", { name: "Copy patch" }));
      await Promise.resolve();
    });
    expect(copied).toStrictEqual([RAW_PATCH]);
  });
});

it("opens the right change in Review when two edited files have the same name", () => {
  const edited = (path: string): TranscriptPatchFile => ({
    path,
    additions: 1,
    deletions: 1,
    patch: [`--- a/${path}`, `+++ b/${path}`, "@@ -1 +1 @@", "-old", "+new", ""].join("\n"),
  });
  const opened: string[] = [];
  const { block } = drawBlock(edited("api/index.ts"), [edited("web/index.ts")], {
    isProject: true,
    subscribe: () => () => undefined,
    file: () => undefined,
    openChanges: () => expect.fail("a file opens only its own change"),
    open: ({ path }) => {
      opened.push(path);
      return Promise.resolve(undefined);
    },
  });
  const table = within(block).getByRole("table");
  expect(table.textContent).toContain("api/index.ts");
  fireEvent.click(table);
  expect(opened).toEqual([]);
  fireEvent.click(table, { ctrlKey: true, metaKey: true });
  fireEvent.click(within(block).getByRole("button", { name: "Open in Review" }));
  expect(opened).toEqual(["api/index.ts", "api/index.ts"]);
});
