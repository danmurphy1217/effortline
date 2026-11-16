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

function LockIcon() {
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

/**
 * The popup that takes a service's login. It says what the sign-in does before the login is
 * saved (D14).
 */
function LoginDialog({
  service,
  onCancel,
  onSaved,
  onSignIn,
}: {
  service: ServiceStatus;
  onCancel: () => void;
  onSaved: (status: SecureStorageStatus) => void;
  onSignIn: (event: SignInEvent) => void;
}) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [saving, setSaving] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  async function save() {
    setSaving(true);
    setMessage(null);
    try {
      onSaved(
        await saveServiceLogin(service.service, username, password, onSignIn),
      );
    } catch (error) {
      setMessage(secureStorageMessage(service.name, error));
      setSaving(false);
    }
  }

  return (
    <dialog
      ref={dialogRef}
      className="key-dialog"
      aria-labelledby="login-dialog-title"
      onCancel={(event) => {
        event.preventDefault();
        if (!saving) onCancel();
      }}
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          void save();
        }}
      >
        <h2 id="login-dialog-title">Add your {service.name} login</h2>
        <p className="model-notice">
          {service.name} has no official way in for apps like this, so
          Effortline signs in the way its website does. {service.name} could
          block this or flag your account. Your login stays encrypted in this
          Mac&apos;s Keychain and goes only to {service.name}.
        </p>
        <input
          type="email"
          className="model-key"
          placeholder="Email"
          autoComplete="username"
          spellCheck={false}
          value={username}
          onChange={(event) => setUsername(event.target.value)}
          aria-label={`${service.name} email`}
        />
        <input
          type="password"
          className="model-key"
          placeholder="Password"
          autoComplete="current-password"
          value={password}
          onChange={(event) => setPassword(event.target.value)}
          aria-label={`${service.name} password`}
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
            onClick={onCancel}
          >
            Cancel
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
    </dialog>
  );
}

/**
 * Secure storage in the chat's bottom row: the logins for Garmin Connect and COROS, kept in the
 * Keychain (D14). A COROS login syncs new activities when it is saved and when the app starts.
 */
export function SecureStorageMenu() {
  const [open, setOpen] = useState(false);
  const [status, setStatus] = useState<SecureStorageStatus | null>(null);
  const [adding, setAdding] = useState<ServiceStatus | null>(null);
  const [notes, setNotes] = useState<Partial<Record<Service, string>>>({});
  const [syncing, setSyncing] = useState<Service | null>(null);
  const menuRef = useRef<HTMLDivElement>(null);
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

  useEffect(() => {
    if (!open) return;
    function onPointerDown(event: MouseEvent) {
      if (
        !(event.target instanceof Node) ||
        !menuRef.current?.contains(event.target)
      )
        setOpen(false);
    }
    function onKeyDown(event: globalThis.KeyboardEvent) {
      if (event.key === "Escape") setOpen(false);
    }
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [open]);

  async function remove(service: ServiceStatus) {
    try {
      setStatus(await removeServiceLogin(service.service));
      note(service.service, `Removed your ${service.name} login.`);
    } catch (error) {
      note(service.service, secureStorageMessage(service.name, error));
    }
  }

  function saved(service: ServiceStatus, next: SecureStorageStatus) {
    setAdding(null);
    setStatus(next);
    const added = next.services.find(
      (entry) => entry.service === service.service,
    );
    if (service.service === "garmin")
      note("garmin", "Signing in to Garmin Connect…");
    else if (added) void sync(added);
  }

  return (
    <div className="secure-menu" ref={menuRef}>
      <button
        type="button"
        className="model-button"
        aria-haspopup="dialog"
        aria-expanded={open}
        onClick={() => setOpen((shown) => !shown)}
      >
        <LockIcon />
        {syncing ? "Syncing…" : "Secure storage"}
      </button>
      {open && (
        <div
          className="model-popover secure-popover"
          role="dialog"
          aria-label="Secure storage"
        >
          <p className="model-group">Secure storage</p>
          <p className="secure-intro">
            Kept encrypted in this Mac&apos;s Keychain. Each login goes only to
            its own service.
          </p>
          {status?.services.map((service) => (
            <div key={service.service} className="secure-row">
              <div className="secure-row-main">
                <span className="model-option-name">{service.name}</span>
                {service.username ? (
                  <span className="secure-actions">
                    <span className="model-option-detail">
                      {service.username}
                    </span>
                    <button
                      type="button"
                      className="model-remove"
                      disabled={syncing !== null}
                      onClick={() => void sync(service)}
                    >
                      Sync now
                    </button>
                    <button
                      type="button"
                      className="model-remove"
                      disabled={syncing !== null}
                      onClick={() => void remove(service)}
                    >
                      Remove
                    </button>
                  </span>
                ) : (
                  <button
                    type="button"
                    className="quiet small"
                    onClick={() => {
                      setOpen(false);
                      setAdding(service);
                    }}
                  >
                    Add
                  </button>
                )}
              </div>
              {notes[service.service] && (
                <p className="secure-note" role="status">
                  {notes[service.service]}
                </p>
              )}
            </div>
          ))}
        </div>
      )}
      {adding && (
        <LoginDialog
          service={adding}
          onCancel={() => setAdding(null)}
          onSaved={(next) => saved(adding, next)}
          onSignIn={(event) =>
            note(
              event.service,
              event.status === "signed_in"
                ? "Signed in to Garmin Connect."
                : "Garmin Connect sign-in did not finish. Remove the login and add it again to retry.",
            )
          }
        />
      )}
    </div>
  );
}
