declare module "signalsmith-stretch" {
  export function workerProcessor(
    control: MessagePort,
    rate: number,
  ): (output: Float32Array) => void;
  export default function createNode(
    context: undefined,
    options: { controlPort: MessagePort },
  ): Promise<StretchNode>;
  interface StretchNode {
    start(when: undefined, offset: number, duration: undefined, rate: number): Promise<void>;
    addBuffers(channels: Float32Array[], transfer: Transferable[]): Promise<number>;
    dropBuffers(through: number): Promise<void>;
    setUpdateInterval(interval: number, update: (seconds: number) => void): Promise<void>;
  }
}
