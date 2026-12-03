import { describe, expect, it } from "vitest";

import { readWireErrorEnvelopeWithCode, wireRejectionToError } from "./errors.js";

describe("readWireErrorEnvelopeWithCode — the discriminant costs no second read", () => {
  it("answers a snapshot on a match and undefined on a miss", () => {
    expect(
      readWireErrorEnvelopeWithCode(
        { code: "repoMount.notFound", message: "gone" },
        "repoMount.notFound",
      ),
    ).toStrictEqual({ code: "repoMount.notFound", message: "gone" });
    expect(
      readWireErrorEnvelopeWithCode(
        { code: "repoMount.notFound", message: "gone" },
        "repoMount.detachConflict",
      ),
    ).toBeUndefined();
  });
});

describe("wireRejectionToError", () => {
  it("keeps a thrown object's own message, and never reads a structure as `[object Object]`", () => {
    expect(wireRejectionToError({ message: "The disk is full." }).message).toBe(
      "The disk is full.",
    );
    expect(wireRejectionToError({ reason: "full" }).message).toBe("[unrepresentable value]");
    expect(wireRejectionToError("The disk is full.").message).toBe("The disk is full.");
  });
});
