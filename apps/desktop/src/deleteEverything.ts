import { invoke } from "@tauri-apps/api/core";

// Delete everything (D14): the library with its activities, original files, and chat; its
// Keychain key; the Garmin and COROS logins; and the API keys and model choice. Rust does it all.

export type DeleteError =
  | "invalid_request"
  | "locked"
  | "busy"
  | "library_not_deleted"
  | "secrets_not_deleted";

type DeleteResponse =
  | { version: 1; status: "deleted" }
  | { version: 1; status: "error"; code: DeleteError };

/** A deletion failure, with the code that names it. */
export class DeleteFailure extends Error {
  readonly code: DeleteError;

  constructor(code: DeleteError) {
    super(code);
    this.code = code;
  }
}

export async function deleteEverything(): Promise<void> {
  const response = await invoke<DeleteResponse>("delete_everything", {
    request: { version: 1 },
  });
  if (response.version !== 1)
    throw new Error("Unsupported delete response version");
  if (response.status === "error") throw new DeleteFailure(response.code);
}

/** What to tell the athlete when a deletion stops. */
export function deleteMessage(error: unknown): string {
  if (!(error instanceof DeleteFailure))
    return "Effortline could not delete everything. Try again.";
  switch (error.code) {
    case "locked":
      return "Unlock Effortline, then try again.";
    case "busy":
      return "A sync or an import is running. Try again when it ends.";
    case "library_not_deleted":
      return "Some library files could not be deleted. Try again.";
    case "secrets_not_deleted":
      return "Your library is deleted, but a login or key could not be removed from the Keychain. Try again.";
    case "invalid_request":
      return "Effortline could not delete everything. Try again.";
  }
}
