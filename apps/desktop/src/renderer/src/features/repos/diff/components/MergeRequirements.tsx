import type { RefObject } from "react";
import type { MergeBlocker } from "@ai-sidekicks/contracts/git/hosting";
import { scrollingAncestorOf } from "#renderer/lib/clipping-ancestors.js";
import { revealInColumn } from "#renderer/lib/scroll/chokepoint.js";
import { requestWords } from "#renderer/lib/change-request.js";
import type { HostedReview } from "../review.js";
import { HostingLink } from "./HostingLink.js";

/** Open the relevant host facts in Review. Some rules can only be inspected on the host. */
export function MergeRequirements({
  review,
  reviewers,
  checks,
  discussion,
}: {
  readonly review: HostedReview;
  readonly reviewers: RefObject<HTMLDivElement | null>;
  readonly checks: RefObject<HTMLDetailsElement | null>;
  readonly discussion: RefObject<HTMLDetailsElement | null>;
}): React.JSX.Element | null {
  const { request, identity } = review;
  if (!request.merge.blockers.length) return null;
  const { service, name } = requestWords(identity.hostKind);
  const base = <bdi>{request.reviewContext.baseBranch}</bdi>;
  const head = <bdi>{request.headBranch}</bdi>;
  const details = {
    access: [
      "Merge permission required",
      <>
        <bdi>{request.viewerLogin}</bdi> needs permission to merge into {base}.
      </>,
    ],
    draft: [
      "Draft",
      <>
        Mark this {name.toLowerCase()} ready for review on {service}.
      </>,
    ],
    queue: [
      "Merge queue required",
      <>Add this pull request to the merge queue for {base} on GitHub.</>,
    ],
    conflicts: [
      "Conflicts",
      <>
        Resolve conflicts between {head} and {base} before merging.
      </>,
    ],
    requestedChanges: [
      "Changes requested",
      "Address the requested changes and ask for another review.",
    ],
    approval: ["Approval required", <>Check which reviewers can approve changes to {base}.</>],
    behind: [
      "Branch out of date",
      <>
        Update {head} with the latest changes from {base}.
      </>,
    ],
    branchRules: ["Branch requirements", <>Check the protection rules for {base} on GitHub.</>],
    evaluating: ["Checking merge requirements", <>{service} is still evaluating this commit.</>],
    merging: [
      "Merge in progress",
      <>
        Wait for {service} to confirm the merge into {base}.
      </>,
    ],
    preparingDiff: [
      "Preparing changes",
      <>
        GitLab is updating the comparison between {head} and {base}.
      </>,
    ],
    mergeMethod: [
      "Merge method unavailable",
      "Check which merge method the project allows on GitLab.",
    ],
    pipelineRunning: ["Pipeline running", "Wait for the current pipeline to finish."],
    pipelineRequired: ["Pipeline must pass", "Check the pipeline for failed or missing jobs."],
    discussions: ["Open discussions", "Resolve outstanding discussions before merging."],
    checks: ["Status checks required", "Check which required jobs still need to pass."],
    rebase: [
      "Rebase required",
      <>
        Rebase {head} onto {base}.
      </>,
    ],
    dependency: [
      "Waiting for another merge request",
      "Check which blocking merge request must merge first.",
    ],
    requirements: [
      "Merge requirements pending",
      <>
        Check the remaining requirements for {base} on {service}.
      </>,
    ],
  } satisfies Record<MergeBlocker, readonly [string, React.ReactNode]>;
  function destination(reason: MergeBlocker) {
    switch (reason) {
      case "approval":
      case "requestedChanges":
        if (request.reviews.length || request.requestedReviewers.length)
          return { label: "View reviews", panel: reviewers };
        break;
      case "discussions":
        if (request.threads.length) return { label: "View discussion", panel: discussion };
        break;
      case "pipelineRunning":
      case "pipelineRequired":
      case "checks":
      case "branchRules":
        if (request.checks.length) return { label: "View checks", panel: checks };
    }
    return undefined;
  }
  return (
    <section>
      <h3 className="meridian-review__heading">Merge requirements</h3>
      {request.merge.blockers.map((reason) => {
        const [label, detail] = details[reason];
        const target = destination(reason);
        return (
          <details key={reason}>
            <summary>{label}</summary>
            <div>{detail}</div>
            <div className="meridian-review__line">
              {target && (
                <button
                  type="button"
                  className="meridian-clickable-word"
                  onClick={() => {
                    const panel = target.panel.current;
                    if (!panel) return;
                    if ("open" in panel) panel.open = true;
                    (panel.querySelector("summary") ?? panel).focus({ preventScroll: true });
                    const scroller = scrollingAncestorOf(panel);
                    if (scroller) revealInColumn(scroller, panel, "row-reveal");
                  }}
                >
                  {target.label}
                </button>
              )}
              <HostingLink label={`Open on ${service}`} url={identity.url} />
            </div>
          </details>
        );
      })}
    </section>
  );
}
