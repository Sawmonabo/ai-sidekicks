// A file belongs to the line until Send takes it. An add answers the session's entire staged
// set, so only files mapped to this pick's ids can join its line or its message.

import type {
  SessionAttachmentAddResponse,
  SessionAttachmentItem,
  SessionAttachmentRemoveRequest,
  SessionResourcePart,
  SessionAttachmentSummary,
  SessionAttachmentRefusalCause,
  SessionAttachmentRemoveResponse,
} from "@ai-sidekicks/contracts/session/draft";
import type { SessionMcpResource } from "@ai-sidekicks/contracts/session/controls/methods";
import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";
import { attachmentName } from "#renderer/lib/attachment-name.js";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";

import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatByteQuantity } from "#renderer/lib/wire/figures.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import type { FilePathRef } from "#shared/preload-api.js";
import type { ComposerHeldDraft } from "../held-draft/holder.js";
import { LatestPick, type PickCount } from "./pick-count.js";

/** One file offered for staging, backed by a native path token or the browser's own pick. */
export interface OfferedFile {
  readonly ref: FilePathRef | File | (() => Promise<FilePathRef>);
  readonly name: string;
  readonly sizeBytes: number;
}

/** One file of a pick that never reached the daemon, with why. */
export interface UnofferedFile {
  readonly name: string;
  readonly cause: StagingRefusalCause;
}

/** A picked file, held by token in a draft, or copying into its real session. */
export interface PendingCopy {
  readonly clientStagingId: string;
  readonly name: string;
  readonly sizeBytes: number | undefined;
  readonly source: () => Promise<PreparedFile>;
  readonly copy?: Promise<readonly CopyResult[]>;
  readonly cancel?: () => void;
  /** Resend only the unanswered add after the whole file has crossed the channel. */
  readonly upload?: Extract<StagingItem, { kind: "upload" }>;
  /** A retry shares the selected resource's order with its other failed contents. */
  readonly part?: SessionResourcePart;
  readonly siblings?: (ArtifactId | undefined)[];
  /** Name of the selected file when main holds its covered copy under an opaque name. */
  readonly fileName?: string;
}

/** The answer for one file. Only an unanswered add can be replayed under its original id. */
export type CopyResult =
  | { readonly status: "staged"; readonly file: SessionAttachmentSummary }
  | { readonly status: "failed"; readonly line: StagingRefusalLine; readonly retry: PendingCopy };

/**
 * Why one file was not staged: a session rule, the disk too full for it, other files still taking
 * the room, or the words the provider or main gave, a daemon refusal read as its code's words.
 */
export type StagingRefusalCause =
  | { readonly kind: "countLimit"; readonly limit: number }
  | { readonly kind: "folder" }
  | { readonly kind: "providerTakesNoFiles" }
  | { readonly kind: "cardWaiting" }
  | { readonly kind: "diskFull"; readonly fileBytes: number; readonly availableBytes: number }
  | { readonly kind: "stillCopying" }
  | { readonly kind: "ownWords"; readonly words: string };

/** One file that was not staged: its name, the cause, and whether it can retry. */
export interface StagingRefusalLine {
  readonly clientStagingId: string;
  readonly name: string;
  readonly cause: StagingRefusalCause;
  /** The file to copy again, present only for a copy that failed. */
  readonly retry: PendingCopy | undefined;
  readonly removing?: true;
  readonly retryRemoval?: () => void;
}

/** What the strip draws beside the staged files. */
export interface ComposerStagingSnapshot {
  readonly pending: readonly PendingCopy[];
  readonly refusals: readonly StagingRefusalLine[];
  /** The latest pick's count, present for a pick of several that was not taken whole. */
  readonly pickCount: PickCount | undefined;
  /** Why the system's file picker could not open or answer. */
  readonly pickerRefusal: ExtendedRefusal | undefined;
}

/** The session's staging calls and, on a browser, the transfer to that same session. */
export interface StagingCalls {
  readonly upload?: (file: File, id: string, signal: AbortSignal) => Promise<DaemonReply<string>>;
  readonly add: (
    items: readonly [StagingItem, ...StagingItem[]],
  ) => Promise<DaemonReply<SessionAttachmentAddResponse>>;
  readonly remove: (target: RemovalTarget) => Promise<DaemonReply<SessionAttachmentRemoveResponse>>;
}

/** Only local file paths need main's token. Resource addresses stay on the server. */
export type StagingItem =
  | ResourceItem
  | Extract<SessionAttachmentItem, { kind: "upload" }>
  | (Extract<SessionAttachmentItem, { kind: "file" }> & { path: FilePathRef });

type RemovalTarget = {
  [Kind in SessionAttachmentRemoveRequest["kind"]]: Omit<
    Extract<SessionAttachmentRemoveRequest, { kind: Kind }>,
    "sessionId"
  >;
}[SessionAttachmentRemoveRequest["kind"]];

type ResourceItem = Extract<SessionAttachmentItem, { kind: "mcpResource" }>;

/** Nothing copying and nothing refused. */
export const NOTHING_STAGING: ComposerStagingSnapshot = {
  pending: [],
  refusals: [],
  pickCount: undefined,
  pickerRefusal: undefined,
};

/** One session's file staging, publishing what is copying and what was refused. */
export class ComposerStaging {
  readonly #calls: StagingCalls | undefined;
  readonly #heldDraft: ComposerHeldDraft;
  readonly #newStagingId: () => string;
  readonly #changes = new Emitter<void>("composer staging");
  #snapshot: ComposerStagingSnapshot = NOTHING_STAGING;
  #latestPick: LatestPick | undefined;
  #picker: Promise<boolean> | undefined;
  #covering: Promise<boolean> | undefined;
  #destination: ComposerStaging | undefined;
  #discarded = false;
  readonly #resending = new Map<ArtifactId, MessageAttachmentSummary | undefined>();

  /** The composer also follows the held draft. Send or a refused removal can change
   * its chips without a staging call. Keep the snapshot stable for the same count. */
  public snapshot = (): ComposerStagingSnapshot => {
    const { pending, pickCount } = this.#snapshot;
    const count = this.#latestPick?.count(pending, this.#heldDraft.snapshot().extras.attachments);
    if (count?.attached !== pickCount?.attached || count?.offered !== pickCount?.offered) {
      this.#snapshot = { ...this.#snapshot, pickCount: count };
    }
    return this.#snapshot;
  };

  /** Watch the staging. */
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  public constructor(
    calls: StagingCalls | undefined,
    heldDraft: ComposerHeldDraft,
    newStagingId: () => string,
  ) {
    this.#calls = calls;
    this.#heldDraft = heldDraft;
    this.#newStagingId = newStagingId;
  }

  /** An edit uses the same session calls with a separate set of picks and refusals. */
  public forEdit(heldDraft: ComposerHeldDraft): ComposerStaging {
    return new ComposerStaging(this.#calls, heldDraft, this.#newStagingId);
  }

  /** The editor can change while the service is claiming a resend. Removing a chip must
   * leave the submitted bytes available until the service accepts or refuses that edit. */
  public holdResend(
    ids: readonly ArtifactId[],
    draft: ComposerStaging,
  ): (claimed: boolean) => void {
    for (const id of ids) this.#resending.set(id, undefined);
    return (claimed) => {
      if (!claimed) {
        for (const file of this.#resending.values()) {
          if (
            file &&
            !this.#heldDraft.hasAttachment(file.artifactId) &&
            !draft.#heldDraft.hasAttachment(file.artifactId)
          )
            draft.#remove(file);
        }
      }
      this.#resending.clear();
    };
  }

  /** The choice already in progress at Send, false if the picker failed to open or answer. */
  public get picking(): Promise<boolean> | undefined {
    return this.#covering ?? this.#picker;
  }

  /** Keep the native dialog with its draft even across a switch of views. */
  public choose(open: () => Promise<readonly OfferedFile[]>): void {
    if (this.picking !== undefined || this.#destination !== undefined || this.#discarded) {
      return;
    }
    this.#picker = this.#choose(open);
  }

  /** Transfer everything still in the draft. A clone may finish before a native dialog does. */
  public transferTo(destination: ComposerStaging, includeRefusals = true): void {
    if (this.#covering !== undefined) {
      // A clone can finish during a cover. Its composer must not start copying the original.
      const previous = destination.#latestPick;
      destination.#covering = this.#covering;
      void this.#covering.then(() => {
        destination.#covering = undefined;
        if (destination.#latestPick !== previous) this.#latestPick = undefined;
        this.transferTo(destination, includeRefusals);
      });
      return;
    }
    this.#destination = destination;
    const { refusals, pickerRefusal } = this.#snapshot;
    const pending = this.takePending();
    if (includeRefusals && this.#latestPick && (pending.length > 0 || refusals.length > 0)) {
      destination.#latestPick = this.#latestPick;
      this.#latestPick = undefined;
    }
    destination.restore(pending);
    if (includeRefusals && (refusals.length > 0 || pickerRefusal !== undefined)) {
      destination.#publish({
        ...destination.#snapshot,
        refusals: [
          ...new Map(
            [...destination.#snapshot.refusals, ...refusals].map((line) => [
              line.clientStagingId,
              line,
            ]),
          ).values(),
        ],
        pickerRefusal: pickerRefusal ?? destination.#snapshot.pickerRefusal,
      });
    }
    if (this.#picker !== undefined) {
      destination.#picker = this.#picker;
    }
  }

  /** Release only the edit's own copies, including a copy that finishes after Escape. */
  public discardEdit(originalIds: ReadonlySet<string>, draft: ComposerStaging): void {
    this.#discarded = true;
    this.#destination = draft;
    const remove = (file: MessageAttachmentSummary): void => {
      const { artifactId } = file;
      if (
        !originalIds.has(artifactId) &&
        !draft.#heldDraft.snapshot().extras.attachments?.includes(artifactId)
      ) {
        draft.#remove(file);
      }
    };
    for (const file of this.#heldDraft.snapshot().files) {
      remove(file);
    }
    for (const pick of this.takePending()) pick.cancel?.();
  }

  /** Read a resource on this session's working server through the same staging call as files. */
  public stageResource(serverName: ResourceItem["serverName"], resource: SessionMcpResource): void {
    if (this.#discarded) return;
    if (this.#destination) {
      this.#destination.stageResource(serverName, resource);
      return;
    }
    const { name, uri, size, origin } = resource;
    this.#stage(
      [
        {
          clientStagingId: this.#newStagingId(),
          name,
          sizeBytes: size,
          source: () =>
            Promise.resolve<PreparedFile>({
              status: "resource",
              serverName,
              uri,
              ...(origin ? { origin } : {}),
            }),
        },
      ],
      [],
    );
  }

  /**
   * Stage one pick: `files` go to the daemon and `unoffered` are named at once with
   * their causes. The refusal lines and the count an earlier pick left give way.
   */
  public stage(files: readonly OfferedFile[], unoffered: readonly UnofferedFile[] = []): void {
    if (this.#discarded) return;
    if (this.#destination !== undefined) {
      this.#destination.stage(files, unoffered);
      return;
    }
    if (files.length === 0 && unoffered.length === 0) return;
    const offerRefusals = unoffered.map((file) => ({
      clientStagingId: this.#newStagingId(),
      name: file.name,
      cause: file.cause,
      retry: undefined,
    }));
    this.#stage(
      files.map((file) => this.#pick(file)),
      offerRefusals,
      unoffered.length,
    );
  }

  /** Copy again the file a failed copy's refusal line names; the other lines stay. */
  public retry(clientStagingId: string): void {
    const line = this.#snapshot.refusals.find((each) => each.clientStagingId === clientStagingId);
    if (line?.retryRemoval) {
      this.#publish({
        ...this.#snapshot,
        refusals: this.#snapshot.refusals.filter((each) => each !== line),
      });
      line.retryRemoval();
      return;
    }
    if (line?.retry === undefined) {
      return;
    }
    this.#stage(
      [line.retry],
      this.#snapshot.refusals.filter((each) => each !== line),
    );
  }

  /** Transfer the picks to the pressed row. No completion can write them to the next line. */
  public takePending(): readonly PendingCopy[] {
    const { pending } = this.#snapshot;
    if (pending.length > 0) this.#publish({ ...this.#snapshot, pending: [] });
    return pending;
  }

  /** Follow files taken by Send in case the row returns to the draft. */
  public settledOnRow(id: string, parts: readonly CopyResult[]): void {
    this.#latestPick?.settled(id, parts.map(rowFile));
  }

  /** Put picked files back ahead of later picks, copying when a session is available. */
  public restore(files: readonly PendingCopy[]): void {
    if (this.#destination !== undefined) {
      this.#destination.restore(files);
    } else if (files.length > 0) {
      this.#stage(files, this.#snapshot.refusals, 0, true);
    }
  }

  /** A press of Send during the rewrite waits for the new copy or stops on failure. */
  public async cover(update: () => Promise<void>): Promise<void> {
    if (this.#resending.size > 0) throw new Error("Wait for the edit to finish sending");
    if (this.picking || this.#destination || this.#discarded)
      throw new Error("File is no longer staged");
    const saving = update();
    this.#covering = saving.then(
      () => true,
      () => false,
    );
    try {
      await saving;
    } finally {
      this.#covering = undefined;
    }
  }

  /** Replace a pick in place. A retry of this copy must keep the same token and display name. */
  public replacePick(pick: PendingCopy, ref: FilePathRef | File, sizeBytes: number): PendingCopy {
    const replacement = {
      ...this.#pick({ ref, name: pick.name, sizeBytes }),
      fileName: pick.name,
    };
    this.#latestPick?.prepared(pick.clientStagingId, replacement.clientStagingId);
    this.#publish({
      ...this.#snapshot,
      pending: this.#snapshot.pending.map((each) => (each === pick ? replacement : each)),
    });
    return replacement;
  }

  /** A draft subscription may have landed the same replacement before the cover reply. */
  public replaceFile(previous: ArtifactId, replacement: SessionAttachmentSummary): void {
    const { extras, files } = this.#heldDraft.snapshot();
    this.#setRemoval({ kind: "staged", artifactId: previous });
    const replaced = this.#latestPick?.replace(previous, replacement.artifactId);
    if (!extras.attachments?.includes(previous)) {
      if (replaced) this.#publish(this.#snapshot);
      return;
    }
    const attachments = [
      ...new Set(extras.attachments.map((id) => (id === previous ? replacement.artifactId : id))),
    ];
    const summaries = new Map(files.map((file) => [file.artifactId, file]));
    summaries.set(replacement.artifactId, replacement);
    this.#heldDraft.replaceExtras(
      { ...extras, attachments },
      attachments.flatMap((id) => summaries.get(id) ?? []),
    );
    this.#heldDraft.saveNow();
  }

  /** Only the line that still owns this pick may cancel it. Send takes ownership synchronously. */
  public discard(clientStagingId: string): void {
    const pick = this.#snapshot.pending.find((each) => each.clientStagingId === clientStagingId);
    if (!pick) return;
    pick.cancel?.();
    this.#latestPick?.discard(clientStagingId);
    this.#publish({
      ...this.#snapshot,
      pending: this.#snapshot.pending.filter((each) => each !== pick),
    });
  }

  /** Remove only this file. Other messages can still own files from the same staged set. */
  public unstage(artifactId: ArtifactId, belongsToQueue: boolean): void {
    const file = this.#heldDraft.snapshot().files.find((each) => each.artifactId === artifactId);
    if (this.#calls === undefined || !this.#heldDraft.hasAttachment(artifactId)) {
      return;
    }
    const mayHaveSent = this.#heldDraft.removeFile(artifactId);
    // Until the file read identifies the owner, remove only the draft reference.
    if (file === undefined) return;
    if (!belongsToQueue && this.#resending.has(artifactId)) {
      this.#resending.set(artifactId, file);
      return;
    }
    if (belongsToQueue) {
      this.#setRemoval({ kind: "staged", artifactId });
      return;
    }
    // Retry the removal separately if a lost send reply left ownership uncertain.
    this.#remove(file, mayHaveSent ? undefined : () => this.#heldDraft.addFiles([file]));
  }

  /** Start just the copies that do not already have an outstanding request. */
  public copy(files: readonly PendingCopy[]): readonly PendingCopy[] {
    const missing = files.filter((file) => file.copy === undefined);
    if (this.#calls === undefined || missing.length === 0) return files;
    const controllers = new Map(missing.map((file) => [file, new AbortController()]));
    const results = this.#add(this.#calls, controllers);
    return files.map((file) =>
      file.copy === undefined
        ? {
            ...file,
            cancel: () => controllers.get(file)!.abort(),
            copy: results.then((byId) => byId.get(file.clientStagingId)!),
          }
        : file,
    );
  }

  async #choose(open: () => Promise<readonly OfferedFile[]>): Promise<boolean> {
    try {
      const files = await open();
      this.stage(files);
      return true;
    } catch (rejection) {
      const destination = this.#destination ?? this;
      if (!this.#discarded) {
        destination.#publish({
          ...destination.#snapshot,
          pickerRefusal: coerceToRefusal(rejection, "composer-staging", "files-not-picked"),
        });
      }
      return false;
    } finally {
      const destination = this.#destination;
      if (destination !== undefined && destination.#picker === this.#picker) {
        destination.#picker = undefined;
      }
      this.#picker = undefined;
    }
  }

  #remove(file: MessageAttachmentSummary, restore?: () => void): void {
    this.#withdraw({ kind: "staged", artifactId: file.artifactId }, attachmentName(file), restore);
  }

  #setRemoval(target: RemovalTarget, failure?: Omit<StagingRefusalLine, "clientStagingId">): void {
    const key = removalKey(target);
    const refusals = this.#snapshot.refusals.filter((line) => line.clientStagingId !== key);
    if (failure) refusals.push({ ...failure, clientStagingId: key });
    else if (refusals.length === this.#snapshot.refusals.length) return;
    this.#publish({ ...this.#snapshot, refusals });
  }

  #withdraw(target: RemovalTarget, name: string, restore?: () => void): void {
    void this.#calls?.remove(target).then((reply) => {
      const destination = this.#destination ?? this;
      if (reply.status !== "refused") {
        destination.#setRemoval(target);
        return;
      }
      const putBack = destination === this ? restore : undefined;
      putBack?.();
      destination.#setRemoval(target, {
        name,
        cause: refusalOf(reply.refusal),
        retry: undefined,
        removing: true,
        ...(putBack === undefined
          ? { retryRemoval: () => destination.#withdraw(target, name) }
          : {}),
      });
    });
  }

  #pick(file: OfferedFile): PendingCopy {
    return {
      clientStagingId: this.#newStagingId(),
      name: file.name,
      sizeBytes: file.sizeBytes,
      source: prepareOnce(file),
    };
  }

  #stage(
    files: readonly PendingCopy[],
    refusals: readonly StagingRefusalLine[],
    unoffered = 0,
    prepend = false,
  ): void {
    // Files returned ahead of a later pick still belong to their original pick.
    if (!prepend || !this.#latestPick) this.#latestPick = new LatestPick(files, unoffered);
    const picks = this.copy(files);
    const pending = this.#snapshot.pending;
    this.#publish({
      pending: prepend ? [...picks, ...pending] : [...pending, ...picks],
      refusals,
      pickerRefusal: undefined,
    });
    if (picks.length === 0) return;
    void Promise.all(
      picks.map(
        (pick) =>
          pick.copy ??
          pick
            .source()
            .then((source) =>
              source.status === "refused"
                ? [this.#failed(pick, source.cause, source.file)]
                : undefined,
            ),
      ),
    ).then((results) => {
      const active = new Set(this.#snapshot.pending);
      const done = new Set<PendingCopy>();
      const failed: StagingRefusalLine[] = [];
      const added: SessionAttachmentSummary[] = [];
      let prepared = false;
      picks.forEach((pick, index) => {
        if (!active.has(pick)) return;
        const result = results[index];
        if (result === undefined) {
          // Before the first send a prepared chip stays pending until it has a session.
          this.#latestPick?.prepared(pick.clientStagingId);
          prepared = true;
          return;
        }
        done.add(pick);
        const before = added.length;
        for (const part of result) {
          if (part.status === "failed") failed.push(part.line);
          else added.push(part.file);
        }
        this.#latestPick?.settled(pick.clientStagingId, added.slice(before), result.length);
      });
      if (done.size === 0 && !prepared) return;
      this.#publish({
        ...this.#snapshot,
        pending: this.#snapshot.pending.filter((pick) => !done.has(pick)),
        refusals: [...this.#snapshot.refusals, ...failed],
      });
      this.#heldDraft.addFiles(
        added,
        prepend,
        picks.flatMap((pick) => (pick.siblings ? [pick.siblings] : [])),
      );
    });
  }

  async #add(
    calls: StagingCalls,
    controllers: ReadonlyMap<PendingCopy, AbortController>,
  ): Promise<Map<string, readonly CopyResult[]>> {
    const files = [...controllers.keys()];
    const results = new Map<string, CopyResult[]>();
    const prepared = await Promise.all(files.map((file) => file.source()));
    const batch = new Map<PendingCopy, StagingItem>();
    const send = async (): Promise<void> => {
      const active = [...batch].filter(([file]) => !controllers.get(file)!.signal.aborted);
      batch.clear();
      const [first, ...rest] = active.map(([, item]) => item);
      if (first === undefined) return;
      const reply = await calls.add([first, ...rest]);
      const offered = active.flatMap(([file, item]) => {
        if (controllers.get(file)!.signal.aborted) return [];
        return [item.kind === "upload" ? { ...file, upload: item } : file];
      });
      this.#record(reply, offered, results);
    };
    for (const [index, file] of files.entries()) {
      const source = prepared[index]!;
      const { clientStagingId, name } = file;
      const { signal } = controllers.get(file)!;
      if (signal.aborted) {
        results.set(clientStagingId, []);
      } else if (source.status === "refused") {
        results.set(clientStagingId, [this.#failed(file, source.cause, source.file)]);
      } else {
        let item: StagingItem;
        if (source.status === "resource") {
          item = {
            kind: "mcpResource",
            clientStagingId,
            serverName: source.serverName,
            uri: source.uri,
            ...(source.origin ? { origin: source.origin } : {}),
            ...(file.part ? { part: file.part } : {}),
          };
        } else if (typeof source.ref === "string") {
          item = {
            kind: "file",
            clientStagingId,
            path: source.ref,
            ...(file.fileName === undefined ? {} : { fileName: file.fileName }),
          };
        } else {
          // Finish one upload before opening the next so even a large selection
          // takes one reservation and preserves order with the native batch.
          await send();
          if (!calls.upload) {
            results.set(clientStagingId, [this.#missing(file)]);
            continue;
          }
          if (file.upload) item = file.upload;
          else {
            const received = await calls.upload(source.ref, clientStagingId, signal);
            if (received.status === "refused") {
              results.set(
                clientStagingId,
                signal.aborted
                  ? []
                  : [this.#failed(file, refusalOf(received.refusal), undefined, true)],
              );
              continue;
            }
            item = {
              kind: "upload",
              clientStagingId,
              fileName: file.name,
              ingestId: received.value,
            };
          }
          if (signal.aborted) {
            this.#withdraw({ kind: "pending", clientStagingId }, name);
            results.set(clientStagingId, []);
            continue;
          }
        }
        signal.addEventListener(
          "abort",
          () => this.#withdraw({ kind: "pending", clientStagingId }, name),
          { once: true },
        );
        batch.set(file, item);
        results.set(clientStagingId, []);
        if (item.kind === "upload") await send();
      }
    }
    await send();
    return results;
  }

  #record(
    reply: DaemonReply<SessionAttachmentAddResponse>,
    active: readonly PendingCopy[],
    results: Map<string, CopyResult[]>,
  ): void {
    if (reply.status === "refused") {
      for (const pick of active)
        results.set(pick.clientStagingId, [this.#failed(pick, refusalOf(reply.refusal))]);
      return;
    }
    const { staged, refused, attachments } = reply.value;
    const summaries = new Map(attachments.map((file) => [file.artifactId, file]));
    const picks = new Map(active.map((pick) => [pick.clientStagingId, pick]));
    for (const { clientStagingId, artifactId } of staged) {
      const file = summaries.get(artifactId);
      const pick = picks.get(clientStagingId);
      if (!pick) continue;
      results.get(clientStagingId)!.push(file ? { status: "staged", file } : this.#missing(pick));
    }
    const groups = new Map<string, (ArtifactId | undefined)[]>();
    for (const { clientStagingId, name, cause, part } of refused) {
      const pick = picks.get(clientStagingId);
      if (!pick) continue;
      const parts = results.get(clientStagingId)!;
      const sizeBytes = part?.sizeBytes ?? pick.sizeBytes;
      let next = { ...pick, name, sizeBytes };
      if (part) {
        const siblings = pick.siblings ?? groups.get(clientStagingId) ?? [];
        groups.set(clientStagingId, siblings);
        next = { ...next, part, siblings };
      }
      const failure = this.#failed(
        next,
        causeOf(cause, sizeBytes),
        undefined,
        true,
        isCopyFailure(cause),
      );
      parts.splice(part?.index ?? parts.length, 0, failure);
    }
    for (const pick of active) {
      const parts = results.get(pick.clientStagingId)!;
      if (parts.length === 0) parts.push(this.#missing(pick));
      const siblings = pick.siblings ?? groups.get(pick.clientStagingId);
      if (siblings)
        parts.forEach((result, index) => {
          if (result.status === "staged")
            siblings[pick.part?.index ?? index] = result.file.artifactId;
        });
    }
  }

  #missing(pick: PendingCopy): Extract<CopyResult, { status: "failed" }> {
    // Never retry the entire resource under a fresh id when a staged artifact went away.
    return this.#failed(
      pick,
      { kind: "ownWords", words: "File no longer staged" },
      undefined,
      false,
      false,
    );
  }

  #failed(
    pick: PendingCopy,
    cause: StagingRefusalCause,
    file?: OfferedFile,
    wasAnswered = false,
    offerRetry = true,
  ): Extract<CopyResult, { status: "failed" }> {
    const { clientStagingId, name, sizeBytes, source, part, siblings } = pick;
    const retry =
      file === undefined
        ? {
            clientStagingId: wasAnswered ? this.#newStagingId() : clientStagingId,
            name,
            sizeBytes,
            source,
            ...(!wasAnswered && pick.upload ? { upload: pick.upload } : {}),
            ...(part ? { part } : {}),
            ...(siblings ? { siblings } : {}),
            ...(pick.fileName === undefined ? {} : { fileName: pick.fileName }),
          }
        : this.#pick(file);
    return {
      status: "failed",
      line: {
        clientStagingId:
          part === undefined ? clientStagingId : clientStagingId + "-" + String(part.index),
        name,
        cause,
        retry: offerRetry ? retry : undefined,
      },
      retry,
    };
  }

  #publish(snapshot: Omit<ComposerStagingSnapshot, "pickCount">): void {
    this.#snapshot = { ...snapshot, pickCount: undefined };
    this.#changes.emit();
  }
}

/** What a pressed row keeps through a retry or an edit. */
export function rowFile(part: CopyResult): SessionAttachmentSummary | PendingCopy {
  return part.status === "staged" ? part.file : part.retry;
}

/**
 * The cause after `·` on a refusal line. A provider that takes no files is named by
 * `providerName`, the name the service's provider list gives the session's provider.
 */
export function stagingRefusalWords(
  cause: StagingRefusalCause,
  providerName: string | undefined,
): string {
  switch (cause.kind) {
    case "countLimit":
      return `Limit is ${String(cause.limit)} ${cause.limit === 1 ? "file" : "files"}`;
    case "folder":
      return "Folder: mention it with @";
    case "providerTakesNoFiles":
      return `${providerName ?? "Provider"} takes no files`;
    case "cardWaiting":
      return "Answer the card above first";
    case "diskFull":
      return (
        `${formatByteQuantity(cause.fileBytes).text}; ` +
        `disk has ${formatByteQuantity(cause.availableBytes).text} free`
      );
    case "stillCopying":
      return "Still copying other files";
    case "ownWords":
      return cause.words;
  }
}

/** The daemon's cause as the line words it; a count refusal carries the message's file limit. */
function causeOf(
  cause: SessionAttachmentRefusalCause,
  fileBytes: number | undefined,
): StagingRefusalCause {
  switch (cause.code) {
    case "artifact.tooLarge":
      return fileBytes === undefined
        ? {
            kind: "ownWords",
            words: "Disk has " + formatByteQuantity(cause.availableBytes).text + " free",
          }
        : { kind: "diskFull", fileBytes, availableBytes: cause.availableBytes };
    case "artifact.ingest.capacityExhausted":
      return { kind: "stillCopying" };
    case "session.attachment.refused":
      switch (cause.reason) {
        case "countLimit":
          return { kind: "countLimit", limit: cause.limit };
        case "folder":
          return { kind: "folder" };
        case "providerTakesNoAttachments":
          return { kind: "providerTakesNoFiles" };
        case "cardWaiting":
          return { kind: "cardWaiting" };
        case "providerRefused":
          return { kind: "ownWords", words: cause.providerMessage };
        case "copyFailed":
          return { kind: "ownWords", words: cause.detail };
      }
  }
}

// Artifact ids and pending ids can have the same text. Neither is a copy refusal.
function removalKey(target: RemovalTarget): string {
  return structuralKey([
    target.kind,
    target.kind === "staged" ? target.artifactId : target.clientStagingId,
  ]);
}

function isCopyFailure(cause: SessionAttachmentRefusalCause): boolean {
  return "reason" in cause && cause.reason === "copyFailed";
}

type PreparedFile =
  | ({ readonly status: "resource" } & Pick<ResourceItem, "uri" | "serverName" | "origin">)
  | { readonly status: "ready"; readonly ref: FilePathRef | File }
  | { readonly status: "refused"; readonly cause: StagingRefusalCause; readonly file: OfferedFile };

// A failed token request must wait for Retry before it calls main again.
function prepareOnce(file: OfferedFile): () => Promise<PreparedFile> {
  // Once main has the token, a pasted file's bytes need not stay alive in the draft.
  let source: OfferedFile | Promise<PreparedFile> = file;
  return () => {
    if ("ref" in source) {
      source = prepare(source);
    }
    return source;
  };
}

async function prepare(file: OfferedFile): Promise<PreparedFile> {
  try {
    return { status: "ready", ref: typeof file.ref === "function" ? await file.ref() : file.ref };
  } catch (rejection) {
    return {
      status: "refused",
      cause: refusalOf(coerceToRefusal(rejection, "composer-staging", "file-not-offered")),
      file,
    };
  }
}

function refusalOf(refusal: ExtendedRefusal): StagingRefusalCause {
  return {
    kind: "ownWords",
    words: refusalCause(refusal.code, refusal.reason, refusal.detail),
  };
}
