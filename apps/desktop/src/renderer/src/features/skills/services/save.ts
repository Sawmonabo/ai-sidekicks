import { MAX_MESSAGE_BYTES } from "@ai-sidekicks/contracts/jsonrpc/framing";
import { JSON_RPC_ID_MAX_BYTES } from "@ai-sidekicks/contracts/jsonrpc/message";
import type {
  SkillCreateRequest,
  SkillEntryResponse,
  SkillFileChange,
  SkillUpdateRequest,
  SkillScanRequest,
  SkillScanResponse,
} from "@ai-sidekicks/contracts/skill";

import { refuse } from "#renderer/lib/refusal/contract.js";
import { SKILL_ENTRY_PATH } from "#renderer/lib/skill-entry.js";
import { measureUtf8ByteLength } from "#renderer/lib/text/utf8-byte-length.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

import type { FolderDraft } from "../editor/draft.js";

/** Send one whole save, omitting unchanged bodies even when a file moved or was read in part. */
export async function saveFolder(
  bridge: PlatformBridge,
  draft: FolderDraft,
  createKey: () => string,
): Promise<DaemonReply<SkillEntryResponse>> {
  const { base, name, description, icon, projectId, availabilityChanges } = draft;
  if (base === undefined) {
    const body = draft.files.find((file) => file.path === SKILL_ENTRY_PATH)?.edit?.text;
    const others = draft.files.filter((file) => file.path !== SKILL_ENTRY_PATH);
    const request: SkillCreateRequest = {
      clientIdempotencyKey: createKey(),
      name,
      icon,
      availabilityChanges,
      body: body ?? "",
      description: heldIdAsWireId<SkillCreateRequest["description"]>(description),
      files: others.map((file) => ({ path: file.path, content: file.edit?.text ?? "" })),
      ...(projectId === undefined ? { scope: "global" } : { scope: "project", projectId }),
    };
    if (exceedsFrame("skill.create", request)) return tooLarge();
    return callDaemon(bridge, "skill.create", request);
  }
  const request: SkillUpdateRequest = {
    skillId: base.skillId,
    expectedRevision: base.folderRevision,
    ...(name === base.name ? {} : { name }),
    description,
    icon,
    availabilityChanges,
    ...folderEdits(draft),
  };
  if (exceedsFrame("skill.update", request)) return tooLarge();
  return callDaemon(bridge, "skill.update", request);
}

/** Ask for warnings with the same edits as Save, keeping unchanged bytes on their owning disk. */
export function scanFolder(
  bridge: PlatformBridge,
  target: Pick<SkillScanRequest, "skillId" | "expectedRevision" | "provider">,
  draft: FolderDraft | undefined,
  signal: AbortSignal,
): Promise<DaemonReply<SkillScanResponse>> {
  const request: SkillScanRequest = {
    ...target,
    ...(draft === undefined ? { files: [], removedPaths: [] } : folderEdits(draft)),
    ...(draft !== undefined && draft.description !== (draft.base?.description ?? "")
      ? { description: draft.description }
      : {}),
  };
  if (draft !== undefined && exceedsFrame("skill.scan", request))
    return Promise.resolve({
      status: "refused",
      refusal: refuse("skills", "scan-too-large", "These edits are too large to check together."),
    });
  return callDaemon(bridge, "skill.scan", request, { signal });
}

function folderEdits(
  draft: FolderDraft,
): Pick<SkillUpdateRequest, "files" | "removedPaths" | "body"> {
  const files: SkillFileChange[] = [];
  let body: string | undefined;
  for (const { originalPath, path, edit } of draft.files) {
    if (path === SKILL_ENTRY_PATH) {
      body = edit?.text;
      continue;
    }
    if (originalPath !== undefined && originalPath !== path) {
      files.push({
        path,
        renamedFrom: originalPath,
        ...(edit === undefined ? {} : { content: edit.text }),
      });
    } else if (originalPath === undefined || edit !== undefined) {
      files.push({ path, content: edit?.text ?? "" });
    }
  }
  return { files, ...(body === undefined ? {} : { body }), removedPaths: draft.removedPaths };
}

function exceedsFrame(
  method: string,
  params: SkillUpdateRequest | SkillCreateRequest | SkillScanRequest,
): boolean {
  const message = JSON.stringify({ jsonrpc: "2.0", id: "", method, params });
  return measureUtf8ByteLength(message) + JSON_RPC_ID_MAX_BYTES > MAX_MESSAGE_BYTES;
}

function tooLarge(): DaemonReply<SkillEntryResponse> {
  return {
    status: "refused",
    refusal: refuse(
      "skills",
      "save-too-large",
      "These edits are too large for one save. Save fewer changes together.",
    ),
  };
}
