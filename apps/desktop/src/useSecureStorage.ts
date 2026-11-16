import { useCallback, useEffect, useRef, useState } from "react";
import {
  getSecureStorage,
  removeServiceLogin,
  secureStorageMessage,
  syncMessage,
  syncService,
  type SecureStorageStatus,
  type Service,
  type ServiceStatus,
  type SignInEvent,
} from "./secureStorage";

export type SecureStorage = {
  status: SecureStorageStatus | null;
  syncing: Service | null;
  notes: Partial<Record<Service, string>>;
  sync: (service: ServiceStatus) => Promise<void>;
  remove: (service: ServiceStatus) => Promise<void>;
  saved: (service: ServiceStatus, next: SecureStorageStatus) => void;
  signedIn: (event: SignInEvent) => void;
};

/**
 * The logins for Garmin Connect and COROS, kept in the Keychain (D14). A COROS login syncs new
 * activities when it is saved and when the app starts.
 */
export function useSecureStorage(): SecureStorage {
  const [status, setStatus] = useState<SecureStorageStatus | null>(null);
  const [notes, setNotes] = useState<Partial<Record<Service, string>>>({});
  const [syncing, setSyncing] = useState<Service | null>(null);
  const launchSyncDone = useRef(false);

  const note = useCallback((service: Service, text: string) => {
    setNotes((current) => ({ ...current, [service]: text }));
  }, []);

  const sync = useCallback(
    async (service: ServiceStatus) => {
      setSyncing(service.service);
      note(service.service, `Syncing ${service.name}…`);
      try {
        const result = await syncService(service.service, (progress) => {
          note(
            service.service,
            `Syncing ${progress.done} of ${progress.total} from ${service.name}…`,
          );
        });
        note(service.service, syncMessage(service.name, result));
      } catch {
        note(service.service, "Effortline could not sync. Try again.");
      } finally {
        setSyncing(null);
      }
    },
    [note],
  );

  useEffect(() => {
    let active = true;
    void getSecureStorage()
      .then((loaded) => {
        if (!active) return;
        setStatus(loaded);
        // New activities arrive on launch for a service that syncs today.
        if (launchSyncDone.current) return;
        launchSyncDone.current = true;
        const coros = loaded.services.find(
          (service) => service.service === "coros" && service.username,
        );
        if (coros) void sync(coros);
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [sync]);

  const remove = useCallback(
    async (service: ServiceStatus) => {
      try {
        setStatus(await removeServiceLogin(service.service));
        note(service.service, `Removed your ${service.name} login.`);
      } catch (error) {
        note(service.service, secureStorageMessage(service.name, error));
      }
    },
    [note],
  );

  const saved = useCallback(
    (service: ServiceStatus, next: SecureStorageStatus) => {
      setStatus(next);
      const added = next.services.find(
        (entry) => entry.service === service.service,
      );
      if (service.service === "garmin")
        note("garmin", "Signing in to Garmin Connect…");
      else if (added) void sync(added);
    },
    [note, sync],
  );

  const signedIn = useCallback(
    (event: SignInEvent) =>
      note(
        event.service,
        event.status === "signed_in"
          ? "Signed in to Garmin Connect."
          : "Garmin Connect sign-in did not finish. Remove the login and add it again to retry.",
      ),
    [note],
  );

  return { status, syncing, notes, sync, remove, saved, signedIn };
}
