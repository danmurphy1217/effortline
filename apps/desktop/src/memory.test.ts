import assert from "node:assert/strict";
import test from "node:test";
import {
  MemoryFailure,
  memoryErrorMessage,
  memoryLength,
  memoryWriteMessage,
  type Memory,
} from "./memory.ts";

const memory: Memory = {
  text: "## Goals",
  revision: 2,
  updated_at_unix_ms: null,
  updated_by: null,
};

void test("a write that did not save says why, and a saved one says nothing", () => {
  assert.equal(
    memoryWriteMessage({ kind: "saved", memory, automaticUpdates: true }),
    null,
  );
  assert.equal(
    memoryWriteMessage({ kind: "conflict", memory, automaticUpdates: false }),
    "Effortline updated your memory while you were editing. This is the newer version. Make your change again.",
  );
  assert.equal(
    memoryWriteMessage({ kind: "refused", code: "too_long" }),
    "Memory can hold up to 1,500 characters. Shorten it, then save.",
  );
});

void test("a locked app asks for the unlock, and other failures get a safe message", () => {
  assert.equal(
    memoryErrorMessage(new MemoryFailure("locked")),
    "Unlock Effortline, then try again.",
  );
  assert.equal(
    memoryErrorMessage(new Error("network")),
    "Effortline could not open your memory. Try again.",
  );
});

void test("the length counts characters as Rust does, not UTF-16 units", () => {
  assert.equal(memoryLength("é🏃"), 2);
});
