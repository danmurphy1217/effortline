import { useCallback, useEffect, useRef, useState } from "react";
import {
  getSecureStorage,
  removeServiceLogin,
  saveServiceLogin,
  secureStorageMessage,
  syncMessage,
  syncService,
  type SecureStorageStatus,
  type Service,
  type ServiceStatus,
  type SignInEvent,
} from "./secureStorage";

export function LockIcon() {
  return (
    <svg
      viewBox="0 0 24 24"
      width="14"
      height="14"
      aria-hidden="true"
      focusable="false"
    >
      <rect
        x="5"
        y="11"
        width="14"
        height="10"
        rx="2"
        fill="none"
        stroke="currentColor"
        strokeWidth="2"
      />
      <path
        d="M8 11V8a4 4 0 0 1 8 0v3"
        fill="none"
        stroke="currentColor"
        strokeWidth="2"
        strokeLinecap="round"
      />
    </svg>
  );
}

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

/**
 * The Secure storage panel: each service with its login, and a login form for one. The form
 * says what the sign-in does before the login is saved (D14).
 */
export function SecureStoragePanel({
  storage,
  onClose,
}: {
  storage: SecureStorage;
  onClose: () => void;
}) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [adding, setAdding] = useState<ServiceStatus | null>(null);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [saving, setSaving] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  function showList() {
    setAdding(null);
    setUsername("");
    setPassword("");
    setMessage(null);
  }

  async function save(service: ServiceStatus) {
    setSaving(true);
    setMessage(null);
    try {
      const next = await saveServiceLogin(
        service.service,
        username,
        password,
        storage.signedIn,
      );
      storage.saved(service, next);
      showList();
    } catch (error) {
      setMessage(secureStorageMessage(service.name, error));
    } finally {
      setSaving(false);
    }
  }

  return (
    <dialog
      ref={dialogRef}
      className="key-dialog"
      aria-labelledby="secure-storage-title"
      onCancel={(event) => {
        event.preventDefault();
        if (saving) return;
        if (adding) showList();
        else onClose();
      }}
    >
      {adding ? (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            void save(adding);
          }}
        >
          <h2 id="secure-storage-title">Add your {adding.name} login</h2>
          <p className="model-notice">
            {adding.name} has no official way in for apps like this, so
            Effortline signs in the way its website does. {adding.name} could
            block this or flag your account. Your login stays encrypted in this
            Mac&apos;s Keychain and goes only to {adding.name}.
          </p>
          <input
            type="email"
            className="model-key"
            placeholder="Email"
            autoComplete="username"
            spellCheck={false}
            value={username}
            onChange={(event) => setUsername(event.target.value)}
            aria-label={`${adding.name} email`}
          />
          <input
            type="password"
            className="model-key"
            placeholder="Password"
            autoComplete="current-password"
            value={password}
            onChange={(event) => setPassword(event.target.value)}
            aria-label={`${adding.name} password`}
          />
          {message && (
            <p role="alert" className="install-error">
              {message}
            </p>
          )}
          <div className="key-dialog-actions">
            <button
              type="button"
              className="quiet"
              disabled={saving}
              onClick={showList}
            >
              Back
            </button>
            <button
              type="submit"
              className="primary"
              disabled={
                saving || username.trim().length === 0 || password.length === 0
              }
            >
              {saving ? "Checking…" : "Save and sync"}
            </button>
          </div>
        </form>
      ) : (
        <div className="secure-panel">
          <h2 id="secure-storage-title" className="secure-title">
            <LockIcon />
            Secure storage
          </h2>
          <p className="model-notice">
            Kept encrypted in this Mac&apos;s Keychain. Each login goes only to
            its own service.
          </p>
          <div className="secure-rows">
            {storage.status?.services.map((service) => (
              <div key={service.service} className="secure-row">
                <div className="secure-row-main">
                  <span className="secure-name">
                    {service.name}
                    {service.username && (
                      <span className="secure-username">
                        {service.username}
                      </span>
                    )}
                  </span>
                  {service.username ? (
                    <span className="secure-actions">
                      <button
                        type="button"
                        className="quiet small"
                        disabled={storage.syncing !== null}
                        onClick={() => void storage.sync(service)}
                      >
                        Sync now
                      </button>
                      <button
                        type="button"
                        className="quiet small"
                        disabled={storage.syncing !== null}
                        onClick={() => void storage.remove(service)}
                      >
                        Remove
                      </button>
                    </span>
                  ) : (
                    <button
                      type="button"
                      className="primary small"
                      onClick={() => setAdding(service)}
                    >
                      Add
                    </button>
                  )}
                </div>
                {storage.notes[service.service] && (
                  <p className="secure-note" role="status">
                    {storage.notes[service.service]}
                  </p>
                )}
              </div>
            ))}
          </div>
          <div className="key-dialog-actions">
            <button type="button" className="quiet" onClick={onClose}>
              Done
            </button>
          </div>
        </div>
      )}
    </dialog>
  );
}
