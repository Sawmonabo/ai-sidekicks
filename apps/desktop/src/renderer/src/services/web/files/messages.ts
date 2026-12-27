/** One write may be outstanding. The sender waits for the worker before taking another part. */
export type DiskRequest =
  | { readonly kind: "open"; readonly file: FileSystemFileHandle }
  | { readonly kind: "write"; readonly bytes: Uint8Array<ArrayBuffer> }
  | { readonly kind: "finish" }
  | { readonly kind: "discard" };

/** Finish replies only after closing the synchronous access handle. */
export type DiskReply = { readonly ok: true } | { readonly ok: false };
