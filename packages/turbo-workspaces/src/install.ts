import type { PackageManager } from "./types";
import execa from "execa";
import ora from "ora";
import { satisfies } from "semver";
import { ConvertError } from "./errors";
import { Logger } from "./logger";
import type {
  RequestedPackageManagerDetails,
  PackageManagerInstallDetails,
  InstallArgs
} from "./types";

export const PACKAGE_MANAGERS: Record<
  PackageManager,
  Array<PackageManagerInstallDetails>
> = {
  npm: [
    {
      name: "npm",
      template: "npm",
      command: "npm",
      installArgs: ["install"],
      version: "latest",
      executable: "npx",
      semver: "*",
      default: true
    }
  ],
  pnpm: [
    {
      name: "pnpm6",
      template: "pnpm",
      command: "pnpm",
      installArgs: ["install"],
      version: "latest-6",
      executable: "pnpx",
      semver: "6.x"
    },
    {
      name: "pnpm",
      template: "pnpm",
      command: "pnpm",
      installArgs: ["install", "--fix-lockfile"],
      version: "latest",
      executable: "pnpm dlx",
      semver: ">=7",
      default: true
    }
  ],
  yarn: [
    {
      name: "yarn",
      template: "yarn",
      command: "yarn",
      installArgs: ["install"],
      version: "1.x",
      executable: "npx",
      semver: "<2",
      default: true
    },
    {
      name: "berry",
      template: "berry",
      command: "yarn",
      installArgs: ["install", "--no-immutable"],
      version: "stable",
      executable: "yarn dlx",
      semver: ">=2"
    }
  ],
  bun: [
    {
      name: "bun",
      template: "bun",
      command: "bun",
      installArgs: ["install"],
      version: "latest",
      executable: "bunx",
      semver: "^1.0.1",
      default: true
    }
  ],
  vlt: [
    {
      name: "vlt",
      template: "vlt",
      command: "vlt",
      installArgs: ["install"],
      version: "latest",
      executable: "vlx",
      semver: ">=1.9.0",
      default: true
    }
  ],
  nub: [
    {
      name: "nub",
      template: "nub",
      command: "nub",
      installArgs: ["install"],
      version: "latest",
      executable: "nub exec",
      semver: "*",
      default: true
    }
  ],
  aube: [
    {
      name: "aube",
      template: "aube",
      command: "aube",
      installArgs: ["install"],
      version: "latest",
      executable: "aube",
      semver: "*",
      default: true
    }
  ]
};

export function getPackageManagerMeta(
  packageManager: RequestedPackageManagerDetails
) {
  const { version, name } = packageManager;
  if (version) {
    return PACKAGE_MANAGERS[name].find((manager) =>
      satisfies(version, manager.semver)
    );
  }
  return PACKAGE_MANAGERS[name].find((manager) => {
    return manager.default;
  });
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
