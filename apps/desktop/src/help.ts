import { invoke } from "@tauri-apps/api/core";
import type { Service } from "./secureStorage";

// Get help (D14): Rust opens an email draft to support in the athlete's mail app, with a short
// details block they can edit. Effortline sends nothing itself.

export type HelpTopic =
  { kind: "general" } | { kind: "sync_problem"; service: Service };

type HelpResponse =
  | { version: 1; status: "opened" }
  | { version: 1; status: "mail_unavailable"; address: string }
  | { version: 1; status: "invalid_request" };

/** Open the draft. Returns null when it opened, or the address to write to when it did not. */
export async function openHelpEmail(topic: HelpTopic): Promise<string | null> {
  const response = await invoke<HelpResponse>("open_help_email", {
    request: { version: 1, topic },
  });
  if (response.version !== 1)
    throw new Error("Unsupported help response version");
  if (response.status === "opened") return null;
  if (response.status === "mail_unavailable") return response.address;
  throw new Error("The help request was not accepted");
}
