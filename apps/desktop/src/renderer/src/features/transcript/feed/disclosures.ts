import { foldAdjacentReads } from "./read-fold.js";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { SEND_FAILED_ROW_TYPE } from "../system-messages/content.js";
import type { ViewportRow } from "../viewport/snapshot.js";
import { FilteredMap } from "../window/map-views.js";
import type { TranscriptWindowModel } from "../window/transcript-window.js";

/** Group after invisible events have left the list, before measuring or painting. */
export function foldDrawnSummaries(
  drawn: TranscriptWindowModel,
  opened: ReadonlySet<string>,
): TranscriptWindowModel {
  return foldAdjacentReads(foldDisclosures(drawn, opened), opened);
}

function foldDisclosures(
  drawn: TranscriptWindowModel,
  opened: ReadonlySet<string>,
): TranscriptWindowModel {
  if (!drawn.supersededRowIds.size && !drawn.deliveryByRowId?.size) {
    return drawn;
  }
  const viewportRows: ViewportRow[] = [];
  const rows: ProjectedTranscriptRow[] = [];
  const hidingKeyByRowId = new Map<string, string>();
  const labelByKey = new Map<string, string>();
  const mixed = mixedDeliveries(drawn);
  let group: { key: string; count: number; failure: string | undefined } | undefined;
  function finishGroup(): void {
    if (group !== undefined) {
      const { key, count, failure } = group;
      labelByKey.set(
        key,
        failure ??
          (count === 0
            ? "Undone"
            : `${formatCount(count)} ${count === 1 ? "message" : "messages"} undone`),
      );
      group = undefined;
    }
  }
  let position = 0;
  for (const identity of drawn.viewportRows) {
    const next = drawn.rows[position];
    const row = next?.id === identity.key ? next : undefined;
    if (row !== undefined) {
      position += 1;
    }
    const runKey = identity.parentKey ?? identity.key;
    const header = drawn.runGroupByHeaderKey.get(runKey);
    const isCut = drawn.supersededRowIds.has(row?.id ?? header?.headerRowId ?? identity.key);
    if (!isCut) {
      finishGroup();
      const delivery = drawn.deliveryByRowId?.get(header?.headerRowId ?? identity.key);
      if (delivery !== undefined && !mixed.has(delivery)) {
        if (!labelByKey.has(delivery)) {
          labelByKey.set(delivery, "Sidekick delivery");
          viewportRows.push({
            key: delivery,
            parentKey: undefined,
            rootCursor: identity.rootCursor,
          });
        }
        if (!opened.has(delivery)) {
          hidingKeyByRowId.set(identity.key, delivery);
          continue;
        }
      }
    } else {
      const payload = row?.type === SEND_FAILED_ROW_TYPE ? projectedPayload(row) : undefined;
      const failure =
        payload?.["isContextLimit"] === true ? readWireString(payload["label"]) : undefined;
      const user =
        row?.type === USER_MESSAGE_EVENT_TYPE && projectedPayload(row)["planMessage"] === undefined;
      if (group === undefined || failure || (group.failure && user && group.count > 0)) {
        finishGroup();
        group = { key: `undone:${identity.key}`, count: 0, failure };
        viewportRows.push({
          key: group.key,
          parentKey: undefined,
          rootCursor: identity.rootCursor,
        });
      }
      if (failure) {
        hidingKeyByRowId.set(identity.key, group.key);
        continue;
      }
      if (user) {
        group.count += 1;
      }
      if (!opened.has(group.key)) {
        hidingKeyByRowId.set(identity.key, group.key);
        continue;
      }
    }
    viewportRows.push(identity);
    if (row !== undefined) {
      rows.push(row);
    }
  }
  finishGroup();
  if (labelByKey.size === 0) {
    return drawn;
  }
  const stays = (key: string) => !hidingKeyByRowId.has(key);
  return {
    ...drawn,
    viewportRows,
    rows,
    rowsByKey: new FilteredMap(drawn.rowsByKey, stays),
    systemMessageByRowId: new FilteredMap(drawn.systemMessageByRowId, stays),
    disclosures: { labelByKey, hidingKeyByRowId },
  };
}

// A tool header can also own an unrelated notice, even while its members are folded.
// Keep that entire delivery visible rather than concealing the notice or orphaning a row.
function mixedDeliveries(drawn: TranscriptWindowModel): ReadonlySet<string> {
  const mixed = new Set<string>();
  const deliveries = drawn.deliveryByRowId;
  if (!deliveries?.size) return mixed;
  for (const [id, delivery] of deliveries) {
    const key = drawn.runGroupKeyByRowId.get(id);
    const group = key === undefined ? undefined : drawn.runGroupByHeaderKey.get(key);
    if (
      group &&
      (group.releasedEarlier ||
        group.releasedLater ||
        group.failedCount ||
        group.drawnRowPositions.some(
          (position) => deliveries.get(group.rowIds[position]!) !== delivery,
        ))
    )
      mixed.add(delivery);
  }
  return mixed;
}
