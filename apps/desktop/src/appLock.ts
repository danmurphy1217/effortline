import { invoke } from "@tauri-apps/api/core";

export type UnlockStatus =
  | "unlocked"
  | "cancelled"
  | "failed"
  | "unavailable"
  | "busy"
  | "invalid_request";

type UnlockResponse = { version: 1; status: UnlockStatus };

/** Ask macOS for Touch ID or the Mac password; the app stays locked until it succeeds. */
export async function unlockApp(): Promise<UnlockStatus> {
  const response = await invoke<UnlockResponse>("unlock_app", {
    request: { version: 1 },
  });
  if (response.version !== 1)
    throw new Error("Unsupported unlock response version");
  return response.status;
}

/** The lock screen's note after an attempt, or null when there is nothing to add. */
export function unlockMessage(status: UnlockStatus | null): string | null {
  switch (status) {
    case "unlocked":
    case "cancelled":
    case "busy":
      return null;
    case "failed":
      return "Effortline could not unlock. Try again.";
    default:
      return "macOS could not check that it is you. Try again.";
  }
}
