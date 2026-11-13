/// <reference types="node" />
import assert from "node:assert/strict";
import test from "node:test";
import {
  batchCommandErrorMessage,
  batchFileErrorMessage,
  importProgressMessage,
  importResultMessages,
  type BatchFileOutcome,
} from "./librarySave.ts";

void test("permission waits name Keychain and do not claim storage work or progress percentages", () => {
  const message = importProgressMessage({
    version: 1,
    status: "save_stage",
    batch_id: "batch",
    index: 1,
    total: 3,
    name: "run.fit",
    progress: { version: 1, status: "started", stage: "keychain_access" },
  });
  assert.match(message, /1 of 3/);
  assert.match(message, /Keychain access/);
  assert.doesNotMatch(message, /%|Added|Saved/);
});

void test("slow commits stay unconfirmed until the import response arrives", () => {
  const finished = importProgressMessage({
    version: 1,
    status: "save_stage",
    batch_id: "batch",
    index: 2,
    total: 3,
    name: "run.fit",
    progress: {
      version: 1,
      status: "finished",
      stage: "database_commit",
      elapsed_ms: 30000,
      succeeded: true,
    },
  });
  assert.match(finished, /Adding file 2 of 3/);
  assert.doesNotMatch(finished, /Added|Saved|Keychain/);
});

void test("batch FIT and storage failures have useful safe messages", () => {
  assert.match(batchFileErrorMessage("fit_corrupt"), /checksum/);
  assert.match(batchFileErrorMessage("fit_too_large"), /16 MiB/);
  assert.match(batchFileErrorMessage("library_secret_unavailable"), /Keychain/);
  assert.match(
    batchFileErrorMessage("library_secret_unavailable"),
    /Always Allow/,
  );
  assert.match(
    batchFileErrorMessage("library_secret_unavailable"),
    /add the files again/,
  );
  assert.match(batchFileErrorMessage("file_read_failed"), /file access/);
  assert.match(
    batchCommandErrorMessage("randomness_unavailable"),
    /secure import session/,
  );
});

void test("import results count each outcome and list each failure once", () => {
  const file = (
    index: number,
    name: string,
    status: BatchFileOutcome["status"],
    code: BatchFileOutcome["code"] = null,
  ): BatchFileOutcome => ({ index, name, status, code, activity: null });

  const cancelled = importResultMessages(
    [
      file(4, "later.fit", "not_imported"),
      file(1, "saved.fit", "saved"),
      file(2, "duplicate.fit", "already_present"),
      file(3, "broken.fit", "failed", "fit_corrupt"),
    ],
    true,
  );
  assert.equal(
    cancelled.summary,
    "Added 1 activity. 1 was already saved. 1 failed. 1 was not added because you cancelled.",
  );
  assert.equal(cancelled.problems.length, 1);
  assert.match(cancelled.problems[0], /^broken\.fit: .*checksum/);

  const stopped = importResultMessages(
    [
      file(1, "a.fit", "failed", "library_secret_unavailable"),
      file(2, "b.fit", "not_imported", "library_secret_unavailable"),
      file(3, "c.fit", "not_imported", "library_secret_unavailable"),
    ],
    false,
  );
  assert.equal(
    stopped.summary,
    "Added 0 activities. 1 failed. 2 were not added.",
  );
  assert.deepEqual(stopped.problems, [
    `a.fit: ${batchFileErrorMessage("library_secret_unavailable")}`,
  ]);

  const clean = importResultMessages(
    [file(1, "a.fit", "saved"), file(2, "b.fit", "saved")],
    false,
  );
  assert.equal(clean.summary, "Added 2 activities.");
  assert.deepEqual(clean.problems, []);
});
