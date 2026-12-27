import { formatLinkDigits } from "#renderer/lib/wire/figures.js";

// Account protocols distinguish padded public keys from unpadded WebAuthn and DPoP fields.
export function base64(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes));
}

export function urlText(bytes: Uint8Array): string {
  return base64(bytes).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/u, "");
}

export function decoded(value: string, url = false): Uint8Array<ArrayBuffer> {
  const bytes = Uint8Array.from(
    atob(url ? value.replaceAll("-", "+").replaceAll("_", "/") : value),
    (c) => c.charCodeAt(0),
  );
  if ((url ? urlText(bytes) : base64(bytes)) !== value) throw new Error("Invalid key encoding");
  return bytes;
}

export function hex(bytes: Uint8Array): string {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

export function utf8(text: string): Uint8Array<ArrayBuffer> {
  return new TextEncoder().encode(text);
}

export async function digest(bytes: Uint8Array<ArrayBuffer>): Promise<Uint8Array<ArrayBuffer>> {
  return new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
}

// The signed wire records have fixed, nonnumeric member names, no floats and no
// dynamic maps. JSON.stringify supplies ECMAScript escaping. JCS sorts by UTF-16.
export function canonical(value: object): Uint8Array<ArrayBuffer> {
  return utf8(
    JSON.stringify(value, (_name, member: unknown): unknown => {
      if (typeof member === "string" && /[\uD800-\uDFFF]/u.test(member))
        throw new Error("Invalid Unicode");
      if (typeof member !== "object" || !member || Array.isArray(member)) return member;
      return Object.fromEntries(
        Object.entries(member).sort(([left], [right]) =>
          left < right ? -1 : left > right ? 1 : 0,
        ),
      );
    }),
  );
}

export async function challenge(nonce: string, hash: Uint8Array<ArrayBuffer>): Promise<string> {
  const bytes = decoded(nonce, true);
  if (bytes.length !== 32 || hash.length !== 32) throw new Error("Invalid challenge");
  return urlText(await digest(new Uint8Array([...bytes, ...hash])));
}

export function comparison(bytes: Uint8Array<ArrayBuffer>): string {
  const digits = String(
    new DataView(bytes.buffer, bytes.byteOffset).getUint32(0) % 1_000_000,
  ).padStart(6, "0");
  return formatLinkDigits(digits);
}
