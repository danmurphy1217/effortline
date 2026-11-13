import { invoke } from "@tauri-apps/api/core";

// The optional remote model (D13). The key goes to Rust once, when the athlete saves it; it is
// kept in the Keychain and never returned.

export type RemoteSettingsError =
  | "invalid_request"
  | "locked"
  | "key_rejected"
  | "unreachable"
  | "keychain_unavailable"
  | "settings_unavailable";

export type RemoteModelStatus = {
  version: 1;
  status: "ok";
  enabled: boolean;
  provider: "openai";
  model: string;
};

type RemoteModelResponse =
  | RemoteModelStatus
  | { version: 1; status: "error"; code: RemoteSettingsError };

/** A settings failure, with the code that names it. */
export class RemoteSettingsFailure extends Error {
  readonly code: RemoteSettingsError;

  constructor(code: RemoteSettingsError) {
    super(code);
    this.code = code;
  }
}

/** Throws a `RemoteSettingsFailure`, so callers show one message per failure. */
function settled(response: RemoteModelResponse): RemoteModelStatus {
  if (response.version !== 1)
    throw new Error("Unsupported model settings response version");
  if (response.status === "error")
    throw new RemoteSettingsFailure(response.code);
  return response;
}

export async function getRemoteModelStatus(): Promise<RemoteModelStatus> {
  return settled(
    await invoke<RemoteModelResponse>("remote_model_status", {
      request: { version: 1 },
    }),
  );
}

export async function saveRemoteApiKey(
  apiKey: string,
): Promise<RemoteModelStatus> {
  return settled(
    await invoke<RemoteModelResponse>("save_remote_api_key", {
      request: { version: 1, api_key: apiKey },
    }),
  );
}

export async function switchToLocalModel(
  removeKey: boolean,
): Promise<RemoteModelStatus> {
  return settled(
    await invoke<RemoteModelResponse>("use_local_model", {
      request: { version: 1, remove_key: removeKey },
    }),
  );
}

export function remoteSettingsMessage(error: unknown): string {
  const code = error instanceof RemoteSettingsFailure ? error.code : null;
  switch (code) {
    case "invalid_request":
      return "Paste a valid OpenAI API key.";
    case "locked":
      return "Unlock Effortline first.";
    case "key_rejected":
      return "OpenAI did not accept this key. Check it and try again.";
    case "unreachable":
      return "Effortline could not reach OpenAI. Check your connection and try again.";
    case "keychain_unavailable":
      return "Effortline could not use your Keychain for the key.";
    default:
      return "Effortline could not save this setting. Try again.";
  }
}
