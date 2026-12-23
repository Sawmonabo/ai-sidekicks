// The app's logo mark: the app icon's own line drawing, read from the icon's source and painted as
// a mask, so the console never holds a second copy of the logo.

import "./LogoMark.css";

import appIconLinesUrl from "#build/icon.icon/Assets/tubes.svg?url";

/** The app's logo mark, hidden from assistive technology and out of the pointer's way. */
export function LogoMark({ variant }: { readonly variant?: "caption" }): React.JSX.Element {
  return (
    <span
      className="meridian-logo-mark"
      data-variant={variant}
      aria-hidden="true"
      style={{ maskImage: `url("${appIconLinesUrl}")` }}
    />
  );
}
