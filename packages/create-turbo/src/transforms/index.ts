import { transform as packageManagerTransform } from "./package-manager";
import { transform as officialStarter } from "./official-starter";
import { transform as gitIgnoreTransform } from "./git-ignore";
import { transform as updateReadmeCommands } from "./update-commands-in-readme";
import type { TransformInput, TransformResult } from "./types";

export const transforms: Array<(args: TransformInput) => TransformResult> = [
  officialStarter,
  gitIgnoreTransform,
  packageManagerTransform,
  updateReadmeCommands
];
