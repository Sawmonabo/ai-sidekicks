// The measurement table's residuals as arithmetic, with no DOM: a shim answering zero for every
// rect would make each claim pass vacuously. The library's own answers are asserted in
// `controller.test.ts` and `chokepoint.test.ts`, and what reaches the table from an observed row
// in `virtualizer-options.test.ts`.

import { describe, expect, it } from "vitest";

import { RememberedRowHeights } from "#renderer/store/session/remembered-row-heights.js";
import { RowMeasurementTable } from "./row-measurement-table.js";

function keys(count: number, prefix = "row"): readonly string[] {
  return Array.from({ length: count }, (_unused, index) => `${prefix}-${String(index)}`);
}

describe("the measurement table — accepting a height", () => {
  it("bounds the remembered heights, letting the least recently measured go", () => {
    const table = new RowMeasurementTable({ rememberedHeights: new RememberedRowHeights(3) });
    for (const rowKey of keys(6)) {
      table.acceptedHeight(rowKey, 200);
    }
    expect(table.rememberedHeightOf("row-2")).toBeUndefined();
    expect(table.rememberedHeightOf("row-3")).toBe(200);
    expect(table.rememberedHeightOf("row-5")).toBe(200);
  });
});

describe("the measurement table — the idle trim", () => {
  it("forgets every remembered height but the rows named", () => {
    const table = new RowMeasurementTable();
    for (const rowKey of ["row-a", "row-b", "row-c"]) {
      table.acceptedHeight(rowKey, 40);
    }
    table.forgetAllExcept(["row-b"]);
    expect(table.rememberedHeightOf("row-a")).toBeUndefined();
    expect(table.rememberedHeightOf("row-c")).toBeUndefined();
    expect(table.rememberedHeightOf("row-b")).toBe(40);
  });
});
