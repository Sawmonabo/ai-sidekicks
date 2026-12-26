import type { KoffiFunc } from "koffi";
import { bindWindowOrder, type FrontmostWindow } from "./bind.js";

interface Cookie {
  readonly sequence: number;
}

interface Tree {
  readonly parent: number;
  readonly children: Uint32Array;
}

// Bound each sample even if the window manager keeps reparenting clients.
const MAX_NODES = 256;
const MAX_DEPTH = 16;
const LOOKUP_TIMEOUT_MS = 500;
const MAP_STATE_VIEWABLE = 2;
// xcb_get_window_attributes_reply_t.map_state in the X11 protocol.
const MAP_STATE_OFFSET = 26;

type Query = [connection: bigint, window: number];
type Reply = [connection: bigint, request: Cookie, error: null];

/** Follow viewable X11 clients up through any window-manager frames and read their stacking order. */
export const frontmostWindow: FrontmostWindow = bindWindowOrder(
  ({ load, struct, decode, free }) => {
    const xcb = load("libxcb.so.1");
    const connect = offThread<[null, null], bigint>(
      xcb.func("void *xcb_connect(const char *, int *)"),
    );
    const failed: (connection: bigint) => number = xcb.func("int xcb_connection_has_error(void *)");
    const disconnect = offThread<[bigint], void>(xcb.func("void xcb_disconnect(void *)"));
    const cookie = struct({ sequence: "unsigned int" });
    const query = offThread<Query, Cookie>(
      xcb.func("xcb_query_tree", cookie, ["void *", "uint32_t"]),
    );
    const reply = offThread<Reply, bigint | null>(
      xcb.func("xcb_query_tree_reply", "void *", ["void *", cookie, "void **"]),
    );
    const attributes = offThread<Query, Cookie>(
      xcb.func("xcb_get_window_attributes", cookie, ["void *", "uint32_t"]),
    );
    const attributeReply = offThread<Reply, bigint | null>(
      xcb.func("xcb_get_window_attributes_reply", "void *", ["void *", cookie, "void **"]),
    );
    const children: (reply: bigint) => bigint = xcb.func(
      "uint32_t *xcb_query_tree_children(void *)",
    );
    const header = struct({
      type: "uint8_t",
      padding: "uint8_t",
      sequence: "uint16_t",
      length: "uint32_t",
      root: "uint32_t",
      parent: "uint32_t",
      count: "uint16_t",
    });

    async function readTree(connection: bigint, request: Cookie): Promise<Tree> {
      const pointer = await reply(connection, request, null);
      if (!pointer) throw new Error("Missing window tree.");
      try {
        // QueryTree's payload length counts 32-bit words, one per child XID.
        const { parent, count, length } = decode(pointer, header) as {
          parent: number;
          count: number;
          length: number;
        };
        if (count !== length) throw new Error("Invalid window tree.");
        return {
          parent,
          children: count
            ? (decode(children(pointer), "uint32_t", count) as Uint32Array)
            : new Uint32Array(),
        };
      } finally {
        free(pointer);
      }
    }

    async function lookup(
      candidates: ReadonlySet<number>,
      signal: AbortSignal,
    ): Promise<number | null> {
      if (candidates.size > MAX_NODES) throw new Error("Too many windows.");
      const connection = await connect(null, null);
      try {
        signal.throwIfAborted();
        if (failed(connection)) throw new Error("Cannot reach the display.");
        const pending = new Map<number, Cookie>();
        for (const id of candidates) {
          signal.throwIfAborted();
          pending.set(id, await attributes(connection, id));
        }
        const visible = new Set<number>();
        for (const [id, request] of pending) {
          signal.throwIfAborted();
          const pointer = await attributeReply(connection, request, null);
          if (!pointer) throw new Error("Missing window attributes.");
          try {
            if (decode(pointer, MAP_STATE_OFFSET, "uint8_t") === MAP_STATE_VIEWABLE)
              visible.add(id);
          } finally {
            free(pointer);
          }
        }
        if (visible.size <= 1) return visible.values().next().value ?? null;
        const tree = new Map<number, Tree>();
        let layer = visible;
        let root: number | undefined;
        for (let depth = 0; layer.size; depth += 1) {
          if (depth >= MAX_DEPTH || tree.size + layer.size > MAX_NODES)
            throw new Error("Window tree too large.");
          // Pipeline each layer so the candidates share a round trip.
          pending.clear();
          for (const id of layer) {
            signal.throwIfAborted();
            pending.set(id, await query(connection, id));
          }
          layer = new Set();
          for (const [id, request] of pending) {
            signal.throwIfAborted();
            const node = await readTree(connection, request);
            tree.set(id, node);
            if (node.parent === 0) {
              if (root !== undefined && root !== id) throw new Error("Multiple window roots.");
              root = id;
            } else if (!tree.has(node.parent)) {
              layer.add(node.parent);
            }
          }
        }
        // Reject a snapshot split by a reparent instead of silently skipping a candidate.
        for (const [id, { parent }] of tree) {
          if (parent && !tree.get(parent)?.children.includes(id))
            throw new Error("Window parent changed.");
        }
        // QueryTree returns siblings bottom first. Only follow branches containing a candidate.
        let current = root;
        while (current !== undefined && !visible.has(current)) {
          const node = tree.get(current);
          tree.delete(current);
          current = node?.children.findLast((id) => tree.has(id));
        }
        if (current === undefined) throw new Error("Missing window root.");
        return current;
      } finally {
        await disconnect(connection);
      }
    }

    // A timed-out native call can still return. Its owner alone frees the reply and
    // disconnects. Keep the slot occupied until then so a stalled display cannot queue work.
    let busy = false;
    return async (candidates) => {
      if (busy) throw new Error("The display is still busy.");
      busy = true;
      const controller = new AbortController();
      const timeout = setTimeout(() => controller.abort(), LOOKUP_TIMEOUT_MS);
      try {
        return await Promise.race([
          lookup(candidates, controller.signal).finally(() => {
            busy = false;
          }),
          new Promise<never>((_, reject) => {
            controller.signal.addEventListener(
              "abort",
              () => reject(new Error("Display lookup timed out.")),
              { once: true },
            );
          }),
        ]);
      } finally {
        clearTimeout(timeout);
      }
    };
  },
);

// XCB may wait on the display even when opening or flushing a connection.
function offThread<Args extends unknown[], Result>(
  call: Pick<KoffiFunc<(...args: Args) => Result>, "async">,
): (...args: Args) => Promise<Result> {
  return (...args) =>
    new Promise<Result>((resolve, reject) => {
      call.async(...args, (error: unknown, result: Result) => {
        if (error) reject(error);
        else resolve(result);
      });
    });
}
