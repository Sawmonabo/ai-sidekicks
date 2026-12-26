import type {
  DaemonDataEraseResponse,
  DataEraseAccountListing,
  DataEraseSignOutFailure,
} from "@ai-sidekicks/contracts/daemon/data";
import type { ProviderSignOutOutcome } from "@ai-sidekicks/contracts/provider/account/methods";

const ACCOUNT_LISTING: Readonly<Record<DataEraseAccountListing, string>> = {
  listed: "listed",
  removed: "removed from the list",
  signInUnfinished: "sign-in unfinished",
};

const SIGN_OUT_OUTCOME: Readonly<Record<ProviderSignOutOutcome, string>> = {
  unchanged: "Couldn't sign out",
  uncertain: "Couldn't confirm sign-out",
  confirmed: "Sign-out confirmed · Couldn't finish cleanup",
};

const SIGN_OUT_FAILURE: Readonly<Record<DataEraseSignOutFailure, string>> = {
  noProvider: " · Provider unavailable",
  failed: "",
  timedOut: " · Timed out",
};

/** What the erase left behind, shown during shutdown and at the desktop's restart. */
export function eraseWarnings(result: DaemonDataEraseResponse): string[] {
  const lines: string[] = [];
  if (result.isAccountListUnread) {
    lines.push("Some accounts could not be read and may still be signed in.");
  }
  for (const account of result.accountFailures) {
    lines.push(
      `${SIGN_OUT_OUTCOME[account.signOutOutcome]} · ${account.provider} · ${account.accountId} · ` +
        `${ACCOUNT_LISTING[account.listing]}${SIGN_OUT_FAILURE[account.cause]}`,
    );
  }
  if (result.isVolumeFolderListUnread) {
    lines.push("The list of session folders on other volumes could not be read.");
  }
  for (const folder of result.volumeFoldersLeft) lines.push(`Folder left on disk · ${folder}`);
  return lines;
}
