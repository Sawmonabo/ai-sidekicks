/** JSON boundary shared by the control plane and clients checking signed statements. */
export function verifyAssertion(checkJson: string): Promise<string>;
export function verifyAuthentication(checkJson: string): Promise<string>;
export function verifyRegistration(checkJson: string): Promise<string>;
