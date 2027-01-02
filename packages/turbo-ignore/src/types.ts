import { type TurboIgnoreTelemetry } from "@turbo/telemetry";

export type NonFatalErrorKey =
  | "MISSING_LOCKFILE"
  | "NO_PACKAGE_MANAGER"
  | "UNREACHABLE_PARENT"
  | "INVALID_COMPARISON";

export interface NonFatalError {
  regex: Array<RegExp>;
  message: string;
}

export type NonFatalErrors = Record<NonFatalErrorKey, NonFatalError>;

export type TurboIgnoreArg = string | undefined;

export interface TurboIgnoreOptions {
  directory?: string;
  workspace?: string;
  task?: string;
  fallback?: string;
  turboVersion?: string;
  maxBuffer?: number;
  telemetry?: TurboIgnoreTelemetry;
}
