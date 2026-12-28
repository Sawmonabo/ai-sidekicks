import { createHash } from "node:crypto";
import { constants, createReadStream, lstatSync, realpathSync, type BigIntStats } from "node:fs";
import { chmod, copyFile, lstat, mkdir, readFile, realpath, rmdir, unlink } from "node:fs/promises";
import type { IncomingMessage } from "node:http";
import { get } from "node:https";
import path from "node:path";
import { pathToFileURL } from "node:url";
import type { UpdateDownloadedEvent, UpdateInfo } from "electron-updater";
import semver from "semver";
import * as z from "zod/mini";

import { OWNER_ONLY_FOLDER_MODE } from "../../services/owner-only-file.js";
import { offeredRelease, UnverifiedRelease } from "../../services/update/release.js";
import { readOwnedPath } from "../ownership.js";

interface Configuration {
  provider: "github";
  host?: "github.com" | undefined;
  protocol?: "https" | undefined;
  owner: string;
  repo: string;
  channel?: string | undefined;
  tagNamePrefix?: string | undefined;
  vPrefixedTagName?: boolean | undefined;
  updaterCacheDirName: string;
  publisherName?: string | string[] | undefined;
}

// The receipt detects a different installation. It never authorizes executable
// bytes. On each side of the restart use the installed package's own feed.
const MAX_METADATA_BYTES = 512 * 1024;
const MAX_ARTIFACT_BYTES = 2 * 1024 ** 3;
const segment = z.string().check(z.regex(/^[a-zA-Z0-9_-][a-zA-Z0-9_.-]*$/u));
const publisher = z.string().check(z.minLength(1));
const configSchema: z.ZodMiniType<Configuration> = z.object({
  provider: z.literal("github"),
  host: z.optional(z.literal("github.com")),
  protocol: z.optional(z.literal("https")),
  owner: segment,
  repo: segment,
  channel: z.optional(segment),
  tagNamePrefix: z.optional(segment),
  vPrefixedTagName: z.optional(z.boolean()),
  updaterCacheDirName: z.string().check(z.regex(/^[@a-zA-Z0-9_.-]+-updater$/u)),
  publisherName: z.optional(z.union([publisher, z.array(publisher).check(z.minLength(1))])),
});
/** Bind the checked copy to its own update, destination and processor without storing a path. */
export function installFingerprint(
  copyId: string,
  from: string,
  to: string,
  destination: string,
  ...digests: string[]
): string {
  return createHash("sha256")
    .update(JSON.stringify([copyId, from, to, destination, process.arch, ...digests]))
    .digest("hex");
}

/** Read only the distribution's local configuration, with the updater's YAML parser. */
export async function packagedFeed(): Promise<Configuration> {
  const file = path.join(process.resourcesPath, "app-update.yml");
  const entry = await lstat(file);
  if (!entry.isFile() || entry.size > MAX_METADATA_BYTES || (await realpath(file)) !== file)
    throw new Error("The installation has no trusted update configuration.");
  const { parseUpdateInfo } = await import("electron-updater/out/providers/Provider.js");
  const raw = await readFile(file, "utf8");
  return configSchema.parse(parseUpdateInfo(raw, path.basename(file), pathToFileURL(file)));
}

/** On restore, independently resolve both versions instead of trusting a saved digest. */
export async function releaseDigests(
  feed: Configuration,
  format: Format,
  from: string,
  replacement: UpdateDownloadedEvent | string,
): Promise<{ previous: string; next: string }> {
  const version = typeof replacement === "string" ? replacement : replacement.version;
  const [previous, next] = await Promise.all([
    publishedDigest(feed, from, format),
    publishedDigest(feed, version, format),
  ]);
  if (typeof replacement !== "string" && (await selectedDigest(replacement, format)) !== next)
    throw new UnverifiedRelease("The staged installer changed after download.");
  return { previous, next };
}

/** A same-process cache hit may only have checked existence. Match the actual
 * downloaded name, including GitHub's space substitution, to one release asset. */
export async function checkDownload(event: UpdateDownloadedEvent): Promise<() => void> {
  const file = event.downloadedFile;
  try {
    if (
      !path.isAbsolute(file) ||
      file.startsWith("\\\\") ||
      path.basename(path.dirname(file)) !== "pending"
    )
      throw new Error("The download is outside the updater's pending folder.");
    const name = path.basename(file);
    const matches = event.files.filter(({ url }) => {
      const asset = new URL(url.replaceAll(" ", "-"), "https://github.com/");
      // A provider that resolves to an asset id uses the metadata basename.
      return (
        path.basename(decodeURIComponent(asset.pathname)) === name || path.basename(url) === name
      );
    });
    const [selected] = matches;
    if (!selected || matches.length !== 1)
      throw new Error("The downloaded file does not identify a single release asset.");
    return await checkArtifact(file, selected.sha512);
  } catch (failure) {
    if (failure instanceof UnverifiedRelease) throw failure;
    throw new UnverifiedRelease("The downloaded update could not be verified.", { cause: failure });
  }
}

/** Authenticate the bytes and return a final identity check for the handoff. */
export async function checkArtifact(file: string, digest: string): Promise<() => void> {
  const entry = await artifactEntry(file);
  const hash = createHash("sha512");
  const stream = createReadStream(file, { end: Number(entry.size) - 1 });
  for await (const chunk of stream) hash.update(chunk);
  if (hash.digest("base64") !== digest)
    throw new UnverifiedRelease("The installation does not match the published release.");
  return () => {
    const after = lstatSync(file, { bigint: true, throwIfNoEntry: false });
    if (
      !after?.isFile() ||
      after.nlink !== 1n ||
      entry.dev !== after.dev ||
      entry.ino !== after.ino ||
      entry.size !== after.size ||
      entry.mtimeNs !== after.mtimeNs ||
      entry.ctimeNs !== after.ctimeNs ||
      realpathSync.native(file) !== file
    )
      throw new UnverifiedRelease("The installation changed during verification.");
  };
}

/** Keep a private copy, using a filesystem clone when the volume supports it. */
export async function keepArtifact(
  source: string,
  copy: string,
  digest: string,
): Promise<() => void> {
  const root = path.dirname(copy);
  await artifactEntry(source);
  await mkdir(root, { mode: OWNER_ONLY_FOLDER_MODE });
  if (!readOwnedPath(root, "privateFolder") || (await realpath(root)) !== root)
    throw new Error("The recovery folder is unavailable.");
  await copyFile(source, copy, constants.COPYFILE_EXCL | constants.COPYFILE_FICLONE);
  await chmod(copy, 0o700);
  return checkRetainedArtifact(copy, digest);
}

/** The private folder protects an exchanged AppImage even when it retains mode 0755. */
export async function checkRetainedArtifact(copy: string, digest: string): Promise<() => void> {
  if (!readOwnedPath(path.dirname(copy), "privateFolder") || !readOwnedPath(copy, "executable"))
    throw new Error("The previous installation is unavailable.");
  return checkArtifact(copy, digest);
}

/** Remove only the private attempt's one file and its empty folder. */
export async function discardArtifact(copy: string): Promise<void> {
  const root = path.dirname(copy);
  if (!readOwnedPath(root, "privateFolder")) return;
  if ((await realpath(root)) !== root) throw new Error("The recovery directory moved.");
  if (readOwnedPath(copy, "executable")) await unlink(copy);
  await rmdir(root);
}

type Format = "exe" | "AppImage";

async function channelText(url: URL): Promise<string> {
  const signal = AbortSignal.timeout(10_000);
  const request = (address: URL) =>
    new Promise<IncomingMessage>((resolve, reject) => {
      get(address, { signal, agent: false, rejectUnauthorized: true }, resolve).once(
        "error",
        reject,
      );
    });
  let response = await request(url);
  if (response.statusCode === 302) {
    response.destroy();
    const location = new URL(response.headers.location ?? "");
    if (
      location.protocol !== "https:" ||
      location.username ||
      location.password ||
      !["release-assets.githubusercontent.com", "objects.githubusercontent.com"].includes(
        location.host,
      )
    )
      throw new Error("The release redirected outside its asset store.");
    response = await request(location);
  }
  if (response.statusCode !== 200) {
    response.destroy();
    throw new Error("The installed release's update information is unavailable.");
  }
  const chunks: Uint8Array[] = [];
  let size = 0;
  for await (const chunk of response) {
    if (!Buffer.isBuffer(chunk)) throw new Error("Invalid release data.");
    size += chunk.byteLength;
    if (size > MAX_METADATA_BYTES) throw new Error("The release information is too large.");
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString("utf8");
}

// Resolve an exact GitHub release. Looking up latest would authenticate the replacement.
async function publishedDigest(
  feed: Configuration,
  version: string,
  format: Format,
): Promise<string> {
  const prefix = feed.tagNamePrefix ?? (feed.vPrefixedTagName === false ? "" : "v");
  const channel = semver.prerelease(version)?.[0] ?? feed.channel ?? "latest";
  const suffix = format === "exe" ? "" : process.arch === "x64" ? "-linux" : "-linux-arm64";
  const name = String(channel) + suffix + ".yml";
  const tag = encodeURIComponent(prefix + version);
  const url = new URL(
    `https://github.com/${feed.owner}/${feed.repo}/releases/download/${tag}/${name}`,
  );
  const { parseUpdateInfo } = await import("electron-updater/out/providers/Provider.js");
  const info = parseUpdateInfo(await channelText(url), name, url);
  if (info.version !== version) throw new Error("The prior release version changed.");
  return selectedDigest(info, format);
}

// Use the updater's selection, refusing its fallback to a different format or processor.
async function selectedDigest(info: UpdateInfo, format: Format): Promise<string> {
  offeredRelease(info);
  if (
    (process.arch !== "x64" && process.arch !== "arm64") ||
    ("packages" in info && info.packages != null)
  )
    throw new Error("The release does not contain a supported full installer.");
  const { findFile, resolveFiles } = await import("electron-updater/out/providers/Provider.js");
  const selected = findFile(resolveFiles(info, new URL("https://github.com/")), format);
  const name = selected && decodeURIComponent(path.posix.basename(selected.url.pathname));
  const processor = name && /(?:^|[-_. ])(arm64|x64|ia32|armv7l)(?:[-_. ]|$)/iu.exec(name)?.[1];
  if (
    !selected ||
    !name ||
    !name.toLowerCase().endsWith("." + format.toLowerCase()) ||
    (processor && processor.toLowerCase() !== process.arch) ||
    selected.info.isAdminRightsRequired
  )
    throw new Error("The release does not match this installation.");
  return selected.info.sha512;
}

async function artifactEntry(file: string): Promise<BigIntStats> {
  const entry = await lstat(file, { bigint: true });
  if (
    !entry.isFile() ||
    entry.nlink !== 1n ||
    entry.size < 1n ||
    entry.size > BigInt(MAX_ARTIFACT_BYTES) ||
    (await realpath(file)) !== file
  )
    throw new Error("The installed update file is not a local regular file.");
  return entry;
}
