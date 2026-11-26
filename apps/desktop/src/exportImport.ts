import { Channel, invoke } from "@tauri-apps/api/core";
import type { ImportResultMessages } from "./librarySave";

// Importing a whole Garmin Connect or COROS export (D14): its zip archive or the folder it unzips
// to. Rust walks it and saves each FIT file; progress and the result are counts.

export type ExportSource = "zip" | "folder";

export type ExportImportError =
  | "invalid_request"
  | "locked"
  | "library_busy"
  | "library_location_unavailable"
  | "randomness_unavailable"
  | "unreadable"
  | "not_an_archive"
  | "too_many_files";

export type ExportCounts = {
  found: number;
  saved: number;
  already_present: number;
  failed: number;
};

export type ExportProgress =
  | { version: 1; status: "started"; batch_id: string }
  | { version: 1; status: "counted"; batch_id: string; counts: ExportCounts };

export type ExportResponse =
  | { version: 1; status: "picker_cancelled" }
  | { version: 1; status: "error"; code: ExportImportError }
  | {
      version: 1;
      status: "completed";
      cancelled: boolean;
      counts: ExportCounts;
      unreadable: number;
    };

export async function importExport(
  source: ExportSource,
  onProgress: (progress: ExportProgress) => void,
): Promise<ExportResponse> {
  const channel = new Channel<ExportProgress>();
  channel.onmessage = (progress) => {
    if (progress.version === 1) onProgress(progress);
  };
  const response = await invoke<ExportResponse>("import_export", {
    request: { version: 1, source },
    onProgress: channel,
  });
  if (response.version !== 1)
    throw new Error("Unsupported export import response version");
  return response;
}

function count(value: number, one: string, many: string): string {
  return `${value.toLocaleString("en-US")} ${value === 1 ? one : many}`;
}

export function exportProgressMessage(progress: ExportProgress | null): string {
  if (!progress) return "Choose your export in the file window.";
  if (progress.status === "started") return "Reading your export…";
  const { found, saved } = progress.counts;
  return `Reading your export: ${count(found, "activity", "activities")} found, ${saved.toLocaleString("en-US")} added so far.`;
}

export function exportResultMessages(
  response: Extract<ExportResponse, { status: "completed" }>,
): ImportResultMessages {
  const { saved, already_present, failed } = response.counts;
  const added =
    saved > 0
      ? `Added ${count(saved, "activity", "activities")} from your export.`
      : "Your export had no new activities.";
  const present =
    already_present > 0
      ? ` ${count(already_present, "was", "were")} already saved.`
      : "";
  const problems: string[] = [];
  if (failed > 0)
    problems.push(
      `${count(failed, "activity", "activities")} could not be saved.`,
    );
  if (response.unreadable > 0)
    problems.push(
      `${count(response.unreadable, "file", "files")} in the export could not be read.`,
    );
  return {
    summary: `${response.cancelled ? "Stopped. " : ""}${added}${present}`,
    problems,
  };
}

export function exportErrorMessage(code: ExportImportError): string {
  switch (code) {
    case "locked":
      return "Unlock Effortline, then try again.";
    case "library_busy":
      return "Another import is running. Try again when it ends.";
    case "not_an_archive":
      return "That file is not a zip archive. Choose the zip your provider sent, or its folder.";
    case "unreadable":
      return "Effortline could not read that file or folder. Try again.";
    case "too_many_files":
      return "That export holds more activities than one import can take.";
    case "invalid_request":
    case "library_location_unavailable":
    case "randomness_unavailable":
      return "Effortline could not start the import. Try again.";
  }
}
