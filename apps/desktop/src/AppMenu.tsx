import { useCallback, useEffect, useRef, useState } from "react";
import { deleteEverything, deleteMessage } from "./deleteEverything";
import { openHelpEmail } from "./help";
import {
  clearMemory,
  loadMemory,
  MAX_MEMORY_CHARS,
  memoryErrorMessage,
  memoryLength,
  memoryWriteMessage,
  saveMemory,
  type Memory,
  type MemoryWrite,
} from "./memory";

/** The header's More menu: actions for the whole app rather than the chat. */
export function AppMenu({ busy }: { busy: boolean }) {
  const [open, setOpen] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const [showingLicenses, setShowingLicenses] = useState(false);
  const [showingMemory, setShowingMemory] = useState(false);
  /** Shown when the mail app did not open: where to write instead. */
  const [helpFallback, setHelpFallback] = useState<string | null>(null);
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
    <div className="app-menu" ref={menuRef}>
      <button
        type="button"
        className="quiet"
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        More
      </button>
      {open && (
        <div className="app-menu-popover" role="menu" aria-label="More">
          <button
            type="button"
            role="menuitem"
            className="menu-item"
            onClick={() => {
              close();
              setShowingMemory(true);
            }}
          >
            Memory…
          </button>
          <button
            type="button"
            role="menuitem"
            className="menu-item"
            onClick={() => {
              close();
              openHelpEmail({ kind: "general" })
                .then(setHelpFallback)
                .catch(() => setHelpFallback(""));
            }}
          >
            Get help…
          </button>
          <button
            type="button"
            role="menuitem"
            className="menu-item"
            onClick={() => {
              close();
              setShowingLicenses(true);
            }}
          >
            Licenses
          </button>
          <button
            type="button"
            role="menuitem"
            className="menu-item danger-text"
            disabled={busy}
            title={
              busy ? "Wait for the sync, import, or reply to end" : undefined
            }
            onClick={() => {
              close();
              setConfirming(true);
            }}
          >
            Delete everything…
          </button>
        </div>
      )}
      {confirming && <DeleteDialog onCancel={() => setConfirming(false)} />}
      {showingMemory && (
        <MemoryDialog onClose={() => setShowingMemory(false)} />
      )}
      {showingLicenses && (
        <LicensesDialog onClose={() => setShowingLicenses(false)} />
      )}
      {helpFallback !== null && (
        <HelpFallbackDialog
          address={helpFallback}
          onClose={() => setHelpFallback(null)}
        />
      )}
    </div>
  );
}

/** Confirms Delete everything. There is no backup yet, so the dialog says so plainly (D14). */
function DeleteDialog({ onCancel }: { onCancel: () => void }) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [deleting, setDeleting] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  async function confirm() {
    setDeleting(true);
    setMessage(null);
    try {
      await deleteEverything();
      // Start again from a clean slate, as on a first launch.
      window.location.reload();
    } catch (error) {
      setMessage(deleteMessage(error));
      setDeleting(false);
    }
  }

  return (
    <dialog
      ref={dialogRef}
      className="key-dialog"
      aria-labelledby="delete-dialog-title"
      onCancel={(event) => {
        event.preventDefault();
        if (!deleting) onCancel();
      }}
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          void confirm();
        }}
      >
        <h2 id="delete-dialog-title">Delete everything?</h2>
        <p className="model-notice">
          This deletes every saved activity, its original file, and your chat
          from this Mac. It also removes your Garmin and COROS logins and your
          API keys. Effortline has no backup yet, so you cannot undo this. The
          model on this Mac stays.
        </p>
        {message && (
          <p role="alert" className="install-error">
            {message}
          </p>
        )}
        <div className="key-dialog-actions">
          <button
            type="button"
            className="quiet"
            disabled={deleting}
            onClick={onCancel}
          >
            Cancel
          </button>
          <button type="submit" className="primary danger" disabled={deleting}>
            {deleting ? "Deleting…" : "Delete everything"}
          </button>
        </div>
      </form>
    </dialog>
  );
}

/**
 * The athlete's memory (D17): what Effortline keeps about them from the chats. They can change or
 * remove anything; each write names the revision shown, so it never overwrites a newer update.
 */
function MemoryDialog({ onClose }: { onClose: () => void }) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [memory, setMemory] = useState<Memory | null>(null);
  const [automaticUpdates, setAutomaticUpdates] = useState(true);
  const [draft, setDraft] = useState("");
  const [working, setWorking] = useState(false);
  const [confirmingClear, setConfirmingClear] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
    loadMemory()
      .then((loaded) => {
        setMemory(loaded.memory);
        setDraft(loaded.memory.text);
        setAutomaticUpdates(loaded.automaticUpdates);
      })
      .catch((error: unknown) => setMessage(memoryErrorMessage(error)));
  }, []);

  async function write(action: () => Promise<MemoryWrite>) {
    setWorking(true);
    setMessage(null);
    try {
      const result = await action();
      if (result.kind !== "refused") {
        setMemory(result.memory);
        setDraft(result.memory.text);
        setAutomaticUpdates(result.automaticUpdates);
      }
      setMessage(memoryWriteMessage(result));
    } catch (error) {
      setMessage(memoryErrorMessage(error));
    }
    setWorking(false);
    setConfirmingClear(false);
  }

  const length = memoryLength(draft);
  const changed = memory !== null && draft !== memory.text;

  return (
    <dialog
      ref={dialogRef}
      className="key-dialog memory-dialog"
      aria-labelledby="memory-dialog-title"
      onCancel={(event) => {
        event.preventDefault();
        if (!working) onClose();
      }}
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          if (memory && changed)
            void write(() => saveMemory(draft, memory.revision));
        }}
      >
        <h2 id="memory-dialog-title">Memory</h2>
        <p className="model-notice">
          {automaticUpdates
            ? "What Effortline remembers about you from your chats. It updates after each conversation. You can change or remove anything."
            : "What Effortline remembers about you. With the free model on this Mac, memory changes only when you edit it here. With your own API key, it also updates after each conversation."}
        </p>
        <textarea
          id="memory-text"
          className="memory-text"
          aria-label="Memory"
          value={draft}
          disabled={memory === null || working}
          placeholder={
            memory === null
              ? "Loading…"
              : "Nothing yet. Tell Effortline about your goals, races, or injuries, and it will remember them."
          }
          onChange={(event) => setDraft(event.target.value)}
        />
        <p
          className={
            length > MAX_MEMORY_CHARS
              ? "memory-count install-error"
              : "memory-count"
          }
        >
          {length.toLocaleString()} / {MAX_MEMORY_CHARS.toLocaleString()}
        </p>
        {message && (
          <p role="alert" className="install-error">
            {message}
          </p>
        )}
        {confirmingClear ? (
          <div className="key-dialog-actions">
            <p className="model-notice">
              Clear memory? Effortline forgets everything here. Your chats stay.
            </p>
            <button
              type="button"
              className="quiet"
              disabled={working}
              onClick={() => setConfirmingClear(false)}
            >
              Cancel
            </button>
            <button
              type="button"
              className="primary danger"
              disabled={working || memory === null}
              onClick={() => {
                if (memory) void write(() => clearMemory(memory.revision));
              }}
            >
              Clear memory
            </button>
          </div>
        ) : (
          <div className="key-dialog-actions">
            {memory !== null && memory.text !== "" && (
              <button
                type="button"
                className="quiet danger-text"
                disabled={working}
                onClick={() => setConfirmingClear(true)}
              >
                Clear memory
              </button>
            )}
            <button
              type="button"
              className="quiet"
              disabled={working}
              onClick={onClose}
            >
              Close
            </button>
            <button
              type="submit"
              className="primary"
              disabled={working || !changed || length > MAX_MEMORY_CHARS}
            >
              {working ? "Saving…" : "Save"}
            </button>
          </div>
        )}
      </form>
    </dialog>
  );
}

/** Effortline's license and the third-party notices, as `pnpm licenses` wrote them (D4). */
function LicensesDialog({ onClose }: { onClose: () => void }) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [notices, setNotices] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
    fetch("/third-party-licenses.txt")
      .then((response) => {
        if (!response.ok) throw new Error(String(response.status));
        return response.text();
      })
      .then(setNotices)
      .catch(() => setFailed(true));
  }, []);

  return (
    <dialog
      ref={dialogRef}
      className="key-dialog licenses-dialog"
      aria-labelledby="licenses-dialog-title"
      onCancel={(event) => {
        event.preventDefault();
        onClose();
      }}
    >
      <h2 id="licenses-dialog-title">Licenses</h2>
      <p className="model-notice">
        Effortline is free software under the GNU General Public License,
        version 3. It includes the third-party software listed below, each under
        its own license.
      </p>
      {failed ? (
        <p role="alert" className="install-error">
          Effortline could not open its license list.
        </p>
      ) : (
        <pre className="license-text">{notices ?? "Loading…"}</pre>
      )}
      <div className="key-dialog-actions">
        <button type="button" className="primary" onClick={onClose}>
          Close
        </button>
      </div>
    </dialog>
  );
}

/** When the mail app did not open, where to write instead. */
export function HelpFallbackDialog({
  address,
  onClose,
}: {
  address: string;
  onClose: () => void;
}) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);
  return (
    <dialog
      ref={dialogRef}
      className="key-dialog"
      aria-labelledby="help-dialog-title"
      onCancel={(event) => {
        event.preventDefault();
        onClose();
      }}
    >
      <h2 id="help-dialog-title">Get help</h2>
      <p className="model-notice">
        {address
          ? `Effortline could not open your mail app. Email ${address} and say what happened.`
          : "Effortline could not open your mail app. Try again."}
      </p>
      <div className="key-dialog-actions">
        <button type="button" className="primary" onClick={onClose}>
          Close
        </button>
      </div>
    </dialog>
  );
}
