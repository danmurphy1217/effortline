import { Channel, invoke } from "@tauri-apps/api/core";

// Secure storage for the logins of the services an athlete syncs from (D14). A login goes to Rust
// once, when the athlete saves it; it is kept in the Keychain and never returned.

export type Service = "garmin" | "coros";

export type SecureStorageError =
  | "invalid_request"
  | "locked"
  | "login_rejected"
  | "unreachable"
  | "keychain_unavailable";

export type ServiceStatus = {
  service: Service;
  name: string;
  /** The saved username, or null when no login is saved. */
  username: string | null;
};

export type SecureStorageStatus = {
  version: 1;
  status: "ok";
  services: ServiceStatus[];
};

type SecureStorageResponse =
  | SecureStorageStatus
  | { version: 1; status: "error"; code: SecureStorageError };

export type SignInEvent = {
  version: 1;
  service: Service;
  status: "signed_in" | "not_signed_in";
};

export type SyncError =
  | "invalid_request"
  | "locked"
  | "no_login"
  | "login_rejected"
  | "unreachable"
  | "sign_in_unfinished"
  | "service_changed"
  | "library_unavailable";

export type SyncResult =
  | {
      version: 1;
      status: "done";
      service: Service;
      imported: number;
      already_present: number;
      failed: number;
    }
  | { version: 1; status: "error"; code: SyncError };

export type SyncProgress = { version: 1; done: number; total: number };

/** A secure storage failure, with the code that names it. */
export class SecureStorageFailure extends Error {
  readonly code: SecureStorageError;

  constructor(code: SecureStorageError) {
    super(code);
    this.code = code;
  }
}

function settled(response: SecureStorageResponse): SecureStorageStatus {
  if (response.version !== 1)
    throw new Error("Unsupported secure storage response version");
  if (response.status === "error")
    throw new SecureStorageFailure(response.code);
  return response;
}

export async function getSecureStorage(): Promise<SecureStorageStatus> {
  return settled(
    await invoke<SecureStorageResponse>("secure_storage_status", {
      request: { version: 1 },
    }),
  );
}

/** Saves a login. A Garmin login then signs in to Garmin Connect, reported to `onSignIn`. */
export async function saveServiceLogin(
  service: Service,
  username: string,
  password: string,
  onSignIn: (event: SignInEvent) => void,
): Promise<SecureStorageStatus> {
  const channel = new Channel<SignInEvent>();
  channel.onmessage = onSignIn;
  return settled(
    await invoke<SecureStorageResponse>("save_service_login", {
      request: { version: 1, service, username, password },
      onSignIn: channel,
    }),
  );
}

export async function removeServiceLogin(
  service: Service,
): Promise<SecureStorageStatus> {
  return settled(
    await invoke<SecureStorageResponse>("remove_service_login", {
      request: { version: 1, service },
    }),
  );
}

export async function syncService(
  service: Service,
  onProgress: (progress: SyncProgress) => void,
): Promise<SyncResult> {
  const channel = new Channel<SyncProgress>();
  channel.onmessage = onProgress;
  return await invoke<SyncResult>("sync_service", {
    request: { version: 1, service },
    onProgress: channel,
  });
}

export function secureStorageMessage(name: string, error: unknown): string {
  const code = error instanceof SecureStorageFailure ? error.code : null;
  switch (code) {
    case "invalid_request":
      return "Enter your email and password.";
    case "locked":
      return "Unlock Effortline first.";
    case "login_rejected":
      return `${name} did not accept this login. Check it and try again.`;
    case "unreachable":
      return `Effortline could not reach ${name}. Check your connection and try again.`;
    case "keychain_unavailable":
      return "Effortline could not use your Keychain for this login.";
    default:
      return "Effortline could not save this login. Try again.";
  }
}

export function syncMessage(name: string, result: SyncResult): string {
  if (result.status === "done") {
    const added =
      result.imported === 0
        ? `${name} is up to date.`
        : `Added ${result.imported} new ${result.imported === 1 ? "activity" : "activities"} from ${name}.`;
    return result.failed === 0
      ? added
      : `${added} ${result.failed} could not be read.`;
  }
  switch (result.code) {
    case "sign_in_unfinished":
      return `${name} needs you to finish signing in. Use Sync now to try again.`;
    case "service_changed":
      return `${name} did not answer as expected, so Effortline could not sync. Try again later.`;
    case "no_login":
      return `Add your ${name} login first.`;
    case "login_rejected":
      return `${name} did not accept the saved login. Remove it and add it again.`;
    case "unreachable":
      return `Effortline could not reach ${name}. Try again later.`;
    case "locked":
      return "Unlock Effortline first.";
    default:
      return "Effortline could not sync. Try again.";
  }
}
