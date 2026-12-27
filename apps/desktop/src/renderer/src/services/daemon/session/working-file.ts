import {
  PROJECT_FILE_VERIFY_WINDOWS,
  type ProjectFileRangeDigest,
  type ProjectFileReadRequest,
  type ProjectFileReadResponse,
  type ProjectFileWindow,
} from "@ai-sidekicks/contracts/repo/git-reads";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { abandonedReadRefusal, callDaemon } from "../reply.js";
import { sameCheckout } from "./workspace.js";

/** Keep the opening checkout and revision for every range and subsequent disk check. */
export function workingFileWindows(
  bridge: PlatformBridge,
  selection: Pick<ProjectFileReadRequest, "sessionId" | "path" | "checkout">,
  opened: Extract<ProjectFileReadResponse, { outcome: "window" | "picture" }>,
  readFailure: (result: ProjectFileReadResponse) => RefusalError,
): {
  read: (
    offset: number,
    length: number,
    signal: AbortSignal,
    digest?: string,
  ) => Promise<Extract<ProjectFileReadResponse, { outcome: "window" }>>;
  verify: (digests: Iterable<ProjectFileRangeDigest>, signal: AbortSignal) => Promise<void>;
} {
  const { checkout, revision, size } = opened;
  if (selection.checkout && !sameCheckout(selection.checkout, checkout))
    throw readFailure({ outcome: "stale" });
  const address = { ...selection, ...(opened.outcome === "picture" && { picture: true as const }) };
  return { read, verify };

  async function read(
    offset: number,
    length: number,
    rangeSignal: AbortSignal,
    digest?: string,
  ): Promise<Extract<ProjectFileReadResponse, { outcome: "window" }>> {
    const result = await callDaemon(
      bridge,
      "project.file.read",
      {
        ...address,
        checkout,
        window: { kind: "read", revision, offset, ...(digest !== undefined && { digest }) },
      },
      { signal: rangeSignal },
    );
    if (result.status === "refused") throw new RefusalError(result.refusal);
    const range = result.value;
    if (range.outcome !== "window") throw readFailure(range);
    if (
      !sameCheckout(range.checkout, checkout) ||
      range.revision !== revision ||
      range.offset !== offset ||
      range.size !== size ||
      range.bytes.length !== Math.min(length, size - offset) ||
      (digest !== undefined && digest !== range.digest)
    ) {
      throw readFailure({ outcome: "stale" });
    }
    return range;
  }

  async function verify(
    digests: Iterable<ProjectFileRangeDigest>,
    signal: AbortSignal,
  ): Promise<void> {
    for (const ranges of verificationGroups(digests)) {
      if (isReadAbandoned(signal)) throw new RefusalError(abandonedReadRefusal());
      const checked = await callDaemon(
        bridge,
        "project.file.read",
        { ...address, checkout, window: { kind: "verify", revision, ranges } },
        { signal },
      );
      if (checked.status === "refused") throw new RefusalError(checked.refusal);
      if (checked.value.outcome !== "verified") throw readFailure(checked.value);
    }
  }
}

type VerificationGroup = Extract<ProjectFileWindow, { kind: "verify" }>["ranges"];

function isVerificationGroup(group: ProjectFileRangeDigest[]): group is VerificationGroup {
  return group.length > 0 && group.length <= PROJECT_FILE_VERIFY_WINDOWS;
}

function* verificationGroups(
  digests: Iterable<ProjectFileRangeDigest>,
): Generator<VerificationGroup> {
  let group: ProjectFileRangeDigest[] = [];
  for (const digest of digests) {
    group.push(digest);
    if (group.length === PROJECT_FILE_VERIFY_WINDOWS && isVerificationGroup(group)) {
      yield group;
      group = [];
    }
  }
  if (isVerificationGroup(group)) yield group;
}
