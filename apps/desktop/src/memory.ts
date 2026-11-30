import { invoke } from "@tauri-apps/api/core";

// The athlete's memory (D17): one short document that Effortline keeps from the chats. Rust owns
// it. The Memory page reads it, saves an edit, or clears it, and names the revision it showed, so
// a save never overwrites a change the athlete did not see.

/** The most characters memory may hold; Rust checks the same limit. */
export const MAX_MEMORY_CHARS = 1500;

export type Memory = {
  text: string;
  revision: number;
  updated_at_unix_ms: number | null;
  updated_by: "athlete" | "update" | null;
};

export type MemoryErrorCode =
  "invalid_request" | "locked" | "library_unavailable";

export type RefusedCode = "too_long" | "invalid_text";

type MemoryResponse =
  | {
      version: 1;
      status: "memory";
      memory: Memory;
      automatic_updates: boolean;
    }
  | {
      version: 1;
      status: "conflict";
      memory: Memory;
      automatic_updates: boolean;
    }
  | { version: 1; status: "refused"; code: RefusedCode }
  | { version: 1; status: "error"; code: MemoryErrorCode };

/**
 * What a read, a save, or a clear returned. Only a save or a clear that returns `saved` changed
 * memory. `automaticUpdates` is true when a remote model keeps memory up to date; with the free
 * model on this Mac, memory changes only by hand.
 */
export type MemoryWrite =
  | { kind: "saved"; memory: Memory; automaticUpdates: boolean }
  | { kind: "conflict"; memory: Memory; automaticUpdates: boolean }
  | { kind: "refused"; code: RefusedCode };

/** A failure to read or write memory, with the code that names it. */
export class MemoryFailure extends Error {
  readonly code: MemoryErrorCode;

  constructor(code: MemoryErrorCode) {
    super(code);
    this.code = code;
  }
}

async function call(command: string, request: object): Promise<MemoryWrite> {
  const response = await invoke<MemoryResponse>(command, {
    request: { version: 1, ...request },
  });
  if (response.version !== 1)
    throw new Error("Unsupported memory response version");
  switch (response.status) {
    case "memory":
      return {
        kind: "saved",
        memory: response.memory,
        automaticUpdates: response.automatic_updates,
      };
    case "conflict":
      return {
        kind: "conflict",
        memory: response.memory,
        automaticUpdates: response.automatic_updates,
      };
    case "refused":
      return { kind: "refused", code: response.code };
    case "error":
      throw new MemoryFailure(response.code);
  }
}

export async function loadMemory(): Promise<{
  memory: Memory;
  automaticUpdates: boolean;
}> {
  const result = await call("athlete_memory", {});
  if (result.kind === "refused") throw new Error("Unexpected memory response");
  return { memory: result.memory, automaticUpdates: result.automaticUpdates };
}

export function saveMemory(text: string, revision: number) {
  return call("save_athlete_memory", { text, revision });
}

export function clearMemory(revision: number) {
  return call("clear_athlete_memory", { revision });
}

/** Characters as Rust counts them, so the page and the limit agree. */
export function memoryLength(text: string): number {
  return [...text].length;
}

/** What to tell the athlete when a write did not save. */
export function memoryWriteMessage(write: MemoryWrite): string | null {
  switch (write.kind) {
    case "saved":
      return null;
    case "conflict":
      return "Effortline updated your memory while you were editing. This is the newer version. Make your change again.";
    case "refused":
      return write.code === "too_long"
        ? "Memory can hold up to 1,500 characters. Shorten it, then save."
        : "Memory can hold only plain text. Remove any special characters, then save.";
  }
}

/** What to tell the athlete when memory could not be read or written. */
export function memoryErrorMessage(error: unknown): string {
  if (error instanceof MemoryFailure && error.code === "locked")
    return "Unlock Effortline, then try again.";
  return "Effortline could not open your memory. Try again.";
}
