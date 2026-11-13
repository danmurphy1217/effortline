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
  type BatchProgress,
  type ImportResultMessages,
} from "./librarySave";
import {
  investigationProgressMessage,
  MAX_CHAT_MESSAGE_CHARS,
  resetTrainingChat,
  sendTrainingChatMessage,
  trainingChatErrorMessage,
  type InvestigationProgress,
} from "./investigation";
import {
  getRemoteModelStatus,
  remoteSettingsMessage,
  saveRemoteApiKey,
  switchToLocalModel,
  type RemoteModelStatus,
} from "./remoteModel";
import { ChatMarkdown } from "./ChatMarkdown";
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
      progress: BatchProgress | null;
      cancelRequested: boolean;
    }
  | { status: "done"; result: ImportResultMessages }
  | { status: "error"; message: string };

const MAX_VISIBLE_CHAT_ITEMS = 24;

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

function Avatar() {
  return (
    <span className="avatar" aria-hidden="true">
      E
    </span>
  );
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

/** Which model answers: the free local one, or OpenAI with the athlete's own key (D13). */
function ModelPanel({
  remote,
  onChange,
  onClose,
}: {
  remote: RemoteModelStatus | null;
  onChange: (status: RemoteModelStatus) => void;
  onClose: () => void;
}) {
  const [apiKey, setApiKey] = useState("");
  const [saving, setSaving] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const usingOpenAi = remote?.enabled === true;

  async function run(action: () => Promise<RemoteModelStatus>) {
    setSaving(true);
    setMessage(null);
    try {
      onChange(await action());
      setApiKey("");
    } catch (error) {
      setMessage(remoteSettingsMessage(error));
    } finally {
      setSaving(false);
    }
  }

  return (
    <section className="model-panel" aria-label="Model">
      <div className="model-panel-header">
        <h2>Model</h2>
        <button type="button" className="quiet small" onClick={onClose}>
          Done
        </button>
      </div>
      <p className="model-choice">
        {usingOpenAi
          ? "Using OpenAI with your API key."
          : "Using the model on this Mac. It is free and private: nothing leaves your Mac."}
      </p>
      <p className="model-notice">
        With your own OpenAI API key, answers are usually better. When it is on,
        each message sends your question and the training data Effortline reads
        to answer it (dates, sports, distances, times, paces, heart rate, and
        elevation) to OpenAI, which charges your account. Your FIT files and
        saved library stay on this Mac, and your key stays in your Mac&apos;s
        Keychain.
      </p>
      {usingOpenAi ? (
        <div className="model-actions">
          <button
            type="button"
            className="quiet"
            disabled={saving}
            onClick={() => void run(() => switchToLocalModel(false))}
          >
            Use the model on this Mac
          </button>
          <button
            type="button"
            className="quiet"
            disabled={saving}
            onClick={() => void run(() => switchToLocalModel(true))}
          >
            Remove my key
          </button>
        </div>
      ) : (
        <form
          className="model-actions"
          onSubmit={(event) => {
            event.preventDefault();
            void run(() => saveRemoteApiKey(apiKey));
          }}
        >
          <input
            type="password"
            className="model-key"
            placeholder="Paste your OpenAI API key"
            autoComplete="off"
            spellCheck={false}
            value={apiKey}
            onChange={(event) => setApiKey(event.target.value)}
            aria-label="OpenAI API key"
          />
          <button
            type="submit"
            className="primary"
            disabled={saving || apiKey.trim().length === 0}
          >
            {saving ? "Checking…" : "Save key and use OpenAI"}
          </button>
        </form>
      )}
      {message && (
        <p role="alert" className="install-error">
          {message}
        </p>
      )}
    </section>
  );
}

function Chat() {
  const [remote, setRemote] = useState<RemoteModelStatus | null>(null);
  const [showModelPanel, setShowModelPanel] = useState(false);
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
    modelStatus?.installed === true || remote?.enabled === true;
  const canSend = modelReady && !chatBusy && !importing;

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

  async function startNewChat() {
    if (chatBusy) return;
    try {
      await resetTrainingChat();
      setMessages([]);
      setChatProgress(null);
      inputRef.current?.focus();
    } catch {
      setMessages((current) =>
        appendChatItems(current, {
          id: nextId.current++,
          role: "error",
          text: "Effortline could not start a new chat. Try again.",
        }),
      );
    }
  }

  async function addFitFiles() {
    if (importing || chatBusy) return;
    setImportState({
      status: "running",
      batchId: null,
      progress: null,
      cancelRequested: false,
    });
    try {
      const result = await importFitFiles((progress) => {
        setImportState((current) =>
          current.status === "running"
            ? { ...current, progress, batchId: progress.batch_id }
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
          <button
            type="button"
            className="quiet"
            onClick={() => void addFitFiles()}
            disabled={importing || chatBusy}
          >
            Add FIT files
          </button>
          <button
            type="button"
            className="quiet"
            onClick={() => void startNewChat()}
            disabled={chatBusy}
          >
            New chat
          </button>
          <button
            type="button"
            className="quiet"
            onClick={() => setShowModelPanel((shown) => !shown)}
            aria-expanded={showModelPanel}
          >
            Model
          </button>
        </div>
      </header>
      {showModelPanel && (
        <ModelPanel
          remote={remote}
          onChange={setRemote}
          onClose={() => setShowModelPanel(false)}
        />
      )}

      <section className="import-status" aria-label="Import" aria-live="polite">
        {importState.status === "running" && (
          <div className="import-line">
            <p>{importProgressMessage(importState.progress)}</p>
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
          {messages.length === 0 && (
            <div className="welcome">
              <span className="avatar large" aria-hidden="true">
                E
              </span>
              <h2>Hi! Ask me anything about your training.</h2>
              <div className="suggestions">
                {SUGGESTIONS.map((suggestion) => (
                  <button
                    type="button"
                    className="chip"
                    key={suggestion}
                    onClick={() => void sendMessage(suggestion, false)}
                    disabled={!canSend}
                  >
                    {suggestion}
                  </button>
                ))}
              </div>
            </div>
          )}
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
          {modelReady ? (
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
                placeholder="Message Effortline"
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
          ) : modelStatus || modelError ? (
            <div className="install-panel">
              <p>
                Install the local model to chat. It runs on this Mac. Or{" "}
                <button
                  type="button"
                  className="link"
                  onClick={() => setShowModelPanel(true)}
                >
                  use OpenAI with your own key
                </button>
                .
              </p>
              {modelInstalling ? (
                <div className="install-progress">
                  <progress
                    value={modelProgress?.downloaded_bytes}
                    max={modelProgress?.total_bytes}
                    aria-label="Model download"
                  />
                  <span>{downloadMessage(modelProgress)}</span>
                  <button
                    type="button"
                    className="quiet small"
                    onClick={() => void cancelModelInstall()}
                  >
                    Cancel
                  </button>
                </div>
              ) : (
                <button
                  type="button"
                  className="primary"
                  onClick={() => void installModel()}
                >
                  Install model (about 2.5 GB)
                </button>
              )}
              {modelError && (
                <p role="alert" className="install-error">
                  {modelError}
                </p>
              )}
            </div>
          ) : null}
          <p className="disclaimer">{DISCLAIMER}</p>
        </div>
      </footer>
    </div>
  );
}

export default App;
