// Main keeps release identity, presentation and recovery state. Only the
// stock updater supplies a selected download from its own cache.
import { createHash } from "node:crypto";
import { lstat, readFile, unlink } from "node:fs/promises";
import path from "node:path";
import { RELEASE_VERSION_MAX_LEN } from "@ai-sidekicks/contracts/release-manifest";
import type { UpdateInfo } from "electron-updater";
import semver from "semver";
import * as z from "zod/mini";

import { readOwnedPath } from "../../operating-system/ownership.js";
import type { MainOperatingSystem } from "../../operating-system/contract.js";
import { isMissingPath } from "../missing-path.js";
import { writeOwnerOnlyJsonFile } from "../owner-only-file.js";

const MAX_RECORD_BYTES = 512 * 1024;
const MAX_NOTES = 64 * 1024;
const INSTALL_PHASES = ["installing", "restoring", "rolledBack"] as const;

/** The release identity used for display and update ordering. */
export interface Release {
  version: string;
  releasedAt: string;
  notes?: string | undefined;
  digests: string[];
}

/** The last accepted release and any staged or unfinished installation. */
export interface UpdateRecord {
  latest: Release;
  staged?: { version: string; cacheFile: string } | undefined;
  install?:
    | {
        from: string;
        phase: (typeof INSTALL_PHASES)[number];
        cause?: "serviceStartFailed" | undefined;
        copyId?: string | undefined;
        fingerprint?: string | undefined;
      }
    | undefined;
}

const version = z.string().check(
  z.maxLength(RELEASE_VERSION_MAX_LEN),
  z.refine((text) => semver.valid(text) !== null && !text.startsWith("v") && text.trim() === text),
);
const releaseSchema: z.ZodMiniType<Release> = z.strictObject({
  version,
  releasedAt: z.iso.datetime({ offset: true }),
  notes: z.optional(z.string().check(z.maxLength(MAX_NOTES))),
  digests: z
    .array(z.base64().check(z.length(88), z.endsWith("==")))
    .check(z.minLength(1), z.maxLength(32)),
});
const recordSchema: z.ZodMiniType<UpdateRecord> = z.strictObject({
  latest: releaseSchema,
  staged: z.optional(z.strictObject({ version, cacheFile: z.string() })),
  // The target is always latest.version. No executable or restore path is read from disk.
  install: z.optional(
    z
      .strictObject({
        from: version,
        phase: z.enum(INSTALL_PHASES),
        cause: z.optional(z.literal("serviceStartFailed")),
        copyId: z.optional(z.uuid()),
        fingerprint: z.optional(z.string().check(z.regex(/^[0-9a-f]{64}$/u))),
      })
      .check(
        z.refine((install) => {
          if (install.phase === "installing") return !!install.copyId && !install.cause;
          if (!install.cause) return false;
          return install.phase === "restoring"
            ? !!install.copyId && !!install.fingerprint
            : !install.copyId && !install.fingerprint;
        }),
      ),
  ),
});

/** A release without verified identity or unchanged checksums. */
export class UnverifiedRelease extends Error {
  public override readonly name = "UnverifiedRelease";
}

/** Both download and native handoff can reject a staged release. */
export function isVerificationFailure(error: unknown): boolean {
  return (
    error instanceof UnverifiedRelease ||
    (error instanceof Error &&
      "code" in error &&
      (error.code === "ERR_UPDATER_INVALID_VERSION" ||
        error.code === "ERR_UPDATER_INVALID_SIGNATURE" ||
        error.code === "ERR_CHECKSUM_MISMATCH" ||
        error.code === "ERR_UPDATER_NO_FILES_PROVIDED"))
  );
}

/** Reject missing checksums before electron-updater can fall back to a weaker digest. */
export function offeredRelease(info: UpdateInfo, latest?: Release): Release {
  if (!Array.isArray(info.files) || info.files.length > 32) {
    throw new UnverifiedRelease("The release does not identify every download.");
  }
  const notes = typeof info.releaseNotes === "string" ? info.releaseNotes.trim() : "";
  const release = {
    version: info.version,
    releasedAt: info.releaseDate,
    digests: info.files.map((file) => file.sha512).sort(),
    ...(notes.length > 0 && notes.length <= MAX_NOTES && { notes }),
  };
  if (!releaseSchema.safeParse(release).success)
    throw new UnverifiedRelease("Invalid release information.");
  if (latest !== undefined) {
    const order = semver.compare(release.version, latest.version);
    if (
      order < 0 ||
      (order === 0 &&
        (release.version !== latest.version || release.digests.join() !== latest.digests.join()))
    ) {
      throw new UnverifiedRelease("The update predates or changes a release already seen.");
    }
    if (order === 0) return latest;
  }
  return release;
}

/** A missing or broken record leaves the running app as the minimum. */
export async function readRecord(
  userData: string,
  installed: string,
  system: MainOperatingSystem,
  destination: string,
): Promise<UpdateRecord | undefined> {
  const file = recordFile(userData, system, destination);
  const entry = readOwnedPath(file, "privateFile");
  if (entry === undefined || entry.size > BigInt(MAX_RECORD_BYTES)) return undefined;
  let stored: unknown;
  try {
    stored = JSON.parse(await readFile(file, "utf8"));
  } catch (error) {
    if (error instanceof SyntaxError) return undefined;
    throw error;
  }
  const record = recordSchema.safeParse(stored);
  if (!record.success) return undefined;
  const { latest, staged, install } = record.data;
  if (
    install &&
    semver.gt(latest.version, install.from) &&
    (latest.version === installed || install.from === installed)
  ) {
    if (installed === latest.version || install.phase !== "installing") return { latest, install };
  }
  if (!semver.gt(latest.version, installed)) return undefined;
  const offered: UpdateRecord = { latest, ...(install?.from === installed && { install }) };
  // Presence is presentation only. No recorded path is ever installed, executed or fed
  // to the updater. A new process must re-check the feed and the updater's own cache.
  if (
    staged &&
    semver.gt(staged.version, installed) &&
    semver.lte(staged.version, latest.version) &&
    path.isAbsolute(staged.cacheFile) &&
    !staged.cacheFile.startsWith("\\\\") &&
    path.basename(path.dirname(staged.cacheFile)) === "pending"
  ) {
    try {
      if ((await lstat(staged.cacheFile)).isFile()) return { ...offered, staged };
    } catch (error) {
      if (!isMissingPath(error)) throw error;
    }
  }
  return offered;
}

/** Publish a complete decision before the installer or rollback touches the bundle. */
export async function saveRecord(
  userData: string,
  record: UpdateRecord,
  system: MainOperatingSystem,
): Promise<void> {
  return writeOwnerOnlyJsonFile(await currentRecordFile(userData, system), record, system);
}

/** Only the running matching release supersedes its pending install record. */
export async function clearRecord(userData: string, system: MainOperatingSystem): Promise<void> {
  const file = await currentRecordFile(userData, system);
  if (readOwnedPath(file, "privateFile")) await unlink(file);
}

// Require a fresh destination check before changing a receipt.
async function currentRecordFile(userData: string, system: MainOperatingSystem): Promise<string> {
  const target = await system.installRecovery.destination();
  if (target === undefined) throw new Error("The installed app could not be located.");
  return recordFile(userData, system, target);
}

// Two installations may share a profile and even a version. Use the same
// destination on either side of a swap, including before a copy has been made.
function recordFile(userData: string, system: MainOperatingSystem, target: string): string {
  const key = createHash("sha256")
    .update(JSON.stringify([system.platform, process.arch, target]))
    .digest("hex");
  return path.join(userData, "updater-state-" + key + ".json");
}
