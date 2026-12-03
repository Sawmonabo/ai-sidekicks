// A token opens its path only for the page it was minted for, only for the purpose it was minted
// for, and only while that page's document is loaded and the page has not gone.

import { describe, expect, it } from "vitest";

import { FilePathRefs } from "./refs.js";
import { pageOwner } from "./refs.test-support.js";

const PICKED_PATH = "/Users/person/Documents/brief.pdf";

describe("a file token", () => {
  it("works only for the owning document and the minted purpose", () => {
    const refs = new FilePathRefs();
    const page = pageOwner(1);
    const imported = refs.mint(page, "import", PICKED_PATH);

    expect(refs.requirePath(page, imported, "import")).toBe(PICKED_PATH);
    expect(() => refs.requirePath(page, imported, "open")).toThrow(TypeError);
    expect(() => refs.requirePath(page, imported, "attach")).toThrow(TypeError);
    expect(() => refs.requirePath(pageOwner(2), imported, "import")).toThrow(TypeError);

    page.navigate();

    expect(() => refs.requirePath(page, imported, "import")).toThrow(TypeError);
    const reissued = refs.mint(page, "import", PICKED_PATH);
    expect(reissued).not.toBe(imported);
    expect(refs.requirePath(page, reissued, "import")).toBe(PICKED_PATH);

    page.destroy();

    expect(() => refs.requirePath(page, reissued, "import")).toThrow(TypeError);
    expect(() => refs.mint(page, "import", PICKED_PATH)).toThrow("has closed");
  });
});
