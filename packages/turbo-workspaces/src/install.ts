import type { PackageManager } from "./types";
import execa from "execa";
import ora from "ora";
import {
  packageManagerInstallDetails,
  packageManagerInstallMeta
} from "@turbo/repository";
import { ConvertError } from "./errors";
import { Logger } from "./logger";
import { toNativeInstallMeta } from "./native";
import type {
  RequestedPackageManagerDetails,
  PackageManagerInstallDetails,
  InstallArgs
} from "./types";

const NATIVE_PACKAGE_MANAGERS = packageManagerInstallDetails();

function managerDetails(packageManager: PackageManager) {
  return (NATIVE_PACKAGE_MANAGERS[packageManager] ?? []).map(
    toNativeInstallMeta
  );
}

export const PACKAGE_MANAGERS: Record<
  PackageManager,
  Array<PackageManagerInstallDetails>
> = {
  npm: managerDetails("npm"),
  pnpm: managerDetails("pnpm"),
  yarn: managerDetails("yarn"),
  bun: managerDetails("bun"),
  vlt: managerDetails("vlt"),
  nub: managerDetails("nub"),
  aube: managerDetails("aube")
};

export function getPackageManagerMeta(
  packageManager: RequestedPackageManagerDetails
) {
  const meta = packageManagerInstallMeta({
    name: packageManager.name,
    version: packageManager.version
  });
  return meta ? toNativeInstallMeta(meta) : undefined;
}

export async function install(args: InstallArgs) {
  const { to, logger, options } = args;

  const installLogger = logger ?? new Logger(options);
  const packageManager = getPackageManagerMeta(to);

  if (!packageManager) {
    throw new ConvertError("Unsupported package manager version.", {
      type: "package_manager-unsupported_version"
    });
  }

  installLogger.subStep(
    `running "${packageManager.command} ${packageManager.installArgs.join(
      " "
    )}"`
  );
  if (!options?.dry) {
    let spinner;
    if (installLogger.interactive) {
      spinner = ora({
        text: "installing dependencies...",
        spinner: {
          frames: installLogger.installerFrames()
        }
      }).start();
    }

    try {
      await execa(packageManager.command, packageManager.installArgs, {
        cwd: args.project.paths.root,
        preferLocal: true,
        shell: process.platform === "win32",
        // Prevents the child process from inheriting stdin, which can cause
        // hangs when running via bunx (e.g., `bunx create-turbo`)
        stdin: "ignore"
      });
      if (spinner) {
        spinner.stop();
      }
      installLogger.subStep(`dependencies installed`);
    } catch (err) {
      installLogger.subStepFailure(`failed to install dependencies`);
      throw err;
    }
  }
}
