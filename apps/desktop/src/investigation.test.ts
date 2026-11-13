/// <reference types="node" />
import assert from "node:assert/strict";
import test from "node:test";
import {
  investigationProgressMessage,
  type InvestigationProgress,
} from "./investigation.ts";

void test("investigation progress is short and names a Keychain wait", () => {
  const opening: InvestigationProgress = {
    version: 1,
    stage: "opening_library",
    elapsed_ms: 2_000,
  };
  assert.equal(
    investigationProgressMessage(opening, 2),
    "Opening your library…",
  );
  assert.match(investigationProgressMessage(opening, 12), /Keychain access/);

  const inference: InvestigationProgress = {
    version: 1,
    stage: "generating_explanation",
    elapsed_ms: 22_000,
  };
  assert.equal(investigationProgressMessage(inference, 22), "Writing a reply…");
  assert.equal(investigationProgressMessage(null, 0), "Thinking…");
});
