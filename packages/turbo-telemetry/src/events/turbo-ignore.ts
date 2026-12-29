import { TelemetryClient } from "../client";
import type { Event } from "./types";

const TASK_ALLOWLIST: Readonly<Array<string>> = [
  "build",
  "test",
  "lint",
  "typecheck",
  "checktypes",
  "check-types",
  "type-check",
  "check"
] as const;

export class TurboIgnoreTelemetry extends TelemetryClient {
  trackArgumentWorkspace(provided: boolean): Event | undefined {
    if (provided) {
      return this.trackCliArgument({
        argument: "workspace",
        value: "provided"
      });
    }
  }

  trackOptionTask(value: string | undefined): Event | undefined {
    if (value) {
      return this.trackCliOption({
        option: "task",
        value: TASK_ALLOWLIST.includes(value) ? value : "other"
      });
    }
  }

  trackOptionFallback(value: string | undefined): Event | undefined {
    if (value) {
      return this.trackCliOption({
        option: "fallback",
        value
      });
    }
  }

  trackOptionDirectory(value: string | undefined): Event | undefined {
    if (value) {
      return this.trackCliOption({
        option: "directory",
        value: "custom"
      });
    }
  }

  trackOptionMaxBuffer(value: number | undefined): Event | undefined {
    if (value !== undefined) {
      return this.trackCliOption({
        option: "max_buffer",
        value: value.toString()
      });
    }
  }
}
