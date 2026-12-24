import { type CreateTurboTelemetry } from "@turbo/telemetry";
import type { PackageManager } from "@turbo/utils/types";

export type CreateCommandArgument = string | undefined;

export interface CreateCommandOptions {
  packageManager?: PackageManager;
  skipInstall?: boolean;
  skipTransforms?: boolean;
  turboVersion?: string;
  example?: string;
  examplePath?: string;
  git?: boolean;
  telemetry: CreateTurboTelemetry | undefined;
}
