import type { PackageManager } from "../types";
import type { ManagerHandler } from "../types";
import { aube } from "./aube";
import { nub } from "./nub";
import { pnpm } from "./pnpm";
import { npm } from "./npm";
import { yarn } from "./yarn";
import { bun } from "./bun";
import { vlt } from "./vlt";

// Detection runs in this order. vlt must come before pnpm because it can
// read its workspaces from pnpm-workspace.yaml, which pnpm also detects.
export const MANAGERS: Record<PackageManager, ManagerHandler> = {
  aube,
  nub,
  vlt,
  pnpm,
  yarn,
  npm,
  bun
};
