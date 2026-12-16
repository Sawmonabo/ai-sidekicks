import { createServer } from "node:net";

/** A free loopback TCP port for a server about to start. */
export async function findFreePort(): Promise<number> {
  // A mirrored WSL network can refuse an ephemeral port reserved by the host at listen time.
  for (let attempt = 1; ; attempt++) {
    try {
      return await probeLoopbackPort();
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EADDRINUSE" || attempt >= 12) {
        throw error;
      }
    }
  }
}

function probeLoopbackPort(): Promise<number> {
  return new Promise<number>((resolve, reject) => {
    const server = createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => {
        if (address === null || typeof address === "string") {
          reject(new Error("the free-port probe has no TCP address"));
        } else {
          resolve(address.port);
        }
      });
    });
  });
}
