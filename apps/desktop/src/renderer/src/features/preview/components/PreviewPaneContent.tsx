import "./PreviewPaneContent.css";

import { useContext, useState, useEffect, useCallback, useId, useRef } from "react";
import { CoarsePointerContext } from "#renderer/components/OwnerWindow/context.js";
import { useExternalAddress } from "#renderer/services/daemon/preview/hooks/useExternalAddress.js";
import { RemotePage } from "#renderer/components/RemotePage/RemotePage.js";
import type { PageMenu, RemotePageSource } from "#renderer/components/RemotePage/source.js";

import {
  PREVIEW_ADDRESS_REFUSED_CODE,
  type PreviewPageId,
} from "@ai-sidekicks/contracts/preview/methods";

import type { PageHost } from "../geometry/page-host.js";
import {
  addressFieldSubmission,
  addressFieldValue,
  editingAddressField,
  FOLLOWING_ADDRESS_FIELD,
  isFileAddress,
} from "../address-field-model.js";
import type { PreviewPaneActs } from "../hooks/usePreviewPaneActs.js";
import type { PageMarks } from "../hooks/usePageMarks.js";
import { MarksToolbar, MarksOverlay } from "./Marks.js";
import { type NavigationReading } from "../types.js";
import { offerInspector } from "../contributions/keybindings.js";
import { showsPageTabs, type PageListReading } from "../page-list-reading.js";
import { PageTabStrip } from "./PageTab/PageTabStrip.js";
import { matchesApplicationKey } from "#renderer/registries/keybindings/chord.js";
import { useViewDismissal } from "#renderer/hooks/useViewDismissal.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { PREVIEW_ZOOM_KEYS } from "../handback/chord/mirror.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import { useGeometryPublisher } from "../hooks/useGeometryPublisher.js";
import { usePaneAddressField } from "../hooks/usePaneAddressField.js";
import type { PreviewConditions, PreviewPicture } from "#shared/preview.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { AddressLineButton } from "./AddressLineButton.js";
import { PaneFrame } from "#renderer/components/PaneFrame/PaneFrame.js";
import { type PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import type { PreviewPaneRejectionFallback } from "../pane-refusals.js";

/** What the control that hands the page to the system browser refuses with. */
const OPEN_EXTERNAL_FALLBACK: PreviewPaneRejectionFallback = {
  code: "open-external-failed",
  detail: "The system browser could not be reached from this window.",
};

// Why Back or Forward is grayed, read from the page's own history.
const NO_EARLIER_PAGE = "No earlier page to go back to.";
const NO_LATER_PAGE = "No later page to go forward to.";

/** The page acts the pane's controls dispatch. */
export interface PreviewChromeActs {
  readonly navigate: (url: string) => void;
  readonly goBack: () => void;
  readonly goForward: () => void;
  readonly reload: () => void;
  readonly selectPage: (pageId: PreviewPageId) => void;
  readonly closePage: (pageId: PreviewPageId) => void;
  /** Moves a page within the strip; answers the refusal when the move was refused. */
  readonly reorderPage: (pageId: PreviewPageId, toIndex: number) => Promise<Refusal | undefined>;
}

/** What the pane's content draws from, beside the pane layout's context. */
export interface PreviewPaneContentProps extends PaneContextOf<"browser"> {
  /** Where the page is, and whether it can go back or forward. */
  readonly navigation: NavigationReading;
  /** The pages the session owns. */
  readonly pages: PageListReading;
  /** What each control does when pressed. */
  readonly acts: PreviewChromeActs;
  /** Where the pane's rectangle goes. */
  readonly pageHost: PageHost;
  readonly feedback: PreviewPaneActs;
  readonly remote?: RemotePageSource | undefined;
  readonly machine?: string | undefined;
  readonly claimed?: (event: KeyboardEvent) => boolean;
  readonly root?: React.RefObject<HTMLDivElement | null>;
  readonly inspect?: () => void;
  readonly zoom?: (change: -1 | 0 | 1) => void;
  readonly movedFrom?: number | undefined;
  readonly conditions?: PreviewConditions | undefined;
  readonly motion?: PreviewPicture | undefined;
  readonly fill?: () => void;
  readonly marks?: PageMarks;
  readonly children?: React.ReactNode;
}

/** The address line, tab strip and viewport a native view is placed over. */
export function PreviewPaneContent(props: PreviewPaneContentProps): React.JSX.Element {
  const { bridge, paneId, navigation, pages, acts, pageHost } = props;
  const coarse = useContext(CoarsePointerContext);
  const geometry = useGeometryPublisher(bridge, paneId, pageHost);
  const { refusal, run: runAct, refuseLocally, control } = props.feedback;
  const line = refusal && (
    <InlineRefusal
      {...refusal}
      attempt={refusal}
      isQuiet={refusal.code === PREVIEW_ADDRESS_REFUSED_CODE}
      isStanding={control === "move"}
    />
  );
  const addressFieldId = useId();
  const address = useRef<HTMLInputElement>(null);
  // Only a served reading reports a page; any other arm leaves the history controls disabled
  // and the address field with nothing to follow.
  const reported = navigation.kind === "served" ? navigation.state : undefined;
  const reportedUrl = reported?.address;
  const [menu, showMenu] = useState<PageMenu>();
  const openAddress = useExternalAddress(bridge, props.remote, menu?.linkUrl);
  const remoteOpen = useExternalAddress(bridge, props.remote, reportedUrl);
  const canOpen =
    reported &&
    !reported.released &&
    reportedUrl !== "about:blank" &&
    (!bridge.remote || remoteOpen);
  const { addressField, setAddressField } = usePaneAddressField(bridge, paneId, reported?.pageId);

  const { root, inspect } = props;
  useEffect(() => {
    if (root?.current && inspect) return offerInspector(root.current, inspect);
    return undefined;
  }, [root, inspect]);
  const dismissPreview = useViewDismissal("preview", (event) => {
    if (addressField.mode === "editing" && event.target === address.current) {
      return () => setAddressField(FOLLOWING_ADDRESS_FIELD);
    }
    if (!props.marks?.tool || !isVisibleKeyTarget(root?.current ?? address.current))
      return undefined;
    return () => props.marks?.resume();
  });
  const onKeyDown = (event: React.KeyboardEvent<HTMLElement>): void => {
    dismissPreview?.(event);
    if (event.defaultPrevented || event.nativeEvent.isComposing || !props.zoom) return;
    const zoom = PREVIEW_ZOOM_KEYS.find(({ key }) => matchesApplicationKey(event.nativeEvent, key));
    if (!zoom) return;
    props.zoom(zoom.change);
    event.preventDefault();
    event.stopPropagation();
  };
  const openInSystemBrowser = useCallback((): void => {
    const url = reportedUrl;
    if (url === undefined) {
      refuseLocally("no-current-page", "Preview has no page to open in the browser.");
      return;
    }
    runAct(async () => {
      await bridge.native.openExternal(url);
      return undefined;
    }, OPEN_EXTERNAL_FALLBACK);
  }, [bridge, refuseLocally, reportedUrl, runAct]);

  const submitDestination = useCallback(
    (event: React.FormEvent<HTMLFormElement>): void => {
      event.preventDefault();
      const submitted = addressFieldSubmission(addressField, reportedUrl);
      if (
        isFileAddress(submitted) &&
        !(reportedUrl && submitted.startsWith("/") && !submitted.startsWith("//"))
      ) {
        // The draft is kept so the person can correct it; returning to following would replace
        // what they typed with the location they are still on.
        refuseLocally("file-address", "The address field takes web destinations only");
        return;
      }
      setAddressField(FOLLOWING_ADDRESS_FIELD);
      acts.navigate(submitted);
    },
    [acts, addressField, refuseLocally, reportedUrl, setAddressField],
  );

  const turning = reported?.loadState.kind === "loading" && !showsPageTabs(pages);

  return (
    <PaneFrame kind="browser" onKeyDownCapture={onKeyDown}>
      <div className="meridian-preview-pane" ref={root} data-preview-pane="" tabIndex={-1}>
        <form
          onSubmit={submitDestination}
          className="meridian-preview-chrome"
          data-remote={props.machine !== undefined || undefined}
        >
          <AddressLineButton
            label="Back"
            glyph="chevron-left"
            unavailableReason={(reported?.backDepth ?? 0) === 0 ? NO_EARLIER_PAGE : undefined}
            onActivate={acts.goBack}
          />
          <AddressLineButton
            label="Forward"
            glyph="chevron-right"
            unavailableReason={(reported?.forwardDepth ?? 0) === 0 ? NO_LATER_PAGE : undefined}
            onActivate={acts.goForward}
          />
          <AddressLineButton
            label="Reload"
            glyph="reload"
            loading={turning}
            disabled={reported === undefined}
            onActivate={acts.reload}
          />
          <label htmlFor={addressFieldId} className="meridian-visually-hidden">
            Address
          </label>
          <input
            ref={address}
            data-dismiss-full-width=""
            id={addressFieldId}
            type="text"
            inputMode="url"
            spellCheck={false}
            value={addressFieldValue(addressField, reportedUrl)}
            placeholder="Type a destination"
            onChange={(event) => {
              setAddressField(editingAddressField(event.target.value));
            }}
            className="meridian-preview-chrome__address"
          />
          {props.movedFrom === undefined ? null : (
            <small className="meridian-preview-pane__origin">({props.movedFrom} was in use)</small>
          )}
          {props.conditions && (props.conditions.size || props.conditions.offline) ? (
            <>
              <Chip
                mono
                label={[
                  props.conditions.size
                    ? `${props.conditions.size.width} × ${props.conditions.size.height}`
                    : undefined,
                  props.conditions.offline ? "Offline" : undefined,
                ]
                  .filter(Boolean)
                  .join(" · ")}
              />
              {props.conditions.size && props.fill ? (
                <AddressLineButton label="Fill pane" onActivate={props.fill} />
              ) : null}
            </>
          ) : null}
          {props.machine ? (
            <span className="meridian-preview-pane__origin">Runs on {props.machine}</span>
          ) : null}
          {coarse && props.remote ? (
            <AddressLineButton
              label="Type"
              onActivate={props.remote.type}
              disabled={!!props.marks?.tool}
            />
          ) : null}
          {props.marks ? <MarksToolbar marks={props.marks} /> : null}
          {canOpen ? (
            <AddressLineButton
              label="Open in browser"
              glyph="external"
              onActivate={remoteOpen ?? openInSystemBrowser}
            />
          ) : null}
        </form>
        {control === "address" && line}

        <PageTabStrip
          reading={pages}
          onSelect={acts.selectPage}
          onClose={acts.closePage}
          onReorder={acts.reorderPage}
        />
        {control !== "address" && line}

        {props.marks?.saveRefusal && (
          <InlineRefusal
            code="draft-save-failed"
            detail={refusedActWords("save draft", props.marks.saveRefusal)}
            attempt={props.marks.saveRefusal}
          />
        )}

        <div
          ref={geometry.hostRef}
          data-pane-viewport={paneId}
          className="meridian-preview-pane__viewport"
        >
          {props.children}
          {props.remote && reported && props.machine && props.claimed ? (
            <RemotePage
              key={reported.pageId}
              machine={props.machine}
              source={props.remote}
              menu={menu}
              showMenu={showMenu}
              openAddress={menu?.linkUrl === undefined ? remoteOpen : openAddress}
              blocked={!!props.marks?.tool}
              claimed={props.claimed}
              navigation={{
                back: reported.backDepth > 0 ? acts.goBack : undefined,
                forward: reported.forwardDepth > 0 ? acts.goForward : undefined,
                reload: acts.reload,
              }}
            />
          ) : null}
          {props.marks ? <MarksOverlay marks={props.marks} motion={props.motion} /> : null}
          {geometry.outcome?.status === "suppressed" ? (
            <Nothing
              kind="not-checked"
              placement="block"
              title="No page is shown here"
              detail={geometry.outcome.refusal.detail}
            />
          ) : null}
        </div>
      </div>
    </PaneFrame>
  );
}
