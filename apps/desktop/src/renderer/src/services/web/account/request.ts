// There is one issuer on this origin. Proofs are single-use, even on the same POST after refresh.
import {
  OAUTH_CLIENT_ID,
  type OAuthRefreshTokenRequest,
  type OAuthRefreshTokenResponse,
  validateOAuthErrorResponse,
  validateOAuthRefreshTokenResponse,
} from "@ai-sidekicks/contracts/account/oauth";
import type { DeviceControlPlaneMethodTypes } from "@ai-sidekicks/contracts/device";
import type { MachineMethodTypes } from "@ai-sidekicks/contracts/machine/registration";
import { MAX_MESSAGE_BYTES } from "@ai-sidekicks/contracts/jsonrpc/framing";
import type { PushMethodTypes } from "@ai-sidekicks/contracts/push";
import type { RelayControlPlaneMethodTypes } from "@ai-sidekicks/contracts/relay/negotiation";
import type { WebauthnCeremonyMethodTypes } from "@ai-sidekicks/contracts/webauthn/ceremony";
import type { WebauthnCredentialMethodTypes } from "@ai-sidekicks/contracts/webauthn/credential";

import type { BrowserKeys } from "#renderer/store/persistence/web-account.js";
import { proof } from "./keys.js";

export type Procedures = DeviceControlPlaneMethodTypes &
  MachineMethodTypes &
  PushMethodTypes &
  RelayControlPlaneMethodTypes &
  WebauthnCeremonyMethodTypes &
  WebauthnCredentialMethodTypes;
export type Check<T> = (value: unknown) => value is T;

export class Refused extends Error {
  constructor(readonly status: number) {
    super("Account request refused");
  }
}

export class SignedOut extends Error {
  constructor(readonly revoked = false) {
    super();
  }
}
export class Expired extends Error {}

export async function startRequest<M extends keyof Procedures>(
  method: M,
  params: Procedures[M]["params"],
  signal: AbortSignal,
  keys?: BrowserKeys,
  access?: string,
): Promise<Response> {
  const stream = method === "device.subscribe";
  const url = location.origin + "/" + method;
  const headers = new Headers({
    "Content-Type": "application/json",
    Accept: stream ? "text/event-stream" : "application/json",
  });
  if (keys) headers.set("DPoP", await proof(keys, url, access));
  if (access) headers.set("Authorization", "DPoP " + access);
  return post(url, headers, JSON.stringify(params), signal, stream);
}

export async function checked<T>(response: Response, check: Check<T>): Promise<T> {
  const value = await readJson(response);
  if (response.status === 410) throw new Expired();
  if (!response.ok || !check(value)) throw new Refused(response.status);
  return value;
}

export async function refresh(
  keys: BrowserKeys,
  token: string,
  signal: AbortSignal,
): Promise<OAuthRefreshTokenResponse> {
  const body: OAuthRefreshTokenRequest = {
    client_id: OAUTH_CLIENT_ID,
    grant_type: "refresh_token",
    refresh_token: token,
  };
  const url = location.origin + "/oauth/token";
  const response = await post(
    url,
    new Headers({ DPoP: await proof(keys, url) }),
    new URLSearchParams({ ...body }),
    signal,
  );
  const value = await readJson(response);
  if (validateOAuthErrorResponse(value) && value.error === "invalid_grant")
    throw new SignedOut(response.status === 400 && value.error_description === "deviceRevoked");
  if (!response.ok || !validateOAuthRefreshTokenResponse(value)) throw new Refused(response.status);
  return value;
}

export function empty(value: unknown): value is Record<string, never> {
  return (
    !!value && typeof value === "object" && !Array.isArray(value) && Object.keys(value).length === 0
  );
}

async function post(
  url: string,
  headers: Headers,
  body: BodyInit,
  signal: AbortSignal,
  stream = false,
) {
  return fetch(url, {
    headers,
    method: "POST",
    body,
    mode: "same-origin",
    credentials: "omit",
    cache: "no-store",
    redirect: "error",
    referrerPolicy: "no-referrer",
    signal: stream ? signal : AbortSignal.any([signal, AbortSignal.timeout(30_000)]),
  });
}

async function readJson(response: Response): Promise<unknown> {
  const reader = response.body?.getReader();
  if (!reader) throw new Refused(response.status);
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let length = 0;
  let text = "";
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      length += value.byteLength;
      if (length > MAX_MESSAGE_BYTES) throw new Refused(response.status);
      text += decoder.decode(value, { stream: true });
    }
    return JSON.parse(text + decoder.decode());
  } finally {
    await reader.cancel();
  }
}
