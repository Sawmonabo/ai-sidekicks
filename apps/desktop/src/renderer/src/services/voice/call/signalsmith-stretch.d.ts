declare module "signalsmith-stretch" {
  interface StretchNode extends AudioWorkletNode {
    start(when: undefined, offset: number, duration: undefined, rate: number): Promise<void>;
    addBuffers(channels: Float32Array[], transfer: Transferable[]): Promise<number>;
    dropBuffers(through: number): Promise<void>;
    setUpdateInterval(interval: number, update: (seconds: number) => void): Promise<void>;
  }
  const createNode: {
    (context: AudioContext, options: AudioWorkletNodeOptions): Promise<StretchNode>;
    moduleUrl: string;
  };
  export default createNode;
}
