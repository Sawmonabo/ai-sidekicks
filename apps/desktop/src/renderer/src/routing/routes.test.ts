// Session and skill links preserve subject identity through the hash boundary.

import { describe, expect, it } from "vitest";

import { routesAreEqual, sessionRoute, skillRoute } from "./readers.js";
import { formatRoute, parseRoute } from "./routes.js";

describe("session links", () => {
  it("round-trips an opaque cursor and distinguishes two messages in one session", () => {
    const address = "#/session/session-1/cursor%2F41";
    const route = sessionRoute("session-1", "cursor/41");
    expect(parseRoute(address)).toStrictEqual(route);
    expect(formatRoute(route)).toBe(address);
    expect(routesAreEqual(route, parseRoute(address))).toBe(true);
    expect(routesAreEqual(route, sessionRoute("session-1", "cursor-7"))).toBe(false);
    expect(routesAreEqual(route, sessionRoute("session-1", undefined))).toBe(false);
  });

  it("refuses a missing or malformed segment without selecting another session", () => {
    for (const address of ["#/session//foo", "#/session/%zz", "#/session/one/%zz"]) {
      expect(parseRoute(address)).toStrictEqual({ kind: "not-found", attempted: address });
    }
    expect(parseRoute("#/session/session%2Fone")).toStrictEqual({
      kind: "session",
      sessionId: "session/one",
    });
  });
});

describe("skill links", () => {
  it("opens a nested file with escaped names and keeps an empty name from resolving another path", () => {
    const route = skillRoute("skill-1", "references/api notes/usage.md");
    const address = "#/skills/skill-1/references/api%20notes/usage.md";
    expect(formatRoute(route)).toBe(address);
    expect(parseRoute(address)).toStrictEqual(route);
    expect(parseRoute("#/skills/skill-1//usage.md").kind).toBe("not-found");
  });

  it("distinguishes the new-skill form from an existing skill with that id", () => {
    expect(parseRoute("#/skills?new")).toStrictEqual({ kind: "skills", folder: "new" });
    expect(parseRoute("#/skills/new")).toStrictEqual({
      kind: "skills",
      folder: "existing",
      skillId: "new",
    });
  });
});
