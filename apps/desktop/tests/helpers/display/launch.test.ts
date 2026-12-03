import { expect, it } from "vitest";

import { electronTestEnvironment } from "./launch.js";

it("refuses Electron when the only available display settings were inherited", () => {
  expect(() =>
    electronTestEnvironment({
      DISPLAY: ":0",
      WAYLAND_DISPLAY: "wayland-0",
      ELECTRON_OZONE_PLATFORM_HINT: "auto",
    }),
  ).toThrow("Electron tests require a private test display");
});
