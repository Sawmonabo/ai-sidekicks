import { useBindComposerControls } from "#renderer/hooks/useComposerControls.js";
import { Popover } from "@base-ui/react/popover";
import { useState } from "react";

import type {
  SessionCompactionBound,
  SessionContextReading,
} from "@ai-sidekicks/contracts/session/inspector";

import { CompactionSlider } from "#renderer/components/CompactionSlider/CompactionSlider.js";
import { SessionMark } from "#renderer/components/ComposerChip/SessionMark.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import {
  formatCompactCount,
  formatCount,
  formatExactPercent,
  formatPercent,
} from "#renderer/lib/wire/figures.js";
import "./ContextRing.css";

/** A session's live figures take over from its lead's initial range. */
export interface ContextRingProps {
  readonly reading: SessionContextReading | undefined;
  readonly compaction?: SessionCompactionBound | undefined;
  readonly onBoundChange?: ((percent: number) => void) | undefined;
}

/** Open the session's compaction range above its meter. A draft shows its provider's stops. */
export function ContextRing(props: ContextRingProps): React.JSX.Element {
  const { reading } = props;
  const bound = reading === undefined ? props.compaction : reading.compaction;
  const usage = reading?.usage;
  const usedPercent = usage?.exceeded ? undefined : Math.round(usage?.usedPercent ?? 0);
  return bound === undefined || bound === null ? (
    <HoverLabel text={contextLabel(usedPercent)} textRole="name">
      <span className="meridian-context-ring" role="img">
        <Meter usedPercent={usedPercent} />
      </span>
    </HoverLabel>
  ) : (
    <CompactionControl
      key={
        reading === undefined
          ? undefined
          : `${reading.sessionId}:${reading.provider}:${String(bound.modelWindowTokens)}`
      }
      {...props}
      bound={bound}
      usedPercent={usedPercent}
    />
  );
}

function contextLabel(usedPercent: number | undefined, boundPercent?: number): string {
  if (usedPercent === undefined) return "Context window exceeded";
  const context = `Context ${formatPercent(usedPercent / 100)}`;
  return boundPercent === undefined
    ? context
    : `${context} · compacts at ${formatPercent(boundPercent / 100)}`;
}

function CompactionControl({
  reading,
  bound,
  usedPercent,
  onBoundChange,
}: ContextRingProps & {
  readonly bound: SessionCompactionBound;
  readonly usedPercent: number | undefined;
}): React.JSX.Element {
  const [preview, setPreview] = useState<number>();
  const [open, setOpen] = useState(false);
  useBindComposerControls({
    autocompact: {
      press: (argument) => {
        if (argument !== "") return false;
        setOpen(true);
        return true;
      },
    },
  });
  const bottom = reading === undefined || reading.usage === null ? null : bound.bottomStopPercent;
  const minimum = bottom ?? 0;
  const maximum = bound.topStopPercent;
  const percent = preview ?? bound.boundPercent;
  return (
    <Popover.Root
      open={open}
      onOpenChange={(open) => {
        setOpen(open);
        if (!open) {
          setPreview(undefined);
        }
      }}
    >
      <HoverLabel text={contextLabel(usedPercent, percent)} textRole="name">
        <Popover.Trigger className="meridian-context-ring">
          <Meter usedPercent={usedPercent} boundPercent={percent} />
        </Popover.Trigger>
      </HoverLabel>
      <OverlayPopoverPopup
        className="meridian-composer-popover meridian-composer-compaction"
        side="top"
        sideOffset={4}
      >
        <Popover.Title className="meridian-composer-compaction__label">
          Compact automatically at {formatExactPercent(percent)} · of{" "}
          {formatCompactCount(bound.modelWindowTokens)}
        </Popover.Title>
        <div className="meridian-composer-compaction__row">
          <CompactionSlider
            minimum={minimum}
            maximum={maximum}
            step={1}
            percent={percent}
            disabled={bottom === null || onBoundChange === undefined}
            onPreview={setPreview}
            onCommit={(selected) => {
              setPreview(undefined);
              if (selected !== bound.boundPercent) onBoundChange?.(selected);
            }}
          />
          <span>{formatExactPercent(maximum)}</span>
          {bound.sessionOverride ? <SessionMark /> : null}
        </div>
        {bottom === null ? (
          <Popover.Description className="meridian-composer-compaction__wait">
            Range opens after the first reply
          </Popover.Description>
        ) : null}
      </OverlayPopoverPopup>
    </Popover.Root>
  );
}

function Meter({
  usedPercent,
  boundPercent,
}: {
  readonly usedPercent: number | undefined;
  readonly boundPercent?: number;
}): React.JSX.Element {
  return (
    <>
      <span className="meridian-context-ring__figure">
        {usedPercent === undefined ? "!" : formatCount(usedPercent)}
      </span>
      <svg className="meridian-context-ring__meter" viewBox="0 0 16 16" aria-hidden="true">
        <circle {...RING_CIRCLE} className="meridian-context-ring__track" />
        {usedPercent === undefined ? null : (
          <circle
            {...RING_CIRCLE}
            className="meridian-context-ring__fill"
            strokeDasharray={`${String(usedPercent)} ${String(RING_PATH_LENGTH)}`}
          />
        )}
        {usedPercent === undefined || boundPercent === undefined ? null : (
          <circle
            {...RING_CIRCLE}
            className="meridian-context-ring__notch"
            strokeDasharray={`${String(NOTCH_LENGTH)} ${String(RING_PATH_LENGTH)}`}
            // A dash starts where the circle does; a negative offset moves it on to the bound.
            strokeDashoffset={-boundPercent}
          />
        )}
      </svg>
    </>
  );
}

// The circle's length in the units its dashes are drawn in, so a percent is a dash length.
const RING_PATH_LENGTH = 100;

// The notch's length along the arc, in percent of the ring.
const NOTCH_LENGTH = 1;

// The one circle the track, the fill and the notch are each drawn on.
const RING_CIRCLE = { cx: 8, cy: 8, r: 7, pathLength: RING_PATH_LENGTH } as const;
