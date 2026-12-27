import { useEffect, useRef, type ReactNode } from "react";

export function canScan(): Promise<boolean> {
  if (!scanner(window) || !navigator.mediaDevices?.getUserMedia) return Promise.resolve(false);
  return window.BarcodeDetector.getSupportedFormats().then(
    (formats) => formats.includes("qr_code"),
    () => false,
  );
}

/** The camera belongs only to the explicitly opened scanner. Read at most one frame
 * at a time and release the stream even if permission arrives after cancellation. */
export function ScanCode({
  onLink,
  onFailure,
}: {
  readonly onLink: (address: string) => void;
  readonly onFailure: () => void;
}): ReactNode {
  const video = useRef<HTMLVideoElement>(null);
  useEffect(() => {
    const view = video.current;
    if (!view || !scanner(window)) return;
    const { BarcodeDetector } = window;
    let active = true;
    let stream: MediaStream | undefined;
    let frame: number | undefined;
    const stop = () => {
      active = false;
      if (frame !== undefined) view.cancelVideoFrameCallback(frame);
      view.srcObject = null;
      stream?.getTracks().forEach((track) => track.stop());
    };
    const fail = () => {
      if (!active) return;
      stop();
      onFailure();
    };
    async function scan(view: HTMLVideoElement) {
      const detector = new BarcodeDetector({ formats: ["qr_code"] });
      stream = await navigator.mediaDevices.getUserMedia({
        video: { facingMode: { ideal: "environment" } },
        audio: false,
      });
      if (!active) {
        stop();
        return;
      }
      view.srcObject = stream;
      await view.play();
      async function read() {
        const [first] = await detector.detect(view);
        if (!active) return;
        if (first) {
          stop();
          onLink(first.rawValue);
        } else {
          frame = view.requestVideoFrameCallback(() => void read().catch(fail));
        }
      }
      if (active) await read();
    }
    void scan(view).catch(fail);
    return stop;
  }, [onFailure, onLink]);
  return <video aria-label="Scan code" playsInline muted ref={video} />;
}

interface Scanner {
  new (options: { formats: string[] }): {
    detect(view: HTMLVideoElement): Promise<{ rawValue: string }[]>;
  };
  getSupportedFormats(): Promise<string[]>;
}

function scanner(source: Window): source is Window & { BarcodeDetector: Scanner } {
  return (
    "BarcodeDetector" in source &&
    typeof source.BarcodeDetector === "function" &&
    "getSupportedFormats" in source.BarcodeDetector &&
    "requestVideoFrameCallback" in HTMLVideoElement.prototype
  );
}
