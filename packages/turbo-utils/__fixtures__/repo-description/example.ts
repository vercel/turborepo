import type { RepoDescription } from "@turbo/utils/types";

export const description = {
  root: "/repo",
  packageManager: {
    name: "pnpm",
    variant: "pnpm9",
    declaredVersion: "9.12.3",
    lockfile: "pnpm-lock.yaml",
    registryCommand: {
      executable: "pnpm",
      args: ["dlx"]
    }
  },
  globs: ["packages/*"],
  packages: [
    {
      name: "app",
      path: "packages/app"
    },
    {
      name: "ui",
      path: "packages/ui"
    }
  ]
} satisfies RepoDescription;
