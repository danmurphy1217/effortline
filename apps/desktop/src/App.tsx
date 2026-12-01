import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import { unlockApp, unlockMessage, type UnlockStatus } from "./appLock";
import {
  cancelLocalModelInstall,
  getLocalModelStatus,
  installLocalModel,
  modelErrorMessage,
  type LocalModelProgress,
  type LocalModelStatus,
} from "./localModel";
import {
  batchCommandErrorMessage,
  cancelFitImport,
  importFitFiles,
  importProgressMessage,
  importResultMessages,
  type ImportResultMessages,
} from "./librarySave";
import {
  exportErrorMessage,
  exportProgressMessage,
  exportResultMessages,
  importExport,
  type ExportSource,
} from "./exportImport";
import {
  investigationProgressMessage,
  MAX_CHAT_MESSAGE_CHARS,
  loadTrainingChat,
  sendTrainingChatMessage,
  trainingChatErrorMessage,
  type InvestigationProgress,
} from "./investigation";
import {
  getRemoteModelStatus,
  remoteSettingsMessage,
  removeRemoteApiKey,
  saveRemoteApiKey,
  selectedModelName,
  switchToLocalModel,
  switchToRemoteModel,
  type ProviderStatus,
  type RemoteModelOption,
  type RemoteModelStatus,
} from "./remoteModel";
import { ChatMarkdown } from "./ChatMarkdown";
import { Avatar, Onboarding } from "./Onboarding";
import { AppMenu } from "./AppMenu";
import { SyncAlerts } from "./SyncAlerts";
import { SourcesMenu } from "./Sources";
import { useSecureStorage } from "./useSecureStorage";
import "./App.css";

const DISCLAIMER =
  "General guidance, not medical advice; Effortline takes no liability for it. For pain or urgent symptoms, see a doctor.";

const SUGGESTIONS = [
  "How was my training this week?",
  "Am I getting faster?",
  "Plan my next week of training",
  "How should I fuel a long run?",
];

type ChatItem =
  | { id: number; role: "user"; text: string }
  | { id: number; role: "assistant"; text: string; citationCount: number }
  | { id: number; role: "error"; text: string };

type ImportState =
  | { status: "idle" }
  | {
      status: "running";
      batchId: string | null;
      /** What the import is doing now, for a file import or an export. */
      message: string;
      cancelRequested: boolean;
    }
  | { status: "done"; result: ImportResultMessages }
  | { status: "error"; message: string };

const MAX_VISIBLE_CHAT_ITEMS = 240;

function appendChatItems(
  current: ChatItem[],
  ...items: ChatItem[]
): ChatItem[] {
  return [...current, ...items].slice(-MAX_VISIBLE_CHAT_ITEMS);
}

function downloadMessage(progress: LocalModelProgress | null): string {
  if (!progress) return "Starting the download…";
  if (progress.stage === "verifying") return "Checking the download…";
  const downloaded = (progress.downloaded_bytes / 1_000_000).toFixed(0);
  const total = (progress.total_bytes / 1_000_000).toFixed(0);
  return `${downloaded} of ${total} MB`;
}

function SendIcon() {
  return (
    <svg
      viewBox="0 0 24 24"
      width="18"
      height="18"
      aria-hidden="true"
      focusable="false"
    >
      <path
        d="M12 19V5M5.5 11.5 12 5l6.5 6.5"
        fill="none"
        stroke="currentColor"
        strokeWidth="2.25"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function App() {
  const [unlocked, setUnlocked] = useState(false);
  const unlock = useCallback(() => setUnlocked(true), []);
  return unlocked ? <Chat /> : <LockScreen onUnlock={unlock} />;
}

function LockScreen({ onUnlock }: { onUnlock: () => void }) {
  // The first request starts at launch, as in other locked Mac apps.
  const [unlocking, setUnlocking] = useState(true);
  const [message, setMessage] = useState<string | null>(null);
  const asked = useRef(false);

  const finish = useCallback(
    (status: UnlockStatus | null) => {
      if (status === "unlocked") return onUnlock();
      setUnlocking(false);
      setMessage(unlockMessage(status));
    },
    [onUnlock],
  );

  useEffect(() => {
    if (asked.current) return;
    asked.current = true;
    unlockApp().then(finish, () => finish(null));
  }, [finish]);

  function retry() {
    setUnlocking(true);
    setMessage(null);
    unlockApp().then(finish, () => finish(null));
  }

  return (
    <main className="lock">
      <div className="welcome">
        <span className="avatar large" aria-hidden="true">
          E
        </span>
        <h2>Effortline is locked</h2>
        <p className="lock-note">
          Unlock with Touch ID or your Mac password to see your training.
        </p>
        <button
          type="button"
          className="primary"
          onClick={retry}
          disabled={unlocking}
        >
          {unlocking ? "Unlocking…" : "Unlock"}
        </button>
        {message && (
          <p role="alert" className="install-error">
            {message}
          </p>
        )}
      </div>
    </main>
  );
}

/** Shown on the model button until the settings load. */
const LOCAL_MODEL_NAME = "Qwen3.5 4B";

function ChevronIcon() {
  return (
    <svg
      viewBox="0 0 24 24"
      width="14"
      height="14"
      aria-hidden="true"
      focusable="false"
    >
      <path
        d="m6 9 6 6 6-6"
        fill="none"
        stroke="currentColor"
        strokeWidth="2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function CheckIcon() {
  return (
    <svg
      viewBox="0 0 24 24"
      width="16"
      height="16"
      aria-hidden="true"
      focusable="false"
    >
      <path
        d="m5 12.5 4.5 4.5L19 7.5"
        fill="none"
        stroke="currentColor"
        strokeWidth="2.25"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function ModelOption({
  name,
  detail,
  checked,
  disabled,
  onSelect,
}: {
  name: string;
  detail: string;
  checked: boolean;
  disabled: boolean;
  onSelect: () => void;
}) {
  return (
    <button
      type="button"
      role="radio"
      aria-checked={checked}
      className="model-option"
      disabled={disabled}
      onClick={onSelect}
    >
      <span className="model-option-name">{name}</span>
      <span className="model-option-detail">{detail}</span>
      <span className="model-option-check">{checked && <CheckIcon />}</span>
    </button>
  );
}

/**
 * The popup that asks for a provider's key the first time one of its models is chosen. It says
 * what is sent, and to whom, before the key is saved (D13).
 */
function KeyDialog({
  provider,
  model,
  onCancel,
  onSaved,
}: {
  provider: ProviderStatus;
  model: RemoteModelOption;
  onCancel: () => void;
  onSaved: (status: RemoteModelStatus) => void;
}) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [apiKey, setApiKey] = useState("");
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
      onSaved(await saveRemoteApiKey(model.id, apiKey));
    } catch (error) {
      setMessage(remoteSettingsMessage(error));
      setSaving(false);
    }
  }

  return (
    <dialog
      ref={dialogRef}
      className="key-dialog"
      aria-labelledby="key-dialog-title"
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
        <h2 id="key-dialog-title">Use {model.name}</h2>
        <p className="model-notice">
          With your own {provider.name} API key, answers are usually better.
          When it is on, each message sends your question, your memory, and the
          training data Effortline reads to answer it (dates, sports, distances,
          times, paces, heart rate, and elevation) to {provider.name}, which
          charges your account. {provider.name} also updates your memory after
          each conversation. Your FIT files and saved library stay on this Mac,
          and your key stays in your Mac&apos;s Keychain.
        </p>
        <input
          type="password"
          className="model-key"
          placeholder={`Paste your ${provider.name} API key`}
          autoComplete="off"
          spellCheck={false}
          value={apiKey}
          onChange={(event) => setApiKey(event.target.value)}
          aria-label={`${provider.name} API key`}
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
            disabled={saving || apiKey.trim().length === 0}
          >
            {saving ? "Checking…" : "Save key"}
          </button>
        </div>
      </form>
    </dialog>
  );
}

/**
 * The model picker under the message box, as chat apps show it: the free model on this Mac, or
 * a provider's model with the athlete's own key (D13). Rust owns the list. A model whose
 * provider has no saved key opens `KeyDialog`.
 */
function ModelMenu({
  remote,
  onChange,
  open,
  onOpenChange,
}: {
  remote: RemoteModelStatus | null;
  onChange: (status: RemoteModelStatus) => void;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  // The model waiting for its provider's key, shown in the key popup.
  const [askingFor, setAskingFor] = useState<{
    model: RemoteModelOption;
    provider: ProviderStatus;
  } | null>(null);
  const [saving, setSaving] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const selected = remote?.selected ?? null;

  const close = useCallback(() => {
    setMessage(null);
    onOpenChange(false);
  }, [onOpenChange]);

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

  async function run(
    action: () => Promise<RemoteModelStatus>,
    keepOpen = false,
  ) {
    setSaving(true);
    setMessage(null);
    try {
      onChange(await action());
      if (!keepOpen) close();
    } catch (error) {
      setMessage(remoteSettingsMessage(error));
    } finally {
      setSaving(false);
    }
  }

  function choose(provider: ProviderStatus, model: RemoteModelOption) {
    if (model.id === selected) close();
    else if (provider.key_saved) void run(() => switchToRemoteModel(model.id));
    else {
      close();
      setAskingFor({ model, provider });
    }
  }

  return (
    <div className="model-menu" ref={menuRef}>
      <button
        type="button"
        className="model-button"
        aria-haspopup="dialog"
        aria-expanded={open}
        onClick={() => {
          if (open) close();
          else onOpenChange(true);
        }}
      >
        {selectedModelName(remote) ?? LOCAL_MODEL_NAME}
        <ChevronIcon />
      </button>
      {open && (
        <div className="model-popover" role="dialog" aria-label="Model">
          <div role="radiogroup" aria-label="Model">
            <p className="model-group">On this Mac</p>
            {remote?.local_models.map((local) => {
              const checked =
                selected === null && remote.local_mode === local.mode;
              return (
                <ModelOption
                  key={local.mode}
                  name={local.name}
                  detail={local.detail}
                  checked={checked}
                  disabled={saving}
                  onSelect={() => {
                    if (checked) close();
                    else void run(() => switchToLocalModel(local.mode));
                  }}
                />
              );
            })}
            {remote?.providers.map((provider) => (
              <div key={provider.provider}>
                <div className="model-group">
                  <p>{provider.name} · your key</p>
                  {provider.key_saved && (
                    <button
                      type="button"
                      className="model-remove"
                      disabled={saving}
                      onClick={() =>
                        void run(
                          () => removeRemoteApiKey(provider.provider),
                          true,
                        )
                      }
                    >
                      Remove key
                    </button>
                  )}
                </div>
                {provider.models.map((model) => (
                  <ModelOption
                    key={model.id}
                    name={model.name}
                    detail={model.detail}
                    checked={model.id === selected}
                    disabled={saving}
                    onSelect={() => choose(provider, model)}
                  />
                ))}
              </div>
            ))}
          </div>
          {message && (
            <p role="alert" className="install-error">
              {message}
            </p>
          )}
        </div>
      )}
      {askingFor && (
        <KeyDialog
          provider={askingFor.provider}
          model={askingFor.model}
          onCancel={() => setAskingFor(null)}
          onSaved={(status) => {
            setAskingFor(null);
            onChange(status);
          }}
        />
      )}
    </div>
  );
}

function Chat() {
  const [remote, setRemote] = useState<RemoteModelStatus | null>(null);
  const [modelMenuOpen, setModelMenuOpen] = useState(false);
  const secureStorage = useSecureStorage();
  const [modelStatus, setModelStatus] = useState<LocalModelStatus | null>(null);
  const [modelProgress, setModelProgress] = useState<LocalModelProgress | null>(
    null,
  );
  const [modelInstalling, setModelInstalling] = useState(false);
  const [modelError, setModelError] = useState<string | null>(null);
  const [messages, setMessages] = useState<ChatItem[]>([]);
  const [draft, setDraft] = useState("");
  const [chatBusy, setChatBusy] = useState(false);
  const [chatProgress, setChatProgress] =
    useState<InvestigationProgress | null>(null);
  // The reply so far, shown while the model writes it.
  const [replyDraft, setReplyDraft] = useState("");
  const [chatSeconds, setChatSeconds] = useState(0);
  const [importState, setImportState] = useState<ImportState>({
    status: "idle",
  });
  const nextId = useRef(0);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const transcriptEnd = useRef<HTMLDivElement>(null);
  const importing = importState.status === "running";
  const modelReady =
    modelStatus?.installed === true || Boolean(remote?.selected);
  const canSend = modelReady && !chatBusy && !importing;

  // The one long-running chat: show its saved turns, above anything sent while they load.
  useEffect(() => {
    let active = true;
    void loadTrainingChat()
      .then((turns) => {
        if (!active) return;
        const saved: ChatItem[] = turns.flatMap((turn): ChatItem[] => {
          const user: ChatItem = {
            id: nextId.current++,
            role: "user",
            text: turn.user,
          };
          return turn.reply
            ? [
                user,
                {
                  id: nextId.current++,
                  role: "assistant",
                  text: turn.reply.text,
                  citationCount: turn.reply.citation_count,
                },
              ]
            : [user];
        });
        setMessages((current) => appendChatItems(saved, ...current));
      })
      .catch(() => {
        if (!active) return;
        setMessages((current) =>
          appendChatItems(current, {
            id: nextId.current++,
            role: "error",
            text: "Effortline could not open your saved chat.",
          }),
        );
      });
    return () => {
      active = false;
    };
  }, []);

  useEffect(() => {
    let active = true;
    void getRemoteModelStatus()
      .then((status) => {
        if (active) setRemote(status);
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, []);

  useEffect(() => {
    let active = true;
    void getLocalModelStatus()
      .then((status) => {
        if (active) setModelStatus(status);
      })
      .catch((error: unknown) => {
        if (active) setModelError(modelErrorMessage(error));
      });
    return () => {
      active = false;
    };
  }, []);

  useEffect(() => {
    if (!chatBusy) return;
    const timer = window.setInterval(
      () => setChatSeconds((seconds) => seconds + 1),
      1000,
    );
    return () => window.clearInterval(timer);
  }, [chatBusy]);

  useEffect(() => {
    const reduceMotion = window.matchMedia(
      "(prefers-reduced-motion: reduce)",
    ).matches;
    transcriptEnd.current?.scrollIntoView({
      behavior: reduceMotion ? "auto" : "smooth",
      block: "end",
    });
  }, [messages, chatBusy, chatProgress]);

  // Follow a reply as it streams in; a smooth scroll per word would stutter.
  useEffect(() => {
    if (replyDraft) transcriptEnd.current?.scrollIntoView({ block: "end" });
  }, [replyDraft]);

  useEffect(() => {
    if (modelReady && !chatBusy) inputRef.current?.focus();
  }, [modelReady, chatBusy]);

  // Grow the text box with its content; CSS caps the height.
  useLayoutEffect(() => {
    const input = inputRef.current;
    if (!input) return;
    input.style.height = "auto";
    input.style.height = `${input.scrollHeight}px`;
  }, [draft, modelReady]);

  async function installModel() {
    if (modelInstalling) return;
    setModelInstalling(true);
    setModelError(null);
    setModelProgress(null);
    try {
      setModelStatus(await installLocalModel(setModelProgress));
    } catch (error) {
      setModelError(modelErrorMessage(error));
    } finally {
      setModelInstalling(false);
      setModelProgress(null);
    }
  }

  /** Go back to the model on this Mac, from the onboarding. */
  async function chooseLocalModel() {
    if (!remote) return;
    try {
      setRemote(await switchToLocalModel(remote.local_mode));
    } catch (error) {
      setModelError(remoteSettingsMessage(error));
    }
  }

  async function cancelModelInstall() {
    try {
      await cancelLocalModelInstall();
    } catch (error) {
      setModelError(modelErrorMessage(error));
    }
  }

  async function sendMessage(text: string, fromDraft: boolean) {
    const message = text.trim();
    if (!canSend || message.length === 0) return;
    const userId = nextId.current++;
    const replyId = nextId.current++;
    setMessages((current) =>
      appendChatItems(current, { id: userId, role: "user", text: message }),
    );
    if (fromDraft) setDraft("");
    inputRef.current?.focus();
    setChatProgress(null);
    setReplyDraft("");
    setChatSeconds(0);
    setChatBusy(true);
    try {
      const result = await sendTrainingChatMessage(
        message,
        setChatProgress,
        setReplyDraft,
      );
      // Nothing needed saying: the message stays, with no reply under it.
      if (result.status === "quiet") return;
      const reply: ChatItem =
        result.status === "turn"
          ? {
              id: replyId,
              role: "assistant",
              text: result.reply.text,
              citationCount: result.reply.citations.length,
            }
          : {
              id: replyId,
              role: "error",
              text: trainingChatErrorMessage(result.code),
            };
      setMessages((current) => appendChatItems(current, reply));
      if (
        result.status === "error" &&
        result.code.code === "model_not_installed"
      ) {
        setModelStatus((status) =>
          status ? { ...status, installed: false } : status,
        );
      }
    } catch {
      setMessages((current) =>
        appendChatItems(current, {
          id: replyId,
          role: "error",
          text: "Effortline could not send this message. Try again.",
        }),
      );
    } finally {
      setReplyDraft("");
      setChatBusy(false);
    }
  }

  function handleMessageKeyDown(event: KeyboardEvent<HTMLTextAreaElement>) {
    if (
      event.key !== "Enter" ||
      event.shiftKey ||
      event.nativeEvent.isComposing
    )
      return;
    event.preventDefault();
    void sendMessage(draft, true);
  }

  async function addFitFiles() {
    if (importing || chatBusy) return;
    setImportState({
      status: "running",
      batchId: null,
      message: importProgressMessage(null),
      cancelRequested: false,
    });
    try {
      const result = await importFitFiles((progress) => {
        setImportState((current) =>
          current.status === "running"
            ? {
                ...current,
                message: importProgressMessage(progress),
                batchId: progress.batch_id,
              }
            : current,
        );
      });
      if (result.status === "completed") {
        setImportState({
          status: "done",
          result: importResultMessages(result.files, result.cancelled),
        });
      } else if (result.status === "error") {
        setImportState({
          status: "error",
          message: batchCommandErrorMessage(result.code),
        });
      } else {
        setImportState({ status: "idle" });
      }
    } catch {
      setImportState({
        status: "error",
        message: "Effortline could not start the import. Try again.",
      });
    }
  }

  async function importProviderExport(source: ExportSource) {
    if (importing || chatBusy) return;
    setImportState({
      status: "running",
      batchId: null,
      message: exportProgressMessage(null),
      cancelRequested: false,
    });
    try {
      const result = await importExport(source, (progress) => {
        setImportState((current) =>
          current.status === "running"
            ? {
                ...current,
                message: exportProgressMessage(progress),
                batchId: progress.batch_id,
              }
            : current,
        );
      });
      if (result.status === "completed") {
        setImportState({
          status: "done",
          result: exportResultMessages(result),
        });
      } else if (result.status === "error") {
        setImportState({
          status: "error",
          message: exportErrorMessage(result.code),
        });
      } else {
        setImportState({ status: "idle" });
      }
    } catch {
      setImportState({
        status: "error",
        message: "Effortline could not start the import. Try again.",
      });
    }
  }

  async function cancelImport() {
    if (
      importState.status !== "running" ||
      !importState.batchId ||
      importState.cancelRequested
    )
      return;
    const batchId = importState.batchId;
    const setCancelRequested = (cancelRequested: boolean) =>
      setImportState((current) =>
        current.status === "running"
          ? { ...current, cancelRequested }
          : current,
      );
    setCancelRequested(true);
    try {
      const response = await cancelFitImport(batchId);
      if (response.status !== "accepted") setCancelRequested(false);
    } catch {
      setCancelRequested(false);
    }
  }

  return (
    <div className="app">
      <header className="app-header">
        <h1 className="wordmark">Effortline</h1>
        <div className="header-actions">
          <SourcesMenu
            storage={secureStorage}
            importing={importing || chatBusy}
            onAddFiles={() => void addFitFiles()}
            onImportExport={(source) => void importProviderExport(source)}
          />
          <AppMenu
            busy={importing || chatBusy || secureStorage.syncing !== null}
          />
        </div>
      </header>

      <SyncAlerts storage={secureStorage} />

      <section className="import-status" aria-label="Import" aria-live="polite">
        {importState.status === "running" && (
          <div className="import-line">
            <p>{importState.message}</p>
            {importState.batchId && (
              <button
                type="button"
                className="quiet small"
                onClick={() => void cancelImport()}
                disabled={importState.cancelRequested}
              >
                {importState.cancelRequested
                  ? "Stopping after this file…"
                  : "Cancel"}
              </button>
            )}
          </div>
        )}
        {importState.status === "done" && (
          <>
            <p>{importState.result.summary}</p>
            {importState.result.problems.length > 0 && (
              <ul className="import-problems">
                {importState.result.problems.map((problem) => (
                  <li key={problem}>{problem}</li>
                ))}
              </ul>
            )}
          </>
        )}
        {importState.status === "error" && (
          <p role="alert" className="import-error">
            {importState.message}
          </p>
        )}
      </section>

      <main className="chat">
        <div className="chat-column">
          <Onboarding
            modelStatus={modelStatus}
            modelInstalling={modelInstalling}
            modelProgress={modelProgress}
            downloadText={downloadMessage(modelProgress)}
            modelError={modelError}
            onInstall={() => void installModel()}
            onCancelInstall={() => void cancelModelInstall()}
            remote={remote}
            onUseLocal={() => void chooseLocalModel()}
            onChooseKey={() => setModelMenuOpen(true)}
            storage={secureStorage}
            importing={importing || chatBusy}
            onAddFiles={() => void addFitFiles()}
            onImportExport={(source) => void importProviderExport(source)}
            suggestions={SUGGESTIONS}
            canSend={canSend}
            onAsk={(text) => void sendMessage(text, false)}
          />
          <div className="transcript" role="log" aria-label="Conversation">
            {messages.map((item) =>
              item.role === "user" ? (
                <div className="row user" key={item.id}>
                  <p className="bubble user">
                    <span className="visually-hidden">You: </span>
                    {item.text}
                  </p>
                </div>
              ) : (
                <div className="row assistant" key={item.id}>
                  <Avatar />
                  <div className="assistant-body">
                    <div
                      className={
                        item.role === "error"
                          ? "bubble assistant error"
                          : "bubble assistant"
                      }
                    >
                      <span className="visually-hidden">Effortline: </span>
                      {item.role === "assistant" ? (
                        <ChatMarkdown text={item.text} />
                      ) : (
                        <p>{item.text}</p>
                      )}
                    </div>
                    {item.role === "assistant" && item.citationCount > 0 && (
                      <small className="citation">
                        Based on {item.citationCount} of your activities
                      </small>
                    )}
                  </div>
                </div>
              ),
            )}
          </div>
          {chatBusy && replyDraft && (
            <div className="row assistant">
              <Avatar />
              <div className="assistant-body">
                <div className="bubble assistant" aria-busy="true">
                  <ChatMarkdown text={replyDraft} />
                </div>
              </div>
            </div>
          )}
          {chatBusy && !replyDraft && (
            <div className="row assistant thinking">
              <Avatar />
              <div className="bubble assistant" role="status">
                <span className="dots" aria-hidden="true">
                  <span />
                  <span />
                  <span />
                </span>
                <span>
                  {investigationProgressMessage(chatProgress, chatSeconds)}
                </span>
              </div>
            </div>
          )}
          <div ref={transcriptEnd} />
        </div>
      </main>

      <footer className="composer">
        <div className="chat-column">
          <form
            className="composer-box"
            onSubmit={(event) => {
              event.preventDefault();
              void sendMessage(draft, true);
            }}
          >
            <label htmlFor="chat-message" className="visually-hidden">
              Message
            </label>
            <textarea
              ref={inputRef}
              id="chat-message"
              rows={1}
              value={draft}
              onChange={(event) => setDraft(event.currentTarget.value)}
              onKeyDown={handleMessageKeyDown}
              placeholder={
                modelReady
                  ? "Message Effortline"
                  : "Pick a model above to start"
              }
              disabled={!modelReady}
              maxLength={MAX_CHAT_MESSAGE_CHARS}
            />
            <button
              type="submit"
              className="send"
              aria-label="Send"
              disabled={!canSend || draft.trim().length === 0}
            >
              <SendIcon />
            </button>
          </form>
          <div className="composer-meta">
            <p className="disclaimer">{DISCLAIMER}</p>
            <ModelMenu
              remote={remote}
              onChange={setRemote}
              open={modelMenuOpen}
              onOpenChange={setModelMenuOpen}
            />
          </div>
        </div>
      </footer>
    </div>
  );
}

export default App;
