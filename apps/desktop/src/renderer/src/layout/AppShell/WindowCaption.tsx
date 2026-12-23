import { useCallback, useEffect } from "react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { LogoMark } from "#renderer/components/LogoMark/LogoMark.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import "./WindowCaption.css";

/** The application menu and the focused view's title beside the native window controls. */
export function WindowCaption({
  appTitle,
  title,
  windowId,
}: {
  readonly appTitle: string;
  readonly title: string;
  readonly windowId: string;
}): React.JSX.Element {
  const owner = useOwnerWindow();
  const bridge = usePlatformBridge();
  const showMenu = useCallback(() => {
    bridge.window.showApplicationMenu(windowId).catch((error: unknown) => {
      recordRejectedRequest("layout/WindowCaption", "open-application-menu", error);
    });
  }, [bridge, windowId]);

  // Only a lone Alt opens the menu. Chords, Alt-clicks and switching windows cancel it.
  useEffect(() => {
    let pending = false;
    const cancel = (): void => {
      pending = false;
    };
    const press = (event: KeyboardEvent): void => {
      if (event.repeat) return;
      pending =
        event.key === "Alt" &&
        event.code !== "AltRight" &&
        !event.defaultPrevented &&
        !event.ctrlKey &&
        !event.metaKey &&
        !event.shiftKey;
    };
    const release = (event: KeyboardEvent): void => {
      if (pending && event.key === "Alt" && !event.defaultPrevented) showMenu();
      cancel();
    };
    owner.addEventListener("keydown", press, true);
    owner.addEventListener("keyup", release);
    owner.addEventListener("pointerdown", cancel, true);
    owner.addEventListener("blur", cancel);
    return () => {
      owner.removeEventListener("keydown", press, true);
      owner.removeEventListener("keyup", release);
      owner.removeEventListener("pointerdown", cancel, true);
      owner.removeEventListener("blur", cancel);
    };
  }, [owner, showMenu]);

  return (
    <div className="meridian-caption">
      <button
        type="button"
        className="meridian-caption__brand"
        aria-label={`${appTitle} menu`}
        aria-haspopup="menu"
        onClick={showMenu}
      >
        <LogoMark variant="caption" />
        <span className="meridian-caption__name">{appTitle}</span>
        <Glyph name="chevron-down" size={GLYPH_SIZE_ROW} />
      </button>
      {title === appTitle ? null : (
        <span className="meridian-caption__title" aria-hidden="true">
          {title}
        </span>
      )}
    </div>
  );
}
