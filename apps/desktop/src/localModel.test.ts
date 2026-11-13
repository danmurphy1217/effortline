import assert from "node:assert/strict";
import test from "node:test";
import { modelErrorMessage } from "./localModel.ts";

void test("model install failures offer a retry and no removed actions", () => {
  assert.match(modelErrorMessage("verification_failed"), /Try again/);
  assert.match(modelErrorMessage("download_failed"), /try again/);
  assert.match(modelErrorMessage("cancelled"), /cancelled/);
  for (const code of ["verification_failed", "download_failed", "unknown"]) {
    assert.doesNotMatch(modelErrorMessage(code), /Remove|reinstall/);
  }
});
