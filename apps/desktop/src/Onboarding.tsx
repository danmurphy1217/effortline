import { syncStatusLine } from "./secureStorage";
import type { ExportSource } from "./exportImport";
import type { ReactNode } from "react";
import type { LocalModelProgress, LocalModelStatus } from "./localModel";
import {
  selectedModelName,
  selectedProviderName,
  type RemoteModelStatus,
} from "./remoteModel";
import { SourceRows } from "./Sources";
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
 * The messages that open the chat (founder, 2026-11-16): pick a model, bring in training, then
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
  onImportExport,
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
  onImportExport: (source: ExportSource) => void;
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
    .map(
      (service) =>
        storage.notes[service.service] ??
        (service.username
          ? syncStatusLine(
              service.name,
              storage.syncStatus[service.service] ?? null,
              storage.now,
            )
          : null),
    )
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
        {connected ? (
          <>
            <p>
              Connected to {connectedNames.join(" and ")}. New activities sync
              each time you open me. Manage them any time with Sources at the
              top right.
            </p>
            {dataNotes.map((text) => (
              <p className="setup-note" role="status" key={text}>
                {text}
              </p>
            ))}
          </>
        ) : (
          <>
            <SourceRows
              storage={storage}
              importing={importing}
              onAddFiles={onAddFiles}
              onImportExport={onImportExport}
            />
            <p className="setup-footnote">
              New activities sync each time you open me. Logins stay encrypted
              on this Mac. Manage them any time with Sources at the top right.
            </p>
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
