import "./SessionMark.css";

/** Only the mark changes color when a composer value differs for this session. */
export function SessionMark(): React.JSX.Element {
  return <span className="meridian-session-mark">session</span>;
}
