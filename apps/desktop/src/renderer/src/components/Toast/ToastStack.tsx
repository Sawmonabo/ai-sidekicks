// The window's toast stack at its bottom right: it draws nothing while it holds no toast.

import { overlayClassName } from "../OverlayPopups/overlay-class-name.js";
import "./Toast.css";

/** Props for `ToastStack`. */
export interface ToastStackProps {
  /** Newest first. The stack starts at the bottom so new results stay in reach. */
  readonly children: React.ReactNode;
  readonly isCovered: boolean;
}

/** The column the window's toasts stack upward in from its bottom right. */
export function ToastStack(props: ToastStackProps): React.JSX.Element {
  return (
    <div className={overlayClassName("meridian-toast-stack")} hidden={props.isCovered}>
      {props.children}
    </div>
  );
}
