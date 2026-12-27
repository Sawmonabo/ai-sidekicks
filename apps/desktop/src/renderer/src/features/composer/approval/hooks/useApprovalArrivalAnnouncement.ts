// Announces a newly pending card, and moves focus to it only when the composer had focus.

import { useEffect } from "react";

import type { ApprovalProjectionRow } from "@ai-sidekicks/contracts/approval";

import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { APPROVAL_CATEGORY_LABELS, approvalSubject } from "#renderer/lib/approval-vocabulary.js";
import { formatCount } from "#renderer/lib/wire/figures.js";

import { findApprovalCardAction } from "../components/ApprovalCard.js";

/**
 * Announces a newly pending card and moves focus to its action only when the composer had it.
 * Focus lands on the arrived record's own card, found within `cardRootRef`, because the
 * announcement names that record and a document-wide query could land on an older card.
 */
export function useApprovalArrivalAnnouncement(
  pending: readonly ApprovalProjectionRow[],
  cardRootRef: React.RefObject<HTMLElement | null>,
  takeArrival: ((id: string) => boolean) | undefined,
  requester: (record: ApprovalProjectionRow) => string | undefined,
  mayFocus: (() => boolean) | undefined,
): void {
  const announce = useAnnounce();
  const { isCommandTarget } = useSessionViews();
  const ownerDocument = useOwnerWindow().document;

  useEffect(() => {
    if (!isCommandTarget || !takeArrival) return;
    const arrived = pending.filter((record) => takeArrival(record.id));
    const first = arrived[0];
    if (first === undefined) {
      return;
    }
    const name = requester(first);
    const who = name === undefined ? "" : ` from ${name}`;
    announce(
      arrived.length === 1
        ? `Approval needed${who}: ${first.action?.toolServer === undefined ? APPROVAL_CATEGORY_LABELS[first.category] : approvalSubject(first)}.`
        : `${formatCount(arrived.length)} approvals needed.`,
    );
    if (!ownerDocument.hasFocus() || !mayFocus?.() || !cardRootRef.current) {
      return;
    }
    // Scoped to this pane, since a pane layout may hold a second one. The focus move never
    // scrolls the conversation.
    const action = findApprovalCardAction(cardRootRef.current, first.id);
    action?.focus({ preventScroll: true });
  }, [
    pending,
    cardRootRef,
    ownerDocument,
    takeArrival,
    requester,
    announce,
    isCommandTarget,
    mayFocus,
  ]);
}
