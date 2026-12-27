import "./RemotePage.css";
import { useLayoutEffect, useRef, useState } from "react";
import { Menu } from "@base-ui/react/menu";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useExternalAddress } from "./hooks/useExternalAddress.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useDaemonStartAction } from "#renderer/hooks/useDaemonStartAction.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import type { HeldFile, FilePress, PageInput, PageMenu, RemotePageSource } from "./source.js";
import { followKeyboard } from "./keyboard.js";
import { followPointer } from "./pointer.js";

/** An image of the running browser. No browser document or system clipboard crosses the channel. */
export function RemotePage({
  source,
  machine,
  claimed,
  navigation,
  blocked,
}: {
  readonly blocked?: boolean;
  readonly source: RemotePageSource;
  readonly machine: string;
  readonly claimed?: (event: KeyboardEvent) => boolean;
  readonly navigation?: {
    readonly back: (() => void) | undefined;
    readonly forward: (() => void) | undefined;
    readonly reload: () => void;
    readonly address: string;
  };
}): React.JSX.Element {
  const picture = useRef<HTMLCanvasElement>(null);
  const keyboard = useRef<HTMLTextAreaElement>(null);
  const keys = useLatestRef(claimed);
  const name = useLatestRef(machine);
  const [held, hold] = useState<HeldFile>();
  const [picker, choose] = useState<FilePress>();
  const [report, setReport] = useState<{ detail: string; retry: boolean }>();
  const [menu, showMenu] = useState<PageMenu>();
  const [input, setInput] = useState<PageInput | null>();
  const [attempt, retry] = useState(0);
  const restart = useDaemonStartAction(source.restart);
  useLayoutEffect(() => {
    const canvas = picture.current!;
    const field = keyboard.current!;
    const owner = canvas.ownerDocument;
    let close: (() => void) | undefined;
    let handlers: AbortController | undefined;
    const visible = (): void => {
      handlers?.abort();
      close?.();
      close = undefined;
      setInput(undefined);
      showMenu(undefined);
      setReport(undefined);
      if (owner.hidden) return;
      close = source.watch({
        canvas,
        field,
        report: (detail, retry = false) =>
          setReport((current) =>
            current?.retry && !retry ? current : detail ? { detail, retry } : undefined,
          ),
        hold,
        choose,
        machine: () => name.current,
        menu: showMenu,
        connected(current) {
          handlers?.abort();
          setInput(current ?? null);
          showMenu(undefined);
          if (!current) return;
          handlers = new AbortController();
          followPointer(canvas, current, handlers.signal);
          followKeyboard(
            { canvas, field },
            current,
            (event) => keys.current?.(event) ?? false,
            handlers.signal,
          );
        },
      });
    };
    visible();
    owner.addEventListener("visibilitychange", visible);
    return () => {
      owner.removeEventListener("visibilitychange", visible);
      handlers?.abort();
      close?.();
    };
  }, [source, attempt, keys, name]);
  const at = (): DOMRect => {
    const canvas = picture.current!;
    const bounds = canvas.getBoundingClientRect();
    return DOMRect.fromRect({
      x: bounds.x + ((menu?.point.x ?? 0) * bounds.width) / canvas.width,
      y: bounds.y + ((menu?.point.y ?? 0) * bounds.height) / canvas.height,
    });
  };
  const selection = menu?.selectionText;
  const link = menu?.linkUrl;
  const openAddress = useExternalAddress(
    usePlatformBridge(),
    source,
    menu ? (link ?? navigation?.address) : undefined,
  );
  return (
    <div className="meridian-remote-page" inert={blocked}>
      <canvas
        ref={picture}
        tabIndex={input ? 0 : -1}
        role="application"
        aria-label={`Preview on ${machine}`}
        data-hold-menu=""
      />
      <textarea
        ref={keyboard}
        tabIndex={-1}
        aria-label="Type in Preview"
        className="meridian-visually-hidden"
        spellCheck={false}
        autoComplete="off"
        autoCapitalize="off"
      />
      {input === undefined && !picker && !held ? (
        <span className="meridian-remote-page__notice">Loading…</span>
      ) : null}
      {input === null || report ? (
        <div className="meridian-remote-page__notice">
          {input === null ? (
            <InlineRefusal
              code="preview-unavailable"
              detail={`${machine} is not reachable.`}
              onTryAgain={() => {
                void restart().then(
                  () => retry((value) => value + 1),
                  () => setInput(null),
                );
              }}
            />
          ) : report ? (
            <InlineRefusal
              code="preview-unavailable"
              detail={report.detail}
              onTryAgain={report.retry ? () => retry((current) => current + 1) : undefined}
            />
          ) : null}
        </div>
      ) : null}
      {picker || held ? (
        <div className="meridian-remote-page__notice meridian-remote-page__decision">
          {picker ? (
            <button
              type="button"
              className="meridian-action-button"
              onClick={() => picker.respond(true)}
            >
              {picker.mode === "selectFolder"
                ? "Choose folder"
                : picker.mode === "selectMultiple"
                  ? "Choose files"
                  : "Choose file"}
            </button>
          ) : held ? (
            <>
              <span>
                <bdi>{held.name}</bdi> is ready to save
              </span>
              <button
                type="button"
                className="meridian-action-button"
                onClick={() => held.respond(true)}
              >
                Save
              </button>
            </>
          ) : null}
          <button
            type="button"
            className="meridian-action-button"
            onClick={() => (picker ?? held)?.respond(false)}
          >
            Cancel
          </button>
        </div>
      ) : null}
      {input && menu ? (
        <Menu.Root
          key={menu.messageId}
          open
          onOpenChange={(open) => {
            if (!open) {
              input.dismiss(menu);
              showMenu(undefined);
            }
          }}
        >
          <OverlayMenuPopup className="meridian-move-menu" anchor={{ getBoundingClientRect: at }}>
            {navigation?.back ? (
              <Menu.Item className="meridian-move-menu__row" onClick={navigation.back}>
                Back
              </Menu.Item>
            ) : null}
            {navigation?.forward ? (
              <Menu.Item className="meridian-move-menu__row" onClick={navigation.forward}>
                Forward
              </Menu.Item>
            ) : null}
            {navigation ? (
              <Menu.Item className="meridian-move-menu__row" onClick={navigation.reload}>
                Reload
              </Menu.Item>
            ) : null}
            {menu.isEditable && menu.canCut && menu.canCopy && selection ? (
              <Menu.Item
                className="meridian-move-menu__row"
                onClick={() => input.copy(selection, menu)}
              >
                Cut
              </Menu.Item>
            ) : null}
            {menu.canCopy && selection ? (
              <Menu.Item className="meridian-move-menu__row" onClick={() => input.copy(selection)}>
                Copy
              </Menu.Item>
            ) : null}
            {link ? (
              <Menu.Item className="meridian-move-menu__row" onClick={() => input.copy(link)}>
                Copy link
              </Menu.Item>
            ) : null}
            {menu.isEditable ? (
              <Menu.Item className="meridian-move-menu__row" onClick={() => input.paste(menu)}>
                Paste
              </Menu.Item>
            ) : null}
            <Menu.Item className="meridian-move-menu__row" onClick={() => input.selectAll(menu)}>
              Select all
            </Menu.Item>
            {openAddress ? (
              <Menu.Item className="meridian-move-menu__row" onClick={openAddress}>
                Open in the default browser
              </Menu.Item>
            ) : null}
          </OverlayMenuPopup>
        </Menu.Root>
      ) : null}
    </div>
  );
}
