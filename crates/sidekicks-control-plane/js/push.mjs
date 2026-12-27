// Borrowed WASM slices are valid only until the first await. Copy both before
// handing them to Web Crypto. Neither the key nor the token leaves this call
// except for the signature returned to the caller.
export async function signPushToken(der, input) {
  const bytes = new Uint8Array(input);
  const key = await globalThis.crypto.subtle.importKey(
    "pkcs8",
    new Uint8Array(der),
    { name: "ECDSA", namedCurve: "P-256" },
    false,
    ["sign"],
  );
  return globalThis.crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, key, bytes);
}

// Only these statuses can carry a permanent APNs invalidation. Limit the
// actual bytes read even when no Content-Length was supplied.
async function errorBody(response) {
  if (!response.body) return "";
  const reader = response.body.getReader();
  try {
    if (response.status !== 400 && response.status !== 410) return "";
    const bytes = new Uint8Array(1024);
    let offset = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return new globalThis.TextDecoder().decode(bytes.subarray(0, offset));
      if (value.byteLength > bytes.byteLength - offset) return "";
      bytes.set(value, offset);
      offset += value.byteLength;
    }
  } finally {
    await reader.cancel();
  }
}

// No redirect may receive the provider credentials or sealed body.
export async function postPush(url, headers, bytes) {
  const response = await globalThis.fetch(url, {
    method: "POST",
    headers: JSON.parse(headers),
    body: new Uint8Array(bytes),
    redirect: "manual",
    signal: globalThis.AbortSignal.timeout(10_000),
  });
  // A body error must not invalidate a successful submission or obscure an
  // expired Web Push address. Only Apple's invalidation needs a readable body.
  const detail = await errorBody(response).catch(() => "");
  return JSON.stringify([response.status, detail]);
}
