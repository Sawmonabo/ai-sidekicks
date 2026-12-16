import { useBindComposerControls } from "#renderer/hooks/useComposerControls.js";
import { Popover } from "@base-ui/react/popover";
import { Slider } from "@base-ui/react/slider";
import { useState } from "react";

import type {
  SessionCompactionBound,
  SessionContextReading,
} from "@ai-sidekicks/contracts/session/inspector";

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
  const bound = reading?.compaction ?? props.compaction;
  return bound === undefined ? (
    <span className="meridian-context-ring">
      <Meter usedPercent={0} />
    </span>
  ) : (
    <CompactionControl key={reading?.sessionId} {...props} bound={bound} />
  );
}

function CompactionControl({
  reading,
  bound,
  onBoundChange,
}: ContextRingProps & {
  readonly bound: SessionCompactionBound;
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
  const usedPercent = Math.round(reading?.usage?.usedPercent ?? 0);
  const bottom = reading === undefined || reading.usage === null ? null : bound.bottomStopPercent;
  const minimum = bottom ?? 0;
  const maximum = bound.topStopPercent;
  // A model's own stop can lie between whole percentages. Reserve the final step for it.
  const lastStep = Math.ceil(maximum);
  const percent = preview ?? bound.boundPercent;
  const label = formatPercent(percent / 100);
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
      <HoverLabel
        text={`Context ${formatPercent(usedPercent / 100)} · compacts at ${label}`}
        textRole="name"
      >
        <Popover.Trigger className="meridian-context-ring">
          <Meter usedPercent={usedPercent} boundPercent={percent} />
        </Popover.Trigger>
      </HoverLabel>
      <OverlayPopoverPopup className="meridian-composer-compaction" side="top">
        <Popover.Title className="meridian-composer-compaction__label">
          Compact automatically at {formatExactPercent(percent)} · of{" "}
          {formatCompactCount(bound.modelWindowTokens)}
        </Popover.Title>
        <div className="meridian-composer-compaction__row">
          <Slider.Root<number>
            className="meridian-composer-compaction__slider"
            min={minimum === maximum ? 0 : minimum}
            max={lastStep}
            step={1}
            value={percent === maximum ? lastStep : percent}
            disabled={bottom === null || minimum === maximum || onBoundChange === undefined}
            onValueChange={(value) => setPreview(Math.min(value, maximum))}
            onValueCommitted={(value) => {
              const selected = Math.min(value, maximum);
              setPreview(undefined);
              if (selected !== bound.boundPercent) {
                onBoundChange?.(selected);
              }
            }}
          >
            <Slider.Control className="meridian-composer-compaction__control">
              <Slider.Track className="meridian-composer-compaction__track">
                <Slider.Indicator className="meridian-composer-compaction__fill" />
                <Slider.Thumb
                  className="meridian-composer-compaction__thumb"
                  aria-label="Compact automatically at"
                  aria-valuetext={formatExactPercent(percent)}
                />
              </Slider.Track>
            </Slider.Control>
          </Slider.Root>
          <span>{formatExactPercent(maximum)}</span>
          {bound.sessionOverride ? (
            <span className="meridian-composer-compaction__own">session</span>
          ) : null}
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
  readonly usedPercent: number;
  readonly boundPercent?: number;
}): React.JSX.Element {
  return (
    <>
      <span className="meridian-context-ring__figure">{formatCount(usedPercent)}</span>
      <svg className="meridian-context-ring__meter" viewBox="0 0 16 16" aria-hidden="true">
        <circle {...RING_CIRCLE} className="meridian-context-ring__track" />
        <circle
          {...RING_CIRCLE}
          className="meridian-context-ring__fill"
          strokeDasharray={`${String(usedPercent)} ${String(RING_PATH_LENGTH)}`}
        />
        {boundPercent === undefined ? null : (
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
