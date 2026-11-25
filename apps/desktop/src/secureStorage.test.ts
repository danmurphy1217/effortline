import assert from "node:assert/strict";
import test from "node:test";
import {
  SecureStorageFailure,
  secureStorageMessage,
  syncAlert,
  syncStatusLine,
  timeAgo,
  type ServiceSyncStatus,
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

void test("a service's status says when it last synced, and a failure says why and what to do", () => {
  const now = Date.UTC(2026, 10, 25, 15, 0);
  const hour = 60 * 60_000;
  const synced: ServiceSyncStatus = {
    attempted_at: now - 2 * hour,
    last_success_at: now - 2 * hour,
    outcome: {
      status: "done",
      imported: 2,
      already_present: 0,
      unreadable: 0,
      failed: 0,
    },
  };
  assert.equal(syncStatusLine("COROS", synced, now), "Synced 2 hours ago.");
  assert.equal(syncAlert("COROS", synced), null, "a full sync needs nothing");
  const unreachable: ServiceSyncStatus = {
    attempted_at: now - 5 * 60_000,
    last_success_at: now - 26 * hour,
    outcome: { status: "error", code: "unreachable" },
  };
  assert.equal(
    syncStatusLine("Garmin Connect", unreachable, now),
    "Sync failed 5 minutes ago. Effortline could not reach Garmin Connect. It tries again every hour. Last full sync on Nov 24.",
  );
  assert.equal(
    syncAlert("Garmin Connect", unreachable),
    "Garmin Connect did not sync: Effortline could not reach it. New activities may be missing until it does.",
  );
  assert.equal(
    syncAlert("Garmin Connect", {
      ...unreachable,
      outcome: { status: "error", code: "sign_in_unfinished" },
    }),
    "Garmin Connect did not sync. Garmin Connect needs you to sign in again.",
  );
  assert.equal(
    syncAlert("COROS", {
      ...unreachable,
      outcome: { status: "error", code: "locked" },
    }),
    null,
    "a locked app is not a sync failure",
  );
  assert.equal(timeAgo(now - 30_000, now), "just now");
});
