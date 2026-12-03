// Audit the waiting form before and after a refused submission with a repeated field.

import { fireEvent, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { WORKFLOW_RUN_IDS } from "#fixtures/data/workflow/run/records.js";

import { emulateSystemScheme } from "../helpers/media-emulation.js";
import { awaitRunGraphSettled, isRunGraphSettled } from "../helpers/run-graph-settled.js";
import { mountWorkflowRunPage } from "./feature-mounts/workflows.js";
import { describeViolations, runTierAxe } from "./axe-run.js";

import { installMeridianTokens } from "#renderer/app/token-installation.js";
import { COLOR_SCHEMES } from "#renderer/styles/tokens.js";

beforeEach(() => {
  document.location.hash = "";
  installMeridianTokens(document);
});

afterEach(async () => {
  await emulateSystemScheme("light");
});

describe("accessibility — workflow form waits", () => {
  for (const scheme of COLOR_SCHEMES) {
    it(`audits the waiting form and its refused entries in the ${scheme} scheme`, async () => {
      await emulateSystemScheme(scheme);
      const { element } = await mountWorkflowRunPage(WORKFLOW_RUN_IDS.waitingForm, ["Submit"]);
      await awaitRunGraphSettled(element);
      expect(isRunGraphSettled(element)).toBe(true);
      expect(describeViolations(await runTierAxe(element))).toStrictEqual([]);

      addEntryAndSubmitRefused(element);
      await awaitRunGraphSettled(element);
      expect(describeViolations(await runTierAxe(element))).toStrictEqual([]);
    });
  }
});

/**
 * Add one entry to the form's repeated field, then press Submit with the required answers empty.
 * Each is asserted as drawn, since an audit of a form with no entry and no refusal covers neither.
 */
function addEntryAndSubmitRefused(mounted: HTMLElement): void {
  const form = within(mounted);
  fireEvent.click(form.getByRole("button", { name: "Add Highlight" }));
  fireEvent.click(form.getByRole("button", { name: "Submit" }));

  const entry = form.getByRole("group", { name: "Highlight 1" });
  const summary = within(entry).getByRole("textbox", { name: /^Summary/u });
  expect(summary.getAttribute("aria-invalid")).toBe("true");
  const version = form.getByRole("textbox", { name: /^Version/u });
  expect(version.getAttribute("aria-invalid")).toBe("true");
}
