import assert from "node:assert/strict";
import test from "node:test";
import { DeleteFailure, deleteMessage } from "./deleteEverything.ts";

void test("each deletion failure says what happened, and unknown errors get a safe message", () => {
  assert.equal(
    deleteMessage(new DeleteFailure("busy")),
    "A sync or an import is running. Try again when it ends.",
  );
  assert.equal(
    deleteMessage(new DeleteFailure("secrets_not_deleted")),
    "Your library is deleted, but a login or key could not be removed from the Keychain. Try again.",
  );
  assert.equal(
    deleteMessage(new Error("network")),
    "Effortline could not delete everything. Try again.",
  );
});
