// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The control plane's `/oauth/*` routes: the pushed authorization request, the code and refresh grants and their token replies, the revoke and the error reply, in the RFCs' own snake_case, with an unknown member ignored.

import type { MachineId } from "../machine/id.js";
import type { ReleaseVersion } from "../release-manifest.js";
import type { UserId } from "../session/id.js";
import type {
  MachineAddedStatement,
  PasskeyPublicKey,
  TrustStatementHash,
} from "../trust-statement.js";
import type { Aaguid, AccessToken, AssertionResponse, RefreshToken } from "../webauthn/ceremony.js";
import type { AccountSignInSource } from "./sign-in.js";

/** The one client id the service sends and the control plane accepts. */
export const OAUTH_CLIENT_ID = "sidekicks" as const;

/** The longest token the revoke reads, in code points; either token is far shorter. */
export const OAUTH_REVOKED_TOKEN_MAX_LEN = 4096 as const;

/**
 * A pushed authorization request's single-use handle: the RFC 9126 `urn` prefix and 32 random
 * bytes in unpadded base64url.
 */
export type OAuthRequestUri = string;
/**
 * The token a revoke names: a refresh or an access token, or any other printable text, which
 * the revoke answers alike (RFC 7009 §2.2).
 */
export type OAuthRevokedToken = string;
/**
 * The kind of token a revoke names, as RFC 7009 §2.1 lists them.
 */
export type OAuthTokenTypeHint = "access_token" | "refresh_token";
/**
 * The error codes the `/oauth/*` routes answer, the RFCs' own.
 */
export type OAuthErrorCode =
  | "invalid_request"
  | "invalid_client"
  | "invalid_grant"
  | "unsupported_grant_type"
  | "invalid_request_uri"
  | "invalid_dpop_proof";
/**
 * Why a route answered its error, as `error_description` names it.
 */
export type OAuthErrorDescription =
  | "declined"
  | "machineKeyChanged"
  | "clockSkewed"
  | "reusedSignIn"
  | "machineRemoved"
  | "deviceRevoked"
  | "accountDeleted"
  | "unusedSignIn";

/**
 * The pushed authorization request's form, posted to `/oauth/par` under a token-request `DPoP`
 * proof, carrying the machine's own fields so the sign-in page can name it.
 */
export interface OAuthPushedAuthorizationRequest {
  /**
   * The client where the person can paste the code.
   */
  started_from: AccountSignInSource;
  /**
   * `sidekicks`.
   */
  client_id: "sidekicks";
  /**
   * `code`.
   */
  response_type: "code";
  /**
   * Where the page returns: the loopback listener's `/callback`, or the relay's
   * `/signed-in/code`.
   */
  redirect_uri: string;
  /**
   * The PKCE challenge.
   */
  code_challenge: string;
  /**
   * `S256`.
   */
  code_challenge_method: "S256";
  /**
   * The value the return carries back.
   */
  state: string;
  /**
   * The thumbprint of the key the proof is signed with (RFC 9449 §10.1); absent where the proof
   * alone names it.
   */
  dpop_jkt?: string;
  /**
   * Recover only an already confirmed link that followed this exact removed enrollment.
   */
  previous_enrollment?: TrustStatementHash;
  /**
   * Earlier candidates for a lost claim. Without a previous hash the first
   * pair identifies the original peer enrollment and cannot take the grant.
   */
  earlier_proposals?: string;
  /**
   * The machine signing in.
   */
  machine_id: MachineId;
  /**
   * The machine's Ed25519 identity key, standard base64.
   */
  identity_key: string;
  /**
   * The machine's X25519 channel key, standard base64.
   */
  channel_key: string;
  /**
   * The machine's one name.
   */
  machine_name: string;
  /**
   * The machine's platform.
   */
  platform: string;
  /**
   * The service's version.
   */
  service_version: ReleaseVersion;
}
/**
 * The pushed request's 201 reply: its handle and how many seconds it lives.
 */
export interface OAuthPushedAuthorizationResponse {
  /**
   * The handle the browser's address names.
   */
  request_uri: OAuthRequestUri;
  /**
   * Seconds until the request expires.
   */
  expires_in: number;
}
/**
 * The code grant's form, posted to `/oauth/token` under a token-request `DPoP` proof by the key
 * that signed the pushed request.
 */
export interface OAuthAuthorizationCodeRequest {
  /**
   * `authorization_code`.
   */
  grant_type: "authorization_code";
  /**
   * The code the return carried.
   */
  code: string;
  /**
   * The pushed request's own redirect address, whichever end brought the code.
   */
  redirect_uri: string;
  /**
   * `sidekicks`.
   */
  client_id: "sidekicks";
  /**
   * The PKCE verifier only the service holds.
   */
  code_verifier: string;
}
/**
 * A new account's first passkey, which the service verifies before it records the passkey's
 * statement after the `machine.added` that opens the chain.
 */
export interface OAuthFirstPasskey {
  /**
   * The passkey's credential id.
   */
  passkey_id: string;
  /**
   * The COSE key and its algorithm.
   */
  public_key: PasskeyPublicKey;
  /**
   * The authenticator's AAGUID.
   */
  aaguid: Aaguid;
  /**
   * The provider the community AAGUID list names; absent where it names none.
   */
  provider_name?: string;
  /**
   * The browser the passkey was made in.
   */
  browser: string;
  /**
   * The passkey's assertion over SHA-256(nonce ‖ SHA-256(PKCE verifier)).
   */
  assertion: AssertionResponse;
  /**
   * The nonce the assertion's challenge was made from.
   */
  challenge_nonce: string;
}
/**
 * The code grant's token reply (RFC 6749 §5.1), with the account it signed in to and, for a new
 * account or a machine new to it, what opens or extends the chain.
 */
export interface OAuthAuthorizationCodeResponse {
  /**
   * The access token.
   */
  access_token: AccessToken;
  /**
   * `DPoP`.
   */
  token_type: "DPoP";
  /**
   * Seconds the access token lives.
   */
  expires_in: number;
  /**
   * The refresh token, bound to the proof's key.
   */
  refresh_token: RefreshToken;
  /**
   * The account signed in to.
   */
  sidekicks_user_id: UserId;
  /**
   * The account's display name.
   */
  sidekicks_display_name: string;
  /**
   * The first passkey proof while the chain has yet to open.
   */
  sidekicks_first_passkey?: OAuthFirstPasskey;
  /**
   * A joining machine or a replacement key, approved by a passkey.
   */
  sidekicks_machine_added?: MachineAddedStatement;
}
/**
 * The refresh grant's form, posted to `/oauth/token` under a token-request `DPoP` proof by the
 * key the refresh token is bound to.
 */
export interface OAuthRefreshTokenRequest {
  /**
   * `refresh_token`.
   */
  grant_type: "refresh_token";
  /**
   * The refresh token traded.
   */
  refresh_token: RefreshToken;
  /**
   * `sidekicks`.
   */
  client_id: "sidekicks";
}
/**
 * The refresh grant's token reply: a new pair of the same family.
 */
export interface OAuthRefreshTokenResponse {
  /**
   * The access token.
   */
  access_token: AccessToken;
  /**
   * `DPoP`.
   */
  token_type: "DPoP";
  /**
   * Seconds the access token lives.
   */
  expires_in: number;
  /**
   * The new refresh token.
   */
  refresh_token: RefreshToken;
}
/**
 * The revoke's form, posted to `/oauth/revoke`: a refresh token revokes its family, an access
 * token itself.
 */
export interface OAuthRevokeRequest {
  /**
   * The token revoked.
   */
  token: OAuthRevokedToken;
  /**
   * Which kind the token is; optional, as RFC 7009 §2.1 has it.
   */
  token_type_hint?: OAuthTokenTypeHint;
  /**
   * `sidekicks`.
   */
  client_id: "sidekicks";
}
/**
 * The error reply (RFC 6749 §5.2).
 */
export interface OAuthErrorResponse {
  /**
   * The error.
   */
  error: OAuthErrorCode;
  /**
   * Why; absent where the error says it all.
   */
  error_description?: OAuthErrorDescription;
}

export {
  validateOAuthErrorCode,
  validateOAuthErrorDescription,
  validateOAuthErrorResponse,
  validateOAuthRefreshTokenResponse,
} from "../checks/account/oauth.js";
