import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import type { SubmittedReview } from "../review.js";
import { HostingLink } from "./HostingLink.js";

/** A checked submission leads with the publication status. A send names each posted note. */
export function ReviewResult({
  result,
  checkedUrl,
}: {
  readonly result: SubmittedReview;
  readonly checkedUrl?: string;
}): React.JSX.Element {
  const { response, locations } = result;
  const failures = response.failures.map(({ noteId, reason }) => (
    <AnnouncedLine
      key={noteId}
      element="div"
      words={`${locations.get(noteId) ?? "Note"} · ${reason}`}
      politeness="assertive"
      attempt={response}
    />
  ));
  const verdict = response.verdictFailure !== undefined && (
    <AnnouncedLine
      element="div"
      words={response.verdictFailure}
      politeness="assertive"
      attempt={response}
    />
  );
  if (checkedUrl !== undefined) {
    return (
      <>
        <AnnouncedLine
          element="span"
          words={response.reviewUrl ? "Publication confirmed" : "Nothing posted"}
          politeness="polite"
          attempt={response}
        />
        {" · "}
        <HostingLink label="Open in browser" url={checkedUrl} />
        {verdict}
        {failures}
      </>
    );
  }
  return (
    <>
      {response.postedNoteIds.map((id) => (
        <div key={id}>{locations.get(id) ?? "Note"} · sent</div>
      ))}
      {failures}
      {verdict}
      {result.isComplete && (
        <div>
          <AnnouncedLine
            element="span"
            words="Review posted"
            politeness="polite"
            attempt={response}
          />{" "}
          <HostingLink label="Open in browser" url={response.reviewUrl} />
        </div>
      )}
    </>
  );
}
