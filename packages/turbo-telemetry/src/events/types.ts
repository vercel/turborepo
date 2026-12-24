import { type CreateTurboTelemetry } from "./create-turbo";
import { type TurboIgnoreTelemetry } from "./turbo-ignore";

export interface TelemetryClientClasses {
  "create-turbo": typeof CreateTurboTelemetry;
  "turbo-ignore": typeof TurboIgnoreTelemetry;
}

export interface PackageInfo {
  name: keyof TelemetryClientClasses;
  version: string;
}

export type {
  TelemetryPackageEvent,
  TelemetryPackageEvent as Event
} from "./generated/telemetry-package-event";
