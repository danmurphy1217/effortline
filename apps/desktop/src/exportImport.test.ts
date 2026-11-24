import assert from "node:assert/strict";
import test from "node:test";
import {
  exportErrorMessage,
  exportProgressMessage,
  exportResultMessages,
} from "./exportImport.ts";

void test("export progress counts what was found and added so far", () => {
  assert.equal(
    exportProgressMessage(null),
    "Choose your export in the file window.",
  );
  assert.equal(
    exportProgressMessage({
      version: 1,
      status: "counted",
      batch_id: "b",
      counts: { found: 1200, saved: 1, already_present: 1199, failed: 0 },
    }),
    "Reading your export: 1,200 activities found, 1 added so far.",
  );
});

void test("an export result says what was added and what could not be read", () => {
  const result = exportResultMessages({
    version: 1,
    status: "completed",
    cancelled: false,
    counts: { found: 5, saved: 3, already_present: 1, failed: 1 },
    unreadable: 2,
  });
  assert.equal(
    result.summary,
    "Added 3 activities from your export. 1 was already saved.",
  );
  assert.deepEqual(result.problems, [
    "1 activity could not be saved.",
    "2 files in the export could not be read.",
  ]);
  assert.equal(
    exportResultMessages({
      version: 1,
      status: "completed",
      cancelled: true,
      counts: { found: 0, saved: 0, already_present: 0, failed: 0 },
      unreadable: 0,
    }).summary,
    "Stopped. Your export had no new activities.",
  );
  assert.equal(
    exportErrorMessage("not_an_archive"),
    "That file is not a zip archive. Choose the zip your provider sent, or its folder.",
  );
});
