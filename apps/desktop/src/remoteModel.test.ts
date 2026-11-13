import assert from "node:assert/strict";
import test from "node:test";
import { RemoteSettingsFailure, remoteSettingsMessage } from "./remoteModel.ts";

void test("each settings failure gets its own message, and unknown errors a safe one", () => {
  assert.equal(
    remoteSettingsMessage(new RemoteSettingsFailure("key_rejected")),
    "OpenAI did not accept this key. Check it and try again.",
  );
  assert.equal(
    remoteSettingsMessage(new RemoteSettingsFailure("locked")),
    "Unlock Effortline first.",
  );
  assert.equal(
    remoteSettingsMessage(new Error("network")),
    "Effortline could not save this setting. Try again.",
  );
});
