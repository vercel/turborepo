# turborepo-telemetry

Handles anonymous telemetry for Turborepo, sending usage events to the Vercel API in the background with buffering and batching.

## Architecture

```
                                    ┌─────────────────────────────────────────┐
                                    │              Worker (tokio)             │
                                    │                                         │
┌────────────────┐   unbounded       │  ┌────────┐         ┌───────────────┐  │
│ Telemetry value│ ─────────────────►│  │ Buffer │ ──────► │ TelemetryAPI  │  │
└────────────────┘   mpsc channel    │  └────────┘         └───────────────┘  │
                                    │                                         │
                                    │  Flush triggers:                        │
                                    │    - Buffer hits 10 events              │
                                    │    - 1 second timeout                   │
                                    │    - Shutdown signal                    │
                                    └─────────────────────────────────────────┘
```

**Key components:**

- `Telemetry` - A cloneable value carried by event builders; it routes events to the sender, stays inert when the user opted out, and preserves event construction before initialization.
- `BatchWorker` (in `turborepo-api-client`) - Background tokio task that buffers events and flushes them in batches. Telemetry and analytics share it with their own senders and batch policies.
- `TelemetrySink` - Run-event sink that turns run-path errors into telemetry events.
- `TelemetryConfig` - Persisted config at `~/.config/turborepo/telemetry.json` containing enabled state, anonymous ID, and private salt.

**Event types** (`events/`): `CommandEvent`, `RepoEvent`, `TaskEvent`, `GenericEvent`

## Notes

- **Telemetry is optional.** Disable via:
  - `turbo telemetry disable`
  - `TURBO_TELEMETRY_DISABLED=1`
  - `DO_NOT_TRACK=1`
- **All data is anonymized.** Sensitive fields (task names, package names) are one-way hashed with a per-machine salt that never leaves the machine.
- **Non-blocking.** Events are sent asynchronously; failures are silently logged.
- **Node port exists.** Changes here should be reflected in `packages/turbo-telemetry/src/config.ts`.

See https://turborepo.dev/docs/telemetry for full documentation.
