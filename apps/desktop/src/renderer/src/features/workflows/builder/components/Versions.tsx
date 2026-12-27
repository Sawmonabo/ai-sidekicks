import { Popover } from "@base-ui/react/popover";
import { useEffect, useRef, useState } from "react";
import type { WorkflowVersionChangeCounts } from "@ai-sidekicks/contracts/workflow/definition/versions";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { formatCount, formatZonedDateTime, quantity } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useDraftProviderFailure } from "#renderer/store/providers/hooks/useProviderSections.js";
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
          ) : list.state.kind === "loaded" ? (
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
          ) : null}
        </div>
        {active !== undefined &&
          active !== top &&
          list.state.kind === "loaded" &&
          (diff.state.kind === "not-loaded" ? (
            <LoadingNotice title="Loading…" clock={clock} />
          ) : diff.state.kind === "loaded" ? (
            <AnnouncedLine
              element="span"
              politeness="polite"
              words={`Comparing v${formatCount(active.versionNumber)} with v${formatCount(diff.state.value.current)} on the canvas`}
            />
          ) : null)}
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
  const { active, comparison, list, diff } = versions;
  const { saved } = editing;
  const providerFailure = useDraftProviderFailure();
  const [failure, setFailure] = useState<{ words: string }>();
  const [confirming, setConfirming] = useState(false);
  const stale =
    saved !== undefined &&
    versions.versions[0] !== undefined &&
    versions.versions[0].workflowVersionId !== saved.workflowVersionId;
  const blocked =
    stale ||
    comparison === undefined ||
    !editing.canRestore(comparison.source) ||
    list.state.kind !== "loaded" ||
    diff.state.kind !== "loaded";
  const failed = list.state.kind === "failed" ? list : diff;
  const messages = (
    <>
      {comparison && !editing.leave && providerFailure && (
        <InlineRefusal isQuiet {...providerFailure} />
      )}
      {failed.state.kind === "failed" && (
        <InlineRefusal
          isQuiet
          code={failed.state.refusal.code}
          detail={failed === list ? "Couldn't load versions" : "Couldn't compare versions"}
          attempt={failed.state.refusal}
          onTryAgain={failed.state.retryStanding === "spent" ? failed.retry : undefined}
        />
      )}
      {failure !== undefined && (
        <AnnouncedLine element="p" words={failure.words} attempt={failure} politeness="assertive" />
      )}
    </>
  );
  async function restore(): Promise<void> {
    if (blocked || comparison === undefined) return;
    const refused = await editing.restore(comparison.source);
    if (refused === undefined) close();
    else setFailure({ words: refused });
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
      {/* Cancel moves the same read refusal out of the popup. Only a new attempt speaks. */}
      {!confirming && <StandingContent>{messages}</StandingContent>}
      {stale ? (
        <p>Reopen the workflow to restore against the latest version.</p>
      ) : (
        comparison !== undefined &&
        editing.unfinished.size > 0 && <p>Finish editing incomplete fields before restoring.</p>
      )}
      <div className="meridian-workflow-line">
        <ActionButton
          disabled={active === undefined || saved === undefined || list.state.kind !== "loaded"}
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
        {editing.unsaved !== undefined &&
        active !== undefined &&
        active !== versions.versions[0] ? (
          <WorkflowPopover
            primary
            disabled={blocked}
            label="Restore"
            title={`Replace this draft with version ${formatCount(active.versionNumber)}?`}
            open={confirming}
            onOpenChange={(open) => {
              if (editing.saving) return;
              setConfirming(open);
              if (!open) setFailure(undefined);
            }}
          >
            {confirming && <StandingContent>{messages}</StandingContent>}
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
