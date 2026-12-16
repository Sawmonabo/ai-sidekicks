import "./BackgroundMark.css";

/** A command or helper its caller no longer waits on. The separator belongs to the mark. */
export function BackgroundMark(props: { readonly children?: React.ReactNode }): React.JSX.Element {
  return (
    <>
      <span className="meridian-background-mark">
        in background{props.children === undefined ? "" : " · "}
      </span>
      {props.children}
    </>
  );
}
