import assert from "node:assert/strict";
import test from "node:test";
import {
  SecureStorageFailure,
  secureStorageMessage,
  syncMessage,
} from "./secureStorage.ts";

void test("each login failure names the service, and unknown errors get a safe message", () => {
  assert.equal(
    secureStorageMessage("COROS", new SecureStorageFailure("login_rejected")),
    "COROS did not accept this login. Check it and try again.",
  );
  assert.equal(
    secureStorageMessage("COROS", new Error("network")),
    "Effortline could not save this login. Try again.",
  );
});

void test("a sync result says what was added, and a run with nothing new says so", () => {
  const done = {
    version: 1 as const,
    status: "done" as const,
    service: "coros" as const,
    already_present: 4,
    failed: 0,
  };
  assert.equal(
    syncMessage("COROS", { ...done, imported: 3 }),
    "Added 3 new activities from COROS.",
  );
  assert.equal(
    syncMessage("COROS", { ...done, imported: 1, failed: 2 }),
    "Added 1 new activity from COROS. 2 could not be read.",
  );
  assert.equal(
    syncMessage("COROS", { ...done, imported: 0 }),
    "COROS is up to date.",
  );
});
