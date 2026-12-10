// The window's toast stack at its bottom right: it draws nothing while it holds no toast.

import "./Toast.css";

/** Props for `ToastStack`. */
export interface ToastStackProps {
  /** The toasts, oldest first, so the newest sits at the bottom. */
  readonly children: React.ReactNode;
}

/** The column the window's toasts stack upward in from its bottom right. */
export function ToastStack(props: ToastStackProps): React.JSX.Element {
  return <div className="meridian-toast-stack">{props.children}</div>;
}
