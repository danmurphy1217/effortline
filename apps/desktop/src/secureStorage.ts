import { Channel, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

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
      /** Files that are not readable activities. */
      unreadable: number;
      /** Files that did not come through; the next sync tries them again. */
      failed: number;
    }
  | { version: 1; status: "error"; code: SyncError };

/** How a service's last sync went, kept on this Mac so it survives a restart. */
export type SyncOutcome =
  | {
      status: "done";
      imported: number;
      already_present: number;
      unreadable: number;
      failed: number;
    }
  | { status: "error"; code: SyncError };

export type ServiceSyncStatus = {
  /** Unix milliseconds. */
  attempted_at: number;
  last_success_at: number | null;
  outcome: SyncOutcome;
};

export type ServiceStatusView = {
  service: Service;
  syncing: boolean;
  status: ServiceSyncStatus | null;
};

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

/** Each service's last sync, as the window opens. */
export async function getSyncStatus(): Promise<ServiceStatusView[]> {
  const response = await invoke<{
    version: 1;
    services: ServiceStatusView[];
  }>("sync_status", { request: { version: 1 } });
  if (response.version !== 1)
    throw new Error("Unsupported sync status response version");
  return response.services;
}

/** Each sync's start and end, including the hourly ones that run in the background. */
export function listenToSyncStatus(
  onStatus: (view: ServiceStatusView) => void,
): Promise<UnlistenFn> {
  return listen<ServiceStatusView>("sync-status", (event) =>
    onStatus(event.payload),
  );
}

/** Whether a service's last sync left something for the athlete to see or act on. */
export function syncNeedsAttention(status: ServiceSyncStatus | null): boolean {
  if (!status) return false;
  if (status.outcome.status === "done") return status.outcome.failed > 0;
  return status.outcome.code !== "locked" && status.outcome.code !== "no_login";
}

/** A past time as a person says it, such as "2 hours ago". */
export function timeAgo(at: number, now: number): string {
  const minutes = Math.floor((now - at) / 60_000);
  if (minutes < 1) return "just now";
  if (minutes < 60)
    return `${minutes} ${minutes === 1 ? "minute" : "minutes"} ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} ${hours === 1 ? "hour" : "hours"} ago`;
  const date = new Date(at).toLocaleDateString("en-US", {
    month: "short",
    day: "numeric",
  });
  return `on ${date}`;
}

function activities(count: number): string {
  return `${count} ${count === 1 ? "activity" : "activities"}`;
}

/** Why a sync stopped, and what the athlete can do. */
export function syncProblem(name: string, code: SyncError): string {
  switch (code) {
    case "unreachable":
      return `Effortline could not reach ${name}. It tries again every hour.`;
    case "sign_in_unfinished":
      return `${name} needs you to sign in again.`;
    case "login_rejected":
      return `${name} did not accept your saved login. Remove it and add it again.`;
    case "service_changed":
      return `${name} changed how its website works, so syncing stopped. Report it so we can fix it.`;
    case "no_login":
      return `Add your ${name} login first.`;
    case "locked":
      return "Unlock Effortline first.";
    case "invalid_request":
    case "library_unavailable":
      return "Effortline could not sync. Try again.";
  }
}

/** The line under a service in Sources: when it last synced, or why it did not. */
export function syncStatusLine(
  name: string,
  status: ServiceSyncStatus | null,
  now: number,
): string | null {
  if (!status) return null;
  const outcome = status.outcome;
  if (outcome.status === "error") {
    const last = status.last_success_at
      ? ` Last full sync ${timeAgo(status.last_success_at, now)}.`
      : "";
    return `Sync failed ${timeAgo(status.attempted_at, now)}. ${syncProblem(name, outcome.code)}${last}`;
  }
  const unreadable =
    outcome.unreadable > 0
      ? ` ${outcome.unreadable} ${outcome.unreadable === 1 ? "file was" : "files were"} not a readable activity.`
      : "";
  if (outcome.failed > 0)
    return `Synced ${timeAgo(status.attempted_at, now)}, but ${activities(outcome.failed)} did not come through. Effortline tries again next sync.${unreadable}`;
  return `Synced ${timeAgo(status.attempted_at, now)}.${unreadable}`;
}

/** The banner for a service whose last sync needs the athlete, or null. */
export function syncAlert(
  name: string,
  status: ServiceSyncStatus | null,
): string | null {
  if (!status || !syncNeedsAttention(status)) return null;
  const outcome = status.outcome;
  if (outcome.status === "done")
    return `${activities(outcome.failed)} from ${name} did not come through. Effortline tries again next sync.`;
  if (outcome.code === "unreachable")
    return `${name} did not sync: Effortline could not reach it. New activities may be missing until it does.`;
  return `${name} did not sync. ${syncProblem(name, outcome.code)}`;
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
