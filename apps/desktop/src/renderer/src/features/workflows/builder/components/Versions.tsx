import { Popover } from "@base-ui/react/popover";
import { useEffect, useRef, useState } from "react";
import type { WorkflowVersionChangeCounts } from "@ai-sidekicks/contracts/workflow/definition/versions";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { formatCount, formatZonedDateTime, quantity } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { ActionButton } from "../../components/ActionButton.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import type { BuilderLocation, EditorStart } from "../author.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";
import { NodeChanges } from "../versions/NodeChanges.js";
import type { VersionPanel } from "../versions/useVersions.js";
import "./Versions.css";

/** History stays beside the canvas while the selected version is inspected. */
export function Versions(props: VersionProps): React.JSX.Element {
  const {
    location,
    editing: { saved },
    versions,
    close,
  } = props;
  const { list, active, diff, comparison } = versions;
  const { clock } = location.sources;
  const locale = useClockLocale();
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  const selected = useRef<HTMLButtonElement>(null);
  const top = versions.versions[0];
  const count = versions.versions.length || saved?.versionNumber || 0;
  useEffect(() => {
    selected.current?.scrollIntoView({ block: "nearest" });
  }, [active?.workflowVersionId]);
  return (
    <>
      {comparison !== undefined && <NodeChanges comparison={comparison} kinds={props.kinds} />}
      <aside
        aria-label="Versions"
        className="meridian-workflow-inspector meridian-workflow-versions"
      >
        <div className="meridian-workflow-line">
          <strong>Versions</strong>
          <WireFigure value={formatCount(count)} />
          <span className="meridian-workflow-spacer" />
          <ActionButton aria-label="Close versions" onClick={close}>
            ×
          </ActionButton>
        </div>
        <div className="meridian-workflow-scroll" ref={scroll}>
          {saved === undefined ? (
            <p>This workflow has never been saved, so it has no versions yet.</p>
          ) : list.state.kind === "not-loaded" ? (
            <LoadingNotice title="Loading…" clock={clock} />
          ) : list.state.kind === "failed" ? (
            <InlineRefusal
              isQuiet
              code={list.state.refusal.code}
              detail="Couldn't load versions"
              attempt={list.state.refusal}
              onTryAgain={list.state.retryStanding === "spent" ? list.retry : undefined}
            />
          ) : (
            versions.versions.map((row) => {
              const author = row.savedBy;
              const line = summary(row.changesFromPrevious);
              return (
                <button
                  type="button"
                  key={row.workflowVersionId}
                  className="meridian-workflow-version"
                  aria-pressed={row === active}
                  ref={row === active ? selected : null}
                  onClick={() => versions.choose(row.workflowVersionId)}
                >
                  <strong>
                    v{formatCount(row.versionNumber)}
                    {row === top ? " · Current" : ""}
                  </strong>
                  <WireFigure value={formatZonedDateTime(row.createdAt, locale)} />
                  <span>{author.kind === "user" ? "Saved by you" : `Saved by ${author.name}`}</span>
                  <HoverLabel text={line} textRole="visible-text">
                    <span className="meridian-workflow-version-summary">{line}</span>
                  </HoverLabel>
                </button>
              );
            })
          )}
        </div>
        {active !== undefined &&
          active !== top &&
          (diff.state.kind === "not-loaded" ? (
            <LoadingNotice title="Loading…" clock={clock} />
          ) : diff.state.kind === "failed" ? (
            <InlineRefusal
              isQuiet
              code={diff.state.refusal.code}
              detail="Couldn't compare versions"
              attempt={diff.state.refusal}
              onTryAgain={diff.state.retryStanding === "spent" ? diff.retry : undefined}
            />
          ) : (
            <AnnouncedLine
              element="span"
              politeness="polite"
              words={`Comparing v${formatCount(active.versionNumber)} with v${formatCount(diff.state.value.current)} on the canvas`}
            />
          ))}
        {list.state.kind === "loaded" && active === undefined && (
          <p>This version isn’t in the workflow’s history.</p>
        )}
        <VersionActions key={active?.workflowVersionId} {...props} />
      </aside>
    </>
  );
}

interface VersionProps {
  readonly location: BuilderLocation;
  readonly editing: WorkflowEditing;
  readonly versions: VersionPanel;
  readonly close: () => void;
  readonly kinds: EditorStart["kinds"];
}

function VersionActions({ location, editing, versions, close }: VersionProps): React.JSX.Element {
  const { active, comparison } = versions;
  const { saved } = editing;
  const [failure, setFailure] = useState<string>();
  const [confirming, setConfirming] = useState(false);
  const stale =
    saved !== undefined &&
    versions.versions[0] !== undefined &&
    versions.versions[0].workflowVersionId !== saved.workflowVersionId;
  const blocked =
    stale || editing.saving || editing.unfinished.size > 0 || comparison === undefined;
  async function restore(): Promise<void> {
    if (blocked || comparison === undefined) return;
    setFailure(undefined);
    const refused = await editing.restore(comparison.source);
    if (refused === undefined) close();
    else setFailure(refused);
  }
  const button = (
    <ActionButton
      tone="primary"
      disabled={blocked}
      onClick={() => {
        void restore();
      }}
    >
      Restore
    </ActionButton>
  );
  return (
    <>
      {!confirming && failure !== undefined && (
        <AnnouncedLine element="p" words={failure} politeness="assertive" />
      )}
      {stale ? (
        <p>Reopen the workflow to restore against the latest version.</p>
      ) : (
        comparison !== undefined &&
        editing.unfinished.size > 0 && <p>Finish editing incomplete fields before restoring.</p>
      )}
      <div className="meridian-workflow-line">
        <ActionButton
          disabled={active === undefined || saved === undefined}
          onClick={() => {
            if (active !== undefined && saved !== undefined)
              location.showRuns({
                definitionId: saved.id,
                versionId: active.workflowVersionId,
                versionNumber: active.versionNumber,
              });
          }}
        >
          Show runs
        </ActionButton>
        {editing.unsaved !== undefined && comparison !== undefined ? (
          <WorkflowPopover
            primary
            disabled={blocked}
            label="Restore"
            title={`Replace this draft with version ${formatCount(comparison.source.versionNumber)}?`}
            open={confirming}
            onOpenChange={(open) => {
              if (editing.saving) return;
              setConfirming(open);
              if (!open) setFailure(undefined);
            }}
          >
            {failure !== undefined && (
              <AnnouncedLine element="p" words={failure} politeness="assertive" />
            )}
            <div className="meridian-workflow-line">
              <Popover.Close disabled={editing.saving}>Cancel</Popover.Close>
              {button}
            </div>
          </WorkflowPopover>
        ) : (
          button
        )}
      </div>
    </>
  );
}

function summary(counts: WorkflowVersionChangeCounts | undefined): string {
  if (counts === undefined) return "First version";
  return (
    [
      counts.nodesChanged > 0 && `${quantity(counts.nodesChanged, "node")} changed`,
      counts.nodesAdded > 0 && `${quantity(counts.nodesAdded, "node")} added`,
      counts.nodesRemoved > 0 && `${quantity(counts.nodesRemoved, "node")} removed`,
      counts.edgesAdded > 0 && `${quantity(counts.edgesAdded, "edge")} added`,
      counts.edgesRemoved > 0 && `${quantity(counts.edgesRemoved, "edge")} removed`,
    ]
      .filter(Boolean)
      .join(", ") || "No node or edge changes"
  );
}
