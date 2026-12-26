import {
  managerSpecs,
  managersClean,
  managersConvertLock,
  managersCreate,
  managersRemove
} from "@turbo/repository";
import { applyOperation, toNativeOptions, toNativeProject } from "./native";
import type {
  PackageManager,
  CreateArgs,
  RemoveArgs,
  CleanArgs,
  ConvertArgs,
  ManagerHandler
} from "./types";

function toNativeTarget(name: PackageManager, version: string) {
  return { name, version };
}

function createHandler(packageManager: PackageManager): ManagerHandler {
  return {
    async create(args: CreateArgs): Promise<void> {
      const outcome = managersCreate(
        toNativeProject(args.project),
        toNativeTarget(args.to.name, args.to.version),
        toNativeOptions(args.options)
      );
      await applyOperation(outcome, args.logger, args.project.paths.root);
    },
    async remove(args: RemoveArgs): Promise<void> {
      const outcome = managersRemove(
        toNativeProject(args.project),
        toNativeTarget(packageManager, args.to.version),
        toNativeOptions(args.options)
      );
      await applyOperation(outcome, args.logger, args.project.paths.root);
    },
    async clean(args: CleanArgs): Promise<void> {
      const outcome = managersClean(
        toNativeProject(args.project),
        toNativeOptions(args.options)
      );
      await applyOperation(outcome, args.logger, args.project.paths.root);
    },
    async convertLock(args: ConvertArgs): Promise<void> {
      const outcome = managersConvertLock(
        toNativeProject(args.project),
        toNativeTarget(packageManager, args.to.version),
        toNativeOptions(args.options)
      );
      await applyOperation(outcome, args.logger, args.project.paths.root);
    }
  };
}

export const MANAGERS: Record<PackageManager, ManagerHandler> = {
  aube: createHandler("aube"),
  nub: createHandler("nub"),
  vlt: createHandler("vlt"),
  pnpm: createHandler("pnpm"),
  yarn: createHandler("yarn"),
  npm: createHandler("npm"),
  bun: createHandler("bun")
};

export const MANAGER_SPECS = managerSpecs();
