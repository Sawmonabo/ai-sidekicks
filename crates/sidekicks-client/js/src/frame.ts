// A channel carries exactly one complete lane frame or cut-over per sealed message.
// Lane admission, credit accounting and message assembly belong above the channel.
import { CHANNEL_CUT_OVER } from "@ai-sidekicks/contracts/channel";
import {
  ABORT_KIND,
  CLOSE_FLAG,
  CREDIT_KIND,
  DATA_KIND,
  END_FLAG,
  FRAME_HEADER_BYTES,
  MAX_CHUNK_BYTES,
} from "@ai-sidekicks/contracts/jsonrpc/framing";

import { ChannelError, type Bytes } from "./cipher.js";

/** The typed data and control frames available once both keys have been authenticated. */
export type ChannelFrame =
  | { kind: "data"; lane: number; isEnd: boolean; closesLane: boolean; body: Bytes }
  | { kind: "credit"; lane: number; granted: number }
  | { kind: "abort"; lane: number; closesLane: boolean }
  | { kind: "cutOver" };

/** Build one whole big-endian frame within the transport limit. */
export function encode(frame: ChannelFrame): Bytes {
  if (frame.kind === "cutOver") return Uint8Array.of(CHANNEL_CUT_OVER);
  const length = frame.kind === "data" ? frame.body.length : 0;
  if (length > MAX_CHUNK_BYTES) throw new ChannelError();
  const message = new Uint8Array(FRAME_HEADER_BYTES + length);
  const header = new DataView(message.buffer);
  header.setUint32(2, word(frame.lane));
  const closes = frame.kind !== "credit" && frame.closesLane;
  if (closes && frame.lane === 0) throw new ChannelError();
  const flags = closes ? CLOSE_FLAG : 0;
  switch (frame.kind) {
    case "data":
      message[0] = DATA_KIND;
      message[1] = flags | (frame.isEnd ? END_FLAG : 0);
      header.setUint32(6, length);
      message.set(frame.body, FRAME_HEADER_BYTES);
      break;
    case "credit":
      message[0] = CREDIT_KIND;
      header.setUint32(6, word(frame.granted));
      break;
    case "abort":
      message[0] = ABORT_KIND;
      message[1] = flags;
      break;
    default:
      throw new ChannelError();
  }
  return message;
}

/** Accept exactly one complete lane frame or one cut-over, with no trailing bytes. */
export function decode(message: Bytes): ChannelFrame {
  if (message.length === 1 && message[0] === CHANNEL_CUT_OVER) return { kind: "cutOver" };
  if (message.length < FRAME_HEADER_BYTES) throw new ChannelError();
  const header = new DataView(message.buffer, message.byteOffset, FRAME_HEADER_BYTES);
  const flags = header.getUint8(1);
  const lane = header.getUint32(2);
  const length = header.getUint32(6);
  const closesLane = (flags & CLOSE_FLAG) !== 0;
  if (closesLane && lane === 0) throw new ChannelError();
  const body = message.subarray(FRAME_HEADER_BYTES);
  switch (header.getUint8(0)) {
    case DATA_KIND:
      if (
        (flags & ~(END_FLAG | CLOSE_FLAG)) !== 0 ||
        length > MAX_CHUNK_BYTES ||
        body.length !== length
      )
        throw new ChannelError();
      return { kind: "data", lane, isEnd: (flags & END_FLAG) !== 0, closesLane, body };
    case CREDIT_KIND:
      if (flags !== 0 || body.length !== 0) throw new ChannelError();
      return { kind: "credit", lane, granted: length };
    case ABORT_KIND:
      if ((flags & ~CLOSE_FLAG) !== 0 || length !== 0 || body.length !== 0)
        throw new ChannelError();
      return { kind: "abort", lane, closesLane };
    default:
      throw new ChannelError();
  }
}

// DataView silently truncates numbers outside the wire's unsigned 32-bit fields.
function word(value: number): number {
  if (!Number.isInteger(value) || value < 0 || value > 0xffff_ffff) throw new ChannelError();
  return value;
}
