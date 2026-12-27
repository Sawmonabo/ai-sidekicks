// The governance mutations this page sends, how each settles, and the idempotency key it
// mints.
//
// The key is minted once per press by the view: `clientIdempotencyKey` means "this is the same
// operation", which only the view that watched the press can know, so a key minted inside the
// port would make each retry a new operation. It is carried unchanged through every attempt of
// one press. It is injected, with `crypto.randomUUID()` as the default, so a test can assert a
// retry reused a key. Nothing here decides whether a control may be pressed: every control is
// offered.

import type {
  McpApplicationGrade,
  McpApprovalMode,
  McpAssignableIdempotencyClass,
  McpLiveApplicationResult,
  McpRegistrySearchRequest,
  McpRegistrySearchResponse,
  McpServerBindingRef,
  McpServerDeleteRequest,
  McpServerDeleteResponse,
  McpServerEnabledUpdateRequest,
  McpServerLegStatus,
  McpServerMutationResponse,
  McpServerReconnectRequest,
  McpServerReconnectResponse,
  McpServerSignInRequest,
  McpServerSignInResponse,
  McpServerSignOutRequest,
  McpServerUpsertRequest,
  McpToolOverrideClearRequest,
  McpToolOverrideMutationResponse,
  McpToolOverrideUpdateRequest,
} from "@ai-sidekicks/contracts/mcp/server";
import {
  MCP_SERVER_SIGN_IN_UNSUPPORTED_CODE,
  MCP_SERVER_SIGN_OUT_FAILED_CODE,
  type McpServerSignInUnsupportedReason,
} from "@ai-sidekicks/contracts/mcp/governance";
import { readFrozenRecord } from "#renderer/lib/frozen-record.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/**
 * What a settled change answered: each grade it took effect at, in the order the service named
 * them and each once, and each live session it touched, absent where it touched none.
 */
export interface McpChangeSettlement {
  readonly reloadFailure?: string | undefined;
  readonly grades: readonly McpApplicationGrade[];
  readonly liveResults: readonly McpLiveApplicationResult[] | undefined;
}

/** Each control holds only its own latest request and settlement. */
export type McpMutationOutcome =
  | { readonly kind: "idle" }
  | {
      readonly kind: "sending";
      readonly binding: McpServerBindingRef;
      readonly clientIdempotencyKey?: string | undefined;
    }
  | {
      readonly kind: "settled" | "serverSent";
      readonly binding: McpServerBindingRef;
      readonly settlement: McpChangeSettlement;
    }
  | {
      readonly kind: "reconnect";
      readonly binding: McpServerBindingRef;
      readonly failedLegs: readonly McpServerLegStatus[];
    }
  | {
      readonly kind: "signInPageOpened";
      readonly binding: McpServerBindingRef;
      readonly clientIdempotencyKey: string;
    }
  | {
      readonly kind: "browserUnavailable";
      readonly clientIdempotencyKey: string;
      readonly binding: McpServerBindingRef;
      readonly address: string;
    }
  | {
      readonly kind: "refused";
      readonly binding: McpServerBindingRef;
      readonly refusal: ExtendedRefusal;
    };

/** The outcome a row starts in and returns to. Shared so it has one spelling. */
export const IDLE_MCP_MUTATION: McpMutationOutcome = { kind: "idle" };

/**
 * A binding whose own switch names no project: every scope but a connector's and an
 * organization's, whose switch applies in one project.
 */
export type McpSwitchableBindingRef = Exclude<
  McpServerBindingRef,
  { readonly scope: "connector" | "managed" }
>;

/** A binding whose switch applies in one project at a time: a connector's or an organization's. */
export type McpProjectScopedBindingRef = Extract<
  McpServerBindingRef,
  { readonly scope: "connector" | "managed" }
>;

const SIGN_IN_CAUSES: Readonly<Record<McpServerSignInUnsupportedReason, string>> = {
  metadataAddressNotHttps: "Sign-in address isn't https",
  addressUnreadable: "Server address isn't a web address",
  metadataAddressUnreadable: "Sign-in address isn't a web address",
  proofOfPossessionRequired: "Server needs a different kind of sign-in",
  noSignInRoute: "Server offers no sign-in",
  unusableMetadata: "Sign-in type not supported",
  noS256Challenge: "Server doesn't offer PKCE S256",
  ownerCallbackUnserved: "Callback address can't be used here",
  noProviderFlow: "Server doesn't accept this app",
  notReachedAtAddress: "Not available for this server",
};

/** Mints the key one press carries. Injected so a test can drive a retry. */
export type IdempotencyKeyMinter = () => string;

/** Sends a binding's enablement change to the daemon. */
export type SendMcpEnabled = (
  request: McpServerEnabledUpdateRequest,
) => Promise<McpServerMutationResponse>;

/** Sends one tool's override to the daemon. */
export type SendMcpToolOverride = (
  request: McpToolOverrideUpdateRequest,
) => Promise<McpToolOverrideMutationResponse>;

/** Sends the clear of one facet of a tool's override to the daemon. */
export type SendMcpClearToolOverride = (
  request: McpToolOverrideClearRequest,
) => Promise<McpToolOverrideMutationResponse>;

/** Starts the service's own sign-in for a binding's server, answering its sign-in page. */
export type SendMcpSignIn = (request: McpServerSignInRequest) => Promise<McpServerSignInResponse>;

/** Forget a binding's sign-in. A successful call returns no data. */
export type SendMcpSignOut = (request: McpServerSignOutRequest) => Promise<void>;

/** Adds a server, or changes the declaration of one at the same place and name. */
export type SendMcpUpsert = (request: McpServerUpsertRequest) => Promise<McpServerMutationResponse>;

/** Removes a binding from its provider's config. */
export type SendMcpDelete = (request: McpServerDeleteRequest) => Promise<McpServerDeleteResponse>;

/** Asks the provider to open a binding's connection again, answering each session's reading. */
export type SendMcpReconnect = (
  request: McpServerReconnectRequest,
) => Promise<McpServerReconnectResponse>;

/**
 * Searches the public MCP Registry through the service, answering its page or the refusal in its
 * place; `signal` ends the search's hold on its answer once a newer search replaces it.
 */
export type SearchMcpRegistry = (
  request: McpRegistrySearchRequest,
  signal: AbortSignal,
) => Promise<DaemonReply<McpRegistrySearchResponse>>;

/**
 * What one press on a tool's facet asks for: a value set here, naming that facet alone, or the
 * facet returned to the server's own value, which clears it alone.
 */
export type McpToolFacetChange =
  | {
      readonly kind: "set";
      readonly override:
        | { readonly enabled: boolean }
        | { readonly approvalMode: McpApprovalMode }
        | { readonly idempotencyClass: McpAssignableIdempotencyClass };
    }
  | { readonly kind: "clear" };

/** A server with no supported flow needs a configuration change before another attempt. */
export function isSignInUnsupported(refusal: ExtendedRefusal): boolean {
  return refusal.code === MCP_SERVER_SIGN_IN_UNSUPPORTED_CODE;
}

/** Show a permanent sign-in issue by its specific cause, with no service identifiers. */
export function signInRefusalLine(refusal: ExtendedRefusal): Pick<Refusal, "code" | "detail"> {
  const cause =
    isSignInUnsupported(refusal) && refusal.reason !== undefined
      ? readFrozenRecord(SIGN_IN_CAUSES, refusal.reason)
      : undefined;
  return {
    code: "mcp-sign-in-refused",
    detail:
      cause === undefined ? refusedActWords("sign in", refusal) : `Couldn't sign in · ${cause}`,
  };
}

/** A keychain refusal leaves the sign-in in place and can be retried. */
export function signOutRefusalLine(refusal: ExtendedRefusal): Pick<Refusal, "code" | "detail"> {
  const cause = refusal.code === MCP_SERVER_SIGN_OUT_FAILED_CODE ? refusal.cause : undefined;
  return {
    code: "mcp-sign-out-refused",
    detail:
      cause === "locked"
        ? "Couldn't sign out · Keychain locked"
        : cause === "unavailable"
          ? "Couldn't sign out · Keychain unavailable"
          : refusedActWords("sign out", refusal),
  };
}

/** An add always names the server sent, even after its form closed or the name was edited. */
export function addServerRefusalLine(
  refusal: ExtendedRefusal,
  binding: McpServerBindingRef,
): Pick<Refusal, "code" | "detail"> {
  return {
    code: "mcp-add-refused",
    detail: refusedActWords(`add ${binding.serverName}`, refusal),
  };
}

/** The default minter: the platform's own identifier source. */
export function mintIdempotencyKey(): string {
  return crypto.randomUUID();
}

/**
 * How a binding-level change or a removal settled: its one grade and each live session it
 * touched.
 */
export function settlementOfMutation(
  result: McpServerMutationResponse | McpServerDeleteResponse,
): McpChangeSettlement {
  return {
    grades: [result.applied],
    liveResults: result.liveResults,
    reloadFailure: result.reloadFailure,
  };
}

/**
 * How a tool override set or clear settled: the grade of each facet it touched, each grade once,
 * since two facets taking effect the same way settle with one line.
 */
export function settlementOfToolOverride(
  result: McpToolOverrideMutationResponse,
): McpChangeSettlement {
  const { enabled, approvalMode, idempotencyClass } = result.applied;
  const grades = [enabled, approvalMode, idempotencyClass].filter(
    (grade): grade is McpApplicationGrade => grade !== undefined,
  );
  return {
    grades: [...new Set(grades)],
    liveResults: undefined,
    reloadFailure: result.reloadFailure,
  };
}
