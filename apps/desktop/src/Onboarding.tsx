import { useState, type ReactNode } from "react";
import type { LocalModelProgress, LocalModelStatus } from "./localModel";
import {
  saveServiceLogin,
  secureStorageMessage,
  type ServiceStatus,
} from "./secureStorage";
import {
  selectedModelName,
  selectedProviderName,
  type RemoteModelStatus,
} from "./remoteModel";
import type { SecureStorage } from "./useSecureStorage";

export function Avatar() {
  return (
    <span className="avatar" aria-hidden="true">
      E
    </span>
  );
}

/** One Effortline message in the onboarding, drawn by the app rather than the model. */
function OnboardingMessage({ children }: { children: ReactNode }) {
  return (
    <div className="row assistant">
      <Avatar />
      <div className="assistant-body">
        <div className="bubble assistant onboarding">
          <span className="visually-hidden">Effortline: </span>
          {children}
        </div>
      </div>
    </div>
  );
}

function StepTitle({ done, children }: { done: boolean; children: string }) {
  return (
    <p className="setup-step">
      {children}
      {done && (
        <span className="setup-done" aria-label="done">
          ✓
        </span>
      )}
    </p>
  );
}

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
  const note = storage.notes[service.service];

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
            {service.service === "coros" && (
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
        <p className="setup-note" role="status">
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

/**
 * The messages that open every chat (founder, 2026-11-16): pick a model, bring in training, then
 * ask. Each step carries its own actions and shows a check mark once it is done.
 */
export function Onboarding({
  modelStatus,
  modelInstalling,
  modelProgress,
  downloadText,
  modelError,
  onInstall,
  onCancelInstall,
  remote,
  onUseLocal,
  onChooseKey,
  storage,
  importing,
  onAddFiles,
  suggestions,
  canSend,
  onAsk,
}: {
  modelStatus: LocalModelStatus | null;
  modelInstalling: boolean;
  modelProgress: LocalModelProgress | null;
  downloadText: string;
  modelError: string | null;
  onInstall: () => void;
  onCancelInstall: () => void;
  remote: RemoteModelStatus | null;
  onUseLocal: () => void;
  onChooseKey: () => void;
  storage: SecureStorage;
  importing: boolean;
  onAddFiles: () => void;
  suggestions: readonly string[];
  canSend: boolean;
  onAsk: (text: string) => void;
}) {
  const installed = modelStatus?.installed === true;
  const remoteName = remote?.selected ? selectedModelName(remote) : null;
  const localName =
    remote?.local_models.find((model) => model.mode === remote.local_mode)
      ?.name ?? "Qwen3.5 4B";
  const modelReady = remoteName !== null || installed;
  const services = storage.status?.services ?? [];
  const connected = services.some((service) => service.username !== null);
  const sizeGb = modelStatus
    ? (modelStatus.download_bytes / 1e9).toFixed(1)
    : null;
  const [managing, setManaging] = useState(false);
  // A finished step collapses to one line; the data step reopens with Manage.
  const modelSummary =
    !modelReady || modelInstalling
      ? null
      : remoteName
        ? `I'm using ${remoteName} with your ${selectedProviderName(remote) ?? "own"} key.`
        : `I'm running ${localName} on this Mac, free and private.`;
  const connectedNames = services
    .filter((service) => service.username !== null)
    .map((service) => service.name);
  const dataNotes = services
    .map((service) => storage.notes[service.service])
    .filter((text): text is string => Boolean(text));

  return (
    <div className="onboarding-messages">
      <OnboardingMessage>
        <p>
          Hi, I&apos;m Effortline. I coach from your own training, on this Mac.
          Two quick steps:
        </p>
        <StepTitle done={modelReady}>1 · Pick how I think</StepTitle>
        {modelSummary ? (
          <p>{modelSummary} Switch any time with the model name below.</p>
        ) : (
          <>
            <div className="setup-card">
              <div className="setup-row">
                <div className="setup-row-main">
                  <span className="setup-name">
                    {localName}
                    <span className="setup-detail">Free, private</span>
                  </span>
                  {modelInstalling ? null : !installed ? (
                    <button
                      type="button"
                      className="primary small"
                      onClick={onInstall}
                    >
                      {sizeGb ? `Install · ${sizeGb} GB` : "Install"}
                    </button>
                  ) : remoteName === null ? (
                    <span className="setup-detail">✓ In use</span>
                  ) : (
                    <button
                      type="button"
                      className="quiet small"
                      onClick={onUseLocal}
                    >
                      Use
                    </button>
                  )}
                </div>
                {modelInstalling && (
                  <div className="install-progress">
                    <progress
                      value={modelProgress?.downloaded_bytes}
                      max={modelProgress?.total_bytes}
                      aria-label="Model download"
                    />
                    <span>{downloadText}</span>
                    <button
                      type="button"
                      className="quiet small"
                      onClick={onCancelInstall}
                    >
                      Cancel
                    </button>
                  </div>
                )}
              </div>
              <div className="setup-row">
                <div className="setup-row-main">
                  {remoteName ? (
                    <span className="setup-name">
                      {remoteName}
                      <span className="setup-detail">
                        ✓ In use, with your key
                      </span>
                    </span>
                  ) : (
                    <span className="setup-name">
                      Or use your own OpenAI or Anthropic key
                    </span>
                  )}
                  <button
                    type="button"
                    className="quiet small"
                    onClick={onChooseKey}
                  >
                    {remoteName ? "Change ›" : "Choose ›"}
                  </button>
                </div>
              </div>
            </div>
            {modelError && (
              <p role="alert" className="install-error">
                {modelError}
              </p>
            )}
            <p className="setup-footnote">
              Switch any time with the model name below.
            </p>
          </>
        )}
      </OnboardingMessage>

      <OnboardingMessage>
        <StepTitle done={connected}>2 · Bring in your training</StepTitle>
        {connected && !managing ? (
          <>
            <p>
              Connected to {connectedNames.join(" and ")}. New activities sync
              each time you open me.
            </p>
            {dataNotes.map((text) => (
              <p className="setup-note" role="status" key={text}>
                {text}
              </p>
            ))}
            <button
              type="button"
              className="quiet small setup-manage"
              onClick={() => setManaging(true)}
            >
              Manage
            </button>
          </>
        ) : (
          <>
            <div className="setup-card">
              {services.map((service) => (
                <ServiceRow
                  key={service.service}
                  service={service}
                  storage={storage}
                />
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
            </div>
            <p className="setup-footnote">
              New activities sync each time you open me. Logins stay encrypted
              on this Mac.
            </p>
            {connected && (
              <button
                type="button"
                className="quiet small setup-manage"
                onClick={() => setManaging(false)}
              >
                Done
              </button>
            )}
          </>
        )}
      </OnboardingMessage>

      <OnboardingMessage>
        <p>Then ask me anything, like:</p>
        <div className="suggestions start">
          {suggestions.map((suggestion) => (
            <button
              type="button"
              className="chip"
              key={suggestion}
              onClick={() => onAsk(suggestion)}
              disabled={!canSend}
            >
              {suggestion}
            </button>
          ))}
        </div>
      </OnboardingMessage>
    </div>
  );
}
