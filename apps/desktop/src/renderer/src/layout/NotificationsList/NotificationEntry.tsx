import type { AttentionItem } from "@ai-sidekicks/contracts/attention";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { RouteLink } from "#renderer/components/RouteLink/RouteLink.js";
import { moveWithinRow } from "#renderer/components/WindowedListRow/move-within-row.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatAge, formatZonedDateTime, formatWireString } from "#renderer/lib/wire/figures.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { attentionEntryPlace } from "./entry-place.js";
import { ReleaseNotesButton } from "#renderer/components/ReleaseNotesButton/ReleaseNotesButton.js";

/**
 * One entry, one line: a dot (waiting amber, done a hollow ring, failed a red mark), the name, the
 * daemon's state word verbatim and the age, whose hover label is the time it stands for. A link to
 * a run or a button to switch sessions, plain text without a destination, so the list never offers a
 * press that goes nowhere. A provider's update ends in `What's new`, which opens the provider's
 * release notes for the new build.
 */
export function NotificationEntry(props: {
  readonly item: AttentionItem;
  readonly machineName?: string | undefined;
  readonly tabIndex: number;
  readonly nowMilliseconds: number;
  readonly onOpen: ((place: AppRoute) => void) | undefined;
}): React.JSX.Element {
  const { item, onOpen } = props;
  const bridge = usePlatformBridge();
  const clockLocale = useClockLocale();
  const name = props.machineName && formatWireString(props.machineName);
  const body = (
    <>
      {item.trigger === "requestUpdated" ? (
        <Glyph name="repo" />
      ) : (
        <StatusDot state={entryState(item)} />
      )}
      <HoverLabel text={item.displayName} textRole="visible-text">
        <span className="meridian-attention__name">{item.displayName}</span>
      </HoverLabel>
      <HoverLabel text={item.stateWord} textRole="visible-text">
        <span className="meridian-attention__state">{item.stateWord}</span>
      </HoverLabel>
      <WireFigure
        value={formatAge(item.createdAt, props.nowMilliseconds)}
        hoverLabel={formatZonedDateTime(item.createdAt, clockLocale)}
      />
      {name ? (
        <HoverLabel text={name} textRole="visible-text">
          <span className="meridian-attention__state">{name}</span>
        </HoverLabel>
      ) : null}
    </>
  );
  const place = attentionEntryPlace(item);
  const action = {
    tabIndex: props.tabIndex,
    className: "meridian-attention__row meridian-attention__row--open",
  };
  const row =
    onOpen === undefined ? (
      <div className="meridian-attention__row">{body}</div>
    ) : place.kind === "workflows" ? (
      <RouteLink {...action} navigation={{ navigate: onOpen }} route={place}>
        {body}
      </RouteLink>
    ) : (
      <button
        type="button"
        {...action}
        onClick={() => {
          onOpen(place);
        }}
      >
        {body}
      </button>
    );
  const releaseNotesAddress =
    item.trigger === "providerBuild" ? item.providerBuild.releaseNotesAddress : undefined;
  if (releaseNotesAddress === undefined) {
    return row;
  }
  return (
    <div className="meridian-attention__line" onKeyDown={moveWithinRow}>
      {row}
      <ReleaseNotesButton
        onOpen={() => bridge.native.openExternal(releaseNotesAddress)}
        tabIndex={onOpen === undefined ? props.tabIndex : -1}
        className="meridian-attention__link"
      />
    </div>
  );
}

/** Which of the three dots an entry wears: actionable waits on the person, a failed run failed. */
function entryState(item: AttentionItem): "waiting" | "done" | "failed" {
  if (item.severity === "actionable") {
    return "waiting";
  }
  return item.trigger === "runFailed" ? "failed" : "done";
}
