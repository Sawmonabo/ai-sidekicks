import { fireEvent } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import {
  addressField,
  findRefusalBanner,
  recordingActs,
  renderPreviewPane,
} from "./PreviewPane.test-support.js";

describe("preview pane address field", () => {
  it("refuses pasted filesystem destinations and still navigates to a web destination", async () => {
    const navigations: string[] = [];
    await renderPreviewPane(undefined, recordingActs(navigations));
    const field = addressField();
    for (const value of ["  /etc/hosts  ", "file:///etc/hosts", "C:\\Windows\\System32"]) {
      fireEvent.change(field, { target: { value } });
      fireEvent.submit(field.closest("form") as HTMLFormElement);
      expect(navigations).toStrictEqual([]);
      expect((await findRefusalBanner()).textContent).toContain("takes web destinations only");
      expect(addressField().value).toBe(value);
    }

    fireEvent.change(field, { target: { value: "  https://example.invalid/page  " } });
    fireEvent.submit(field.closest("form") as HTMLFormElement);
    expect(navigations).toStrictEqual(["https://example.invalid/page"]);
  });
});
