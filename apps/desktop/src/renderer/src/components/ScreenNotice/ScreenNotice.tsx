// A whole-screen empty state, composed rather than left in flow. `Nothing`'s `empty` arm is a quiet
// line for a list with no rows; the same line pinned top-left in a full window reads as unfinished
// paint. This wrapper centers the copy on a measure and pairs it with the one control that always
// works, the command palette chord.
//
// Shared because `app/AppRouter.tsx` and `registries/screens/PendingScreenBody.tsx` both draw
// through it; a feature cannot import `app/`, so it sits with `Nothing` and `InlineRefusal`.

import "./ScreenNotice.css";

import { useContext } from "react";
import { BoundChordContext, ChordHint } from "../ChordHint/ChordHint.js";

/** Centers `children` on a measure with the command palette hint beneath. */
export function ScreenNotice(props: { readonly children?: React.ReactNode }): React.JSX.Element {
  const chord = useContext(BoundChordContext)?.("app.palette");
  return (
    <div className="meridian-screen-notice">
      <div className="meridian-screen-notice__body">{props.children}</div>
      {chord ? (
        <p className="meridian-screen-notice__hint">
          <ChordHint chord={chord} /> opens the command palette.
        </p>
      ) : null}
    </div>
  );
}
