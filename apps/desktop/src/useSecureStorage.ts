import { useCallback, useEffect, useRef, useState } from "react";
import {
  getSecureStorage,
  getSyncStatus,
  listenToSyncStatus,
  removeServiceLogin,
  secureStorageMessage,
  syncNeedsAttention,
  syncService,
  type SecureStorageStatus,
  type Service,
  type ServiceStatus,
  type ServiceSyncStatus,
  type SignInEvent,
} from "./secureStorage";

export type SecureStorage = {
  status: SecureStorageStatus | null;
  syncing: Service | null;
  notes: Partial<Record<Service, string>>;
  /** How each service's last sync went, from launch, Sync now, or the hourly sync. */
  syncStatus: Partial<Record<Service, ServiceSyncStatus>>;
  /** The connected services whose last sync needs the athlete. */
  needsAttention: ServiceStatus[];
  /** Now, refreshed each minute, for "2 hours ago". */
  now: number;
  sync: (service: ServiceStatus) => Promise<void>;
  remove: (service: ServiceStatus) => Promise<void>;
  saved: (service: ServiceStatus, next: SecureStorageStatus) => void;
  signedIn: (event: SignInEvent) => void;
};

/**
 * The logins for Garmin Connect and COROS, kept in the Keychain (D14). Each service syncs new
 * activities when the app starts; COROS when its login is saved, and Garmin Connect once its
 * sign-in finishes. Rust also syncs each one every hour while the app is open and reports each
 * sync's start and result, so a failure shows even when no one pressed a button.
 */
export function useSecureStorage(): SecureStorage {
  const [status, setStatus] = useState<SecureStorageStatus | null>(null);
  const [notes, setNotes] = useState<Partial<Record<Service, string>>>({});
  const [syncing, setSyncing] = useState<Service | null>(null);
  const [syncStatus, setSyncStatus] = useState<
    Partial<Record<Service, ServiceSyncStatus>>
  >({});
  const [now, setNow] = useState(() => Date.now());
  const launchSyncDone = useRef(false);
  const statusRef = useRef<SecureStorageStatus | null>(null);
  statusRef.current = status;

  const note = useCallback((service: Service, text: string) => {
    setNotes((current) => ({ ...current, [service]: text }));
  }, []);
  const clearNote = useCallback((service: Service) => {
    setNotes((current) => {
      const next = { ...current };
      delete next[service];
      return next;
    });
  }, []);

  useEffect(() => {
    const tick = window.setInterval(() => setNow(Date.now()), 60_000);
    let active = true;
    void getSyncStatus()
      .then((views) => {
        if (!active) return;
        setSyncStatus(
          Object.fromEntries(
            views.flatMap((view) =>
              view.status ? [[view.service, view.status]] : [],
            ),
          ),
        );
      })
      .catch(() => {});
    const unlisten = listenToSyncStatus((view) => {
      setNow(Date.now());
      setSyncing((current) =>
        view.syncing ? view.service : current === view.service ? null : current,
      );
      const status = view.status;
      if (status)
        setSyncStatus((current) => ({ ...current, [view.service]: status }));
    });
    return () => {
      active = false;
      window.clearInterval(tick);
      void unlisten.then((stop) => stop()).catch(() => {});
    };
  }, []);

  const sync = useCallback(
    async (service: ServiceStatus) => {
      setSyncing(service.service);
      note(service.service, `Syncing ${service.name}…`);
      try {
        await syncService(service.service, (progress) => {
          note(
            service.service,
            `Syncing ${progress.done} of ${progress.total} from ${service.name}…`,
          );
        });
        // The saved status now says how it went, so the progress note goes.
        clearNote(service.service);
      } catch {
        note(service.service, "Effortline could not sync. Try again.");
      } finally {
        setSyncing(null);
      }
    },
    [note, clearNote],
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

  const needsAttention = (status?.services ?? []).filter(
    (service) =>
      service.username !== null &&
      syncNeedsAttention(syncStatus[service.service] ?? null),
  );
  return {
    status,
    syncing,
    notes,
    syncStatus,
    needsAttention,
    now,
    sync,
    remove,
    saved,
    signedIn,
  };
}
