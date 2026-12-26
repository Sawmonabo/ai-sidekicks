import { useContext, useState } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { ApprovalSession } from "#renderer/store/session/approval.js";
import type { ReviewerBlock } from "#renderer/store/session/entities/vocabulary.js";
import { reviewerWords } from "./tool-heading.js";
import "./ReviewerDecision.css";

/** The same reviewer line on a tool or a standalone network request. */
export function ReviewerDecision({ block }: { readonly block: ReviewerBlock }): React.JSX.Element {
  const session = useContext(ApprovalSession);
  if (
    session?.sessionId === block.denial.sessionId &&
    block.denial.overridable &&
    !block.superseded
  ) {
    return <AllowOnce key={block.denial.denialId} block={block} />;
  }
  return <DecisionWords block={block} />;
}

function DecisionWords({ block }: { readonly block: ReviewerBlock }): React.JSX.Element {
  return (
    <span className="meridian-reviewer-decision" data-allowed={block.allowed}>
      {reviewerWords(block)}
    </span>
  );
}

function AllowOnce({ block }: { readonly block: ReviewerBlock }): React.JSX.Element {
  const { sessionId, denialId } = block.denial;
  const bridge = usePlatformBridge();
  const [pending, setPending] = useState(false);
  const [accepted, setAccepted] = useState(false);
  const [failure, setFailure] = useState<Refusal>();
  const allowed = accepted || block.allowed;
  const closed =
    failure?.code === "approval.denial.notFound" ||
    failure?.code === "approval.denial.notOverridable" ||
    failure?.code === "session.alreadyClosed";
  const allow = async () => {
    setPending(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "approval.denial.override", { sessionId, denialId });
    if (reply.status === "served") setAccepted(true);
    else setFailure(reply.refusal);
    setPending(false);
  };
  return (
    <>
      <DecisionWords block={allowed ? { ...block, allowed: true } : block} />
      {!allowed && !closed && (
        <>
          {" · "}
          <button
            type="button"
            className="meridian-clickable-word"
            data-copy-excluded=""
            disabled={pending}
            onClick={() => void allow()}
          >
            Allow once
          </button>
        </>
      )}
      {failure && (
        <>
          {" · "}
          <AnnouncedLine
            element="span"
            politeness="assertive"
            words={refusedActWords(allowed ? "confirm the follow-up" : "confirm approval", failure)}
          />
        </>
      )}
    </>
  );
}
