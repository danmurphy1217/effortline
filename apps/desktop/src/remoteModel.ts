import { invoke } from "@tauri-apps/api/core";

// The optional remote models (D13). Rust owns the list of models. A key goes to Rust once, when
// the athlete saves it; it is kept in the Keychain and never returned.

export type RemoteSettingsError =
  | "invalid_request"
  | "locked"
  | "key_rejected"
  | "unreachable"
  | "no_key"
  | "keychain_unavailable"
  | "settings_unavailable";

export type Provider = "openai" | "anthropic";

export type RemoteModelOption = { id: string; name: string; detail: string };

/** How the model on this Mac answers: fast, or thinking first. */
export type LocalMode = "fast" | "thinking";

export type LocalModelOption = {
  mode: LocalMode;
  name: string;
  detail: string;
};

export type ProviderStatus = {
  provider: Provider;
  name: string;
  /** A key is saved, so this provider's models can be chosen without pasting it. */
  key_saved: boolean;
  models: RemoteModelOption[];
};

export type RemoteModelStatus = {
  version: 1;
  status: "ok";
  /** The remote model the chat uses, or null for the model on this Mac. */
  selected: string | null;
  /** How the model on this Mac answers when it is the one in use. */
  local_mode: LocalMode;
  local_models: LocalModelOption[];
  providers: ProviderStatus[];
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

async function command<Request extends object>(
  name: string,
  request: Request,
): Promise<RemoteModelStatus> {
  return settled(
    await invoke<RemoteModelResponse>(name, {
      request: { version: 1, ...request },
    }),
  );
}

export function getRemoteModelStatus(): Promise<RemoteModelStatus> {
  return command("remote_model_status", {});
}

/** Checks the key with the model's provider, saves it, and uses the model. */
export function saveRemoteApiKey(
  model: string,
  apiKey: string,
): Promise<RemoteModelStatus> {
  return command("save_remote_api_key", { model, api_key: apiKey });
}

/** Uses a model whose provider already has a saved key. */
export function switchToRemoteModel(model: string): Promise<RemoteModelStatus> {
  return command("use_remote_model", { model });
}

export function switchToLocalModel(
  mode: LocalMode,
): Promise<RemoteModelStatus> {
  return command("use_local_model", { mode });
}

export function removeRemoteApiKey(
  provider: Provider,
): Promise<RemoteModelStatus> {
  return command("remove_remote_api_key", { provider });
}

/** The name of the model the chat uses, or null before the status loads. */
export function selectedModelName(
  status: RemoteModelStatus | null,
): string | null {
  if (!status) return null;
  if (!status.selected)
    return (
      status.local_models.find((model) => model.mode === status.local_mode)
        ?.name ?? null
    );
  for (const provider of status.providers)
    for (const model of provider.models)
      if (model.id === status.selected) return model.name;
  return status.selected;
}

/** The provider of the selected remote model, such as "OpenAI", or null for the local model. */
export function selectedProviderName(
  status: RemoteModelStatus | null,
): string | null {
  if (!status?.selected) return null;
  return (
    status.providers.find((provider) =>
      provider.models.some((model) => model.id === status.selected),
    )?.name ?? null
  );
}

export function remoteSettingsMessage(error: unknown): string {
  const code = error instanceof RemoteSettingsFailure ? error.code : null;
  switch (code) {
    case "invalid_request":
      return "Paste a valid API key.";
    case "locked":
      return "Unlock Effortline first.";
    case "key_rejected":
      return "The provider did not accept this key. Check it and try again.";
    case "unreachable":
      return "Effortline could not reach the provider. Check your connection and try again.";
    case "no_key":
      return "Paste your API key to use this model.";
    case "keychain_unavailable":
      return "Effortline could not use your Keychain for the key.";
    default:
      return "Effortline could not save this setting. Try again.";
  }
}
