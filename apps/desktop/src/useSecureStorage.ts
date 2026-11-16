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
 * The logins for Garmin Connect and COROS, kept in the Keychain (D14). Each service syncs new
 * activities when the app starts; COROS when its login is saved, and Garmin Connect once its
 * sign-in finishes.
 */
export function useSecureStorage(): SecureStorage {
  const [status, setStatus] = useState<SecureStorageStatus | null>(null);
  const [notes, setNotes] = useState<Partial<Record<Service, string>>>({});
  const [syncing, setSyncing] = useState<Service | null>(null);
  const launchSyncDone = useRef(false);
  const statusRef = useRef<SecureStorageStatus | null>(null);
  statusRef.current = status;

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
        // New activities arrive on launch, one service at a time.
        if (launchSyncDone.current) return;
        launchSyncDone.current = true;
        void (async () => {
          for (const service of loaded.services) {
            if (service.username) await sync(service);
          }
        })();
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
    (event: SignInEvent) => {
      const service = statusRef.current?.services.find(
        (entry) => entry.service === event.service,
      );
      if (event.status === "signed_in" && service) void sync(service);
      else
        note(
          event.service,
          "Garmin Connect sign-in did not finish. Remove the login and add it again to retry.",
        );
    },
    [note, sync],
  );

  return { status, syncing, notes, sync, remove, saved, signedIn };
}
