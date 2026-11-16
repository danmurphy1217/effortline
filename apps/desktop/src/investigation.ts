import { Channel, invoke } from "@tauri-apps/api/core";
import { type SaveErrorCode } from "./librarySave.ts";

export const MAX_CHAT_MESSAGE_CHARS = 800;

type RunningEvidence = {
  source_id: string;
  started_at_unix_ms: number;
  duration_seconds: number;
  distance_m: number;
  pace_seconds_per_km: number;
  sample_count: number;
  heart_rate_sample_count: number;
  median_heart_rate_bpm: number | null;
};

type GeneratedExplanation = { text: string; citations: string[] };

export type InvestigationStage =
  | "opening_library"
  | "analyzing_activities"
  | "verifying_model"
  | "loading_model"
  | "thinking"
  | "generating_explanation";

export type InvestigationProgress = {
  version: 1;
  stage: InvestigationStage;
  elapsed_ms: number;
};

// A stage, or the reply so far while the model writes it.
type TrainingChatProgress =
  | ({ kind: "stage" } & InvestigationProgress)
  | { kind: "reply"; version: 1; text: string };

export type TrainingChatReply = {
  text: string;
  kind: "general" | "evidence";
  origin: "model";
  citations: string[];
};

export type TrainingChatError = {
  code:
    | "invalid_request"
    | "busy"
    | "model_not_installed"
    | "model_unavailable"
    | "unsafe_model_response"
    | "remote_key_missing"
    | "remote_key_rejected"
    | "remote_limit"
    | "remote_unavailable"
    | "history_unavailable";
};

/** One saved turn of the chat, as the app shows it when it opens. */
export type ShownTurn = {
  user: string;
  /** The reply, or null when nothing needed saying. */
  reply: { text: string; citation_count: number } | null;
};

type TrainingChatHistory =
  | { version: 1; status: "ok"; turns: ShownTurn[] }
  | { version: 1; status: "error" };

export type TrainingChatResponse =
  | {
      version: 1;
      status: "turn";
      reply: TrainingChatReply;
      evidence: RunningInvestigationResponse | null;
    }
  | { version: 1; status: "error"; code: TrainingChatError }
  // The model chose to say nothing, as for "thanks".
  | { version: 1; status: "quiet" };

const stageMessages: Record<InvestigationStage, string> = {
  opening_library: "Opening your library…",
  analyzing_activities: "Looking at your activities…",
  verifying_model: "Getting ready…",
  loading_model: "Waking up the model…",
  thinking: "Thinking it through…",
  generating_explanation: "Writing a reply…",
};

export function investigationProgressMessage(
  progress: InvestigationProgress | null,
  elapsedSeconds: number,
): string {
  if (!progress) return "Thinking…";
  // A Keychain prompt can open behind the app and stall the library open.
  if (progress.stage === "opening_library" && elapsedSeconds >= 10) {
    return `${stageMessages.opening_library} If macOS asks for Keychain access, allow it.`;
  }
  return stageMessages[progress.stage];
}

type HeartRateResult =
  | {
      status: "available";
      previous_median_bpm: number;
      recent_median_bpm: number;
    }
  | {
      status: "insufficient_coverage";
      previous_qualified_runs: number;
      recent_qualified_runs: number;
      required_runs_per_period: number;
      minimum_samples_per_run: number;
      minimum_coverage_percent: number;
    };

type RunningInvestigationResponse =
  | {
      version: 1;
      status: "compared";
      previous_runs: RunningEvidence[];
      recent_runs: RunningEvidence[];
      pace: {
        previous_median_seconds_per_km: number;
        recent_median_seconds_per_km: number;
        change_percent: number;
      };
      heart_rate: HeartRateResult;
      device_history: "consistent" | "mixed" | "missing" | "mixed_or_missing";
      explanation: GeneratedExplanation | null;
      explanation_error:
        | "verification_failed"
        | "install_in_progress"
        | "location_unavailable"
        | "model_load_failed"
        | "inference_failed"
        | null;
    }
  | {
      version: 1;
      status: "insufficient_data";
      eligible_runs: number;
      required_runs: number;
      reason: "too_few_runs" | "ambiguous_period_boundary";
    }
  | { version: 1; status: "error"; code: SaveErrorCode };

export async function sendTrainingChatMessage(
  message: string,
  onProgress: (progress: InvestigationProgress) => void,
  onReply: (textSoFar: string) => void,
): Promise<TrainingChatResponse> {
  const channel = new Channel<TrainingChatProgress>();
  channel.onmessage = (update) => {
    if (update.version !== 1) return;
    if (update.kind === "reply") onReply(update.text);
    else onProgress(update);
  };
  const response = await invoke<TrainingChatResponse>("training_chat", {
    request: { version: 1, message },
    progress: channel,
  });
  if (response.version !== 1)
    throw new Error("Unsupported training chat response version");
  return response;
}

/** The newest turns of the one long-running chat, oldest first. */
export async function loadTrainingChat(): Promise<ShownTurn[]> {
  const history = await invoke<TrainingChatHistory>("load_training_chat");
  if (history.version !== 1)
    throw new Error("Unsupported training chat history version");
  if (history.status === "error")
    throw new Error("The saved chat could not be read");
  return history.turns;
}

export function trainingChatErrorMessage(error: TrainingChatError): string {
  switch (error.code) {
    case "invalid_request":
      return "Enter a question with no more than 800 characters.";
    case "busy":
      return "Effortline is still working on the previous message.";
    case "model_not_installed":
      return "Install the local model to chat.";
    case "model_unavailable":
      return "The local model could not answer. Try again.";
    case "unsafe_model_response":
      return "Effortline could not verify that reply. Try asking in another way.";
    case "remote_key_missing":
      return "Your OpenAI key is missing. Add it again in Model, or use the model on this Mac.";
    case "remote_key_rejected":
      return "OpenAI did not accept your key. Update it in Model.";
    case "remote_limit":
      return "Your OpenAI key reached its usage limit. Check your OpenAI billing, or use the model on this Mac.";
    case "remote_unavailable":
      return "Effortline could not reach OpenAI. Check your connection and try again.";
    case "history_unavailable":
      return "Effortline could not open your saved chat. Try again.";
  }
}
