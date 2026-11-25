import { useState } from "react";
import { HelpFallbackDialog } from "./AppMenu";
import { openHelpEmail } from "./help";
import { syncAlert } from "./secureStorage";
import type { SecureStorage } from "./useSecureStorage";

/**
 * A banner under the header for each connected service whose last sync needs the athlete, from
 * launch, Sync now, or the hourly sync in the background. It stays until a sync succeeds or the
 * athlete dismisses that failure; a later failure shows again.
 */
export function SyncAlerts({ storage }: { storage: SecureStorage }) {
  // The failure each service's banner was dismissed for, by its time.
  const [dismissed, setDismissed] = useState<Partial<Record<string, number>>>(
    {},
  );
  const [helpFallback, setHelpFallback] = useState<string | null>(null);
  const alerts = storage.needsAttention.flatMap((service) => {
    const status = storage.syncStatus[service.service];
    const text = syncAlert(service.name, status ?? null);
    if (!status || !text || dismissed[service.service] === status.attempted_at)
      return [];
    const signIn =
      status.outcome.status === "error" &&
      status.outcome.code === "sign_in_unfinished";
    return [{ service, status, text, signIn }];
  });
  if (alerts.length === 0) return null;
  return (
    <section className="sync-alerts" aria-label="Sync problems">
      {alerts.map(({ service, status, text, signIn }) => (
        <div className="sync-alert" role="alert" key={service.service}>
          <p>{text}</p>
          <span className="sync-alert-actions">
            <button
              type="button"
              className="quiet small"
              disabled={storage.syncing !== null}
              onClick={() => void storage.sync(service)}
            >
              {storage.syncing === service.service
                ? "Syncing…"
                : signIn
                  ? "Sign in"
                  : "Try again"}
            </button>
            <button
              type="button"
              className="quiet small"
              onClick={() => {
                void openHelpEmail({
                  kind: "sync_problem",
                  service: service.service,
                })
                  .then(setHelpFallback)
                  .catch(() => setHelpFallback(""));
              }}
            >
              Report
            </button>
            <button
              type="button"
              className="quiet small"
              aria-label={`Dismiss the ${service.name} sync problem`}
              onClick={() =>
                setDismissed((current) => ({
                  ...current,
                  [service.service]: status.attempted_at,
                }))
              }
            >
              Dismiss
            </button>
          </span>
        </div>
      ))}
      {helpFallback !== null && (
        <HelpFallbackDialog
          address={helpFallback}
          onClose={() => setHelpFallback(null)}
        />
      )}
    </section>
  );
}
