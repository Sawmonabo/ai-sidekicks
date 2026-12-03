import { act, cleanup, waitFor } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { userEvent } from "vitest/browser";

import { installMeridianTokens } from "#renderer/app/token-installation.js";
import {
  renderRoutedSettingsScreen,
  windowAt,
} from "#renderer/features/settings/SettingsScreen.test-support.js";
import { SettingsPageRegistry } from "#renderer/features/settings/pages/registry.js";
import { changeLayout } from "#test/helpers/animation-frame.js";
import "#renderer/features/settings/screen-body.js";

afterEach(cleanup);

it("hands keyboard focus between the settings list and the page in a narrow window", async () => {
  installMeridianTokens(document);
  const pages = new SettingsPageRegistry();
  pages.register({
    pageId: "keyboard",
    keywords: [],
    note: "",
    render: () => <div style={{ inlineSize: "30rem" }} />,
  });
  const view = await renderRoutedSettingsScreen(windowAt("keyboard"), pages);
  await changeLayout(() => {
    view.container.style.inlineSize = "100rem";
  });
  await waitFor(() => {
    expect(view.getByRole("button", { name: "Keyboard" })).toBeTruthy();
    expect(view.getByRole("heading", { name: "Keyboard" })).toBeTruthy();
  });

  await changeLayout(() => {
    view.container.style.inlineSize = "24rem";
  });
  const back = await view.findByRole("button", { name: "Back to the Settings pages" });
  expect(view.queryByRole("button", { name: "Keyboard" })).toBeNull();
  act(() => back.focus());
  await act(() => userEvent.keyboard("{Enter}"));

  const entry = view.getByRole("button", { name: "Keyboard" });
  expect(document.activeElement).toBe(entry);
  expect(view.queryByRole("heading", { name: "Keyboard" })).toBeNull();
  await act(() => userEvent.keyboard("{Enter}"));
  await waitFor(() => {
    expect(view.getByRole("heading", { name: "Keyboard" })).toBe(document.activeElement);
  });
});
