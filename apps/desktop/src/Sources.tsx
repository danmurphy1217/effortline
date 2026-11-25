import type { ExportSource } from "./exportImport";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  saveServiceLogin,
  secureStorageMessage,
  syncNeedsAttention,
  syncStatusLine,
  type ServiceStatus,
} from "./secureStorage";
import type { SecureStorage } from "./useSecureStorage";

/**
 * A service's row: connected, with its sync note, or a Connect button that opens its login
 * fields in place. The fields say what the sign-in does before the login is saved (D14).
 */
function ServiceRow({
  service,
  storage,
}: {
  service: ServiceStatus;
  storage: SecureStorage;
}) {
  const [adding, setAdding] = useState(false);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [saving, setSaving] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const status = storage.syncStatus[service.service] ?? null;
  // A note from what the athlete just did, else how the last sync went.
  const note =
    storage.notes[service.service] ??
    (service.username
      ? syncStatusLine(service.name, status, storage.now)
      : null);
  const attention =
    service.username !== null &&
    !storage.notes[service.service] &&
    syncNeedsAttention(status);

  function close() {
    setAdding(false);
    setUsername("");
    setPassword("");
    setMessage(null);
  }

  async function save() {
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
      close();
    } catch (error) {
      setMessage(secureStorageMessage(service.name, error));
    } finally {
      setSaving(false);
    }
  }

  return (
    <div className="setup-row">
      <div className="setup-row-main">
        <span className="setup-name">
          {service.name}
          {service.username && (
            <span className="setup-detail">✓ {service.username}</span>
          )}
        </span>
        {service.username ? (
          <span className="setup-actions">
            {service.username && (
              <button
                type="button"
                className="quiet small"
                disabled={storage.syncing !== null}
                onClick={() => void storage.sync(service)}
              >
                Sync now
              </button>
            )}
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
          !adding && (
            <button
              type="button"
              className="primary small"
              onClick={() => setAdding(true)}
            >
              Connect
            </button>
          )
        )}
      </div>
      {note && (
        <p
          className={attention ? "setup-note attention" : "setup-note"}
          role="status"
        >
          {note}
        </p>
      )}
      {adding && (
        <form
          className="setup-form"
          onSubmit={(event) => {
            event.preventDefault();
            void save();
          }}
        >
          <p className="setup-note">
            {service.name} has no official way in for apps like this, so
            Effortline signs in the way its website does. {service.name} could
            block this or flag your account.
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
          <div className="setup-form-actions">
            <button
              type="button"
              className="quiet small"
              disabled={saving}
              onClick={close}
            >
              Cancel
            </button>
            <button
              type="submit"
              className="primary small"
              disabled={
                saving || username.trim().length === 0 || password.length === 0
              }
            >
              {saving ? "Checking…" : "Save and connect"}
            </button>
          </div>
        </form>
      )}
    </div>
  );
}

/** Garmin Connect, COROS, and FIT files, each with its actions (D14). */
export function SourceRows({
  storage,
  importing,
  onAddFiles,
  onImportExport,
}: {
  storage: SecureStorage;
  importing: boolean;
  onAddFiles: () => void;
  onImportExport: (source: ExportSource) => void;
}) {
  return (
    <div className="setup-card">
      {(storage.status?.services ?? []).map((service) => (
        <ServiceRow key={service.service} service={service} storage={storage} />
      ))}
      <div className="setup-row">
        <div className="setup-row-main">
          <span className="setup-name">FIT files, any device</span>
          <button
            type="button"
            className="quiet small"
            disabled={importing}
            onClick={onAddFiles}
          >
            Add files
          </button>
        </div>
      </div>
      <div className="setup-row">
        <div className="setup-row-main">
          <span className="setup-name">Garmin or COROS export</span>
          <span className="setup-row-buttons">
            <button
              type="button"
              className="quiet small"
              disabled={importing}
              onClick={() => onImportExport("zip")}
            >
              Zip…
            </button>
            <button
              type="button"
              className="quiet small"
              disabled={importing}
              onClick={() => onImportExport("folder")}
            >
              Folder…
            </button>
          </span>
        </div>
      </div>
    </div>
  );
}

/** Sources at the top right: the same rows as the onboarding, any time (founder, 2026-11-16). */
export function SourcesMenu({
  storage,
  importing,
  onAddFiles,
  onImportExport,
}: {
  storage: SecureStorage;
  importing: boolean;
  onAddFiles: () => void;
  onImportExport: (source: ExportSource) => void;
}) {
  const [open, setOpen] = useState(false);
  const menuRef = useRef<HTMLDivElement>(null);
  const close = useCallback(() => setOpen(false), []);

  useEffect(() => {
    if (!open) return;
    function onPointerDown(event: MouseEvent) {
      if (
        !(event.target instanceof Node) ||
        !menuRef.current?.contains(event.target)
      )
        close();
    }
    function onKeyDown(event: globalThis.KeyboardEvent) {
      if (event.key === "Escape") close();
    }
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [open, close]);

  return (
    <div className="sources-menu" ref={menuRef}>
      <button
        type="button"
        className="quiet"
        aria-haspopup="dialog"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        {storage.syncing ? "Syncing…" : "Sources"}
        {storage.needsAttention.length > 0 && !storage.syncing && (
          <span
            className="attention-dot"
            aria-label="A sync needs your attention"
          />
        )}
      </button>
      {open && (
        <div className="sources-popover" role="dialog" aria-label="Sources">
          <SourceRows
            storage={storage}
            importing={importing}
            onAddFiles={() => {
              close();
              onAddFiles();
            }}
            onImportExport={(source) => {
              close();
              onImportExport(source);
            }}
          />
          <p className="setup-footnote">
            New activities sync each time you open Effortline. Logins stay
            encrypted on this Mac.
          </p>
        </div>
      )}
    </div>
  );
}
