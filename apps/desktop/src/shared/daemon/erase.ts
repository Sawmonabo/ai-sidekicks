import type {
  DaemonDataEraseResponse,
  DataEraseAccountListing,
  DataEraseSignOutFailure,
} from "@ai-sidekicks/contracts/daemon/data";

const ACCOUNT_LISTING: Readonly<Record<DataEraseAccountListing, string>> = {
  listed: "listed",
  removed: "removed from the list",
  signInUnfinished: "sign-in unfinished",
};

const SIGN_OUT_FAILURE: Readonly<Record<DataEraseSignOutFailure, string>> = {
  noProvider: "provider unavailable",
  refused: "sign-out failed",
  timedOut: "sign-out timed out",
};

/** What the erase left behind, shown during shutdown and at the desktop's restart. */
export function eraseWarnings(result: DaemonDataEraseResponse): string[] {
  const lines: string[] = [];
  if (result.isAccountListUnread) {
    lines.push("Some accounts could not be read and may still be signed in.");
  }
  for (const account of result.signedInAccounts) {
    lines.push(
      `Still signed in · ${account.provider} · ${account.accountId} · ` +
        `${ACCOUNT_LISTING[account.listing]} · ${SIGN_OUT_FAILURE[account.cause]}`,
    );
  }
  if (result.isVolumeFolderListUnread) {
    lines.push("The list of session folders on other volumes could not be read.");
  }
  for (const folder of result.volumeFoldersLeft) lines.push(`Folder left on disk · ${folder}`);
  return lines;
}
