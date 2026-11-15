import assert from "node:assert/strict";
import test from "node:test";
import {
  RemoteSettingsFailure,
  remoteSettingsMessage,
  selectedModelName,
  type RemoteModelStatus,
} from "./remoteModel.ts";

void test("each settings failure gets its own message, and unknown errors a safe one", () => {
  assert.equal(
    remoteSettingsMessage(new RemoteSettingsFailure("key_rejected")),
    "The provider did not accept this key. Check it and try again.",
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

void test("the selected model shows by the name Rust gives it", () => {
  const status: RemoteModelStatus = {
    version: 1,
    status: "ok",
    selected: "claude-sonnet-5-5",
    providers: [
      {
        provider: "anthropic",
        name: "Anthropic",
        key_saved: true,
        models: [
          {
            id: "claude-sonnet-5-5",
            name: "Claude Sonnet 5.5",
            detail: "Speed and intelligence",
          },
        ],
      },
    ],
  };
  assert.equal(selectedModelName(status), "Claude Sonnet 5.5");
  assert.equal(selectedModelName({ ...status, selected: null }), null);
  assert.equal(selectedModelName(null), null);
});
