import path from "node:path";
import fs from "node:fs";

export function assertWritablePath(rootPath: string, filePath: string): void {
  const root = path.resolve(rootPath);
  const target = path.resolve(filePath);
  const relativePath = path.relative(root, target);
  if (
    relativePath === "" ||
    relativePath === ".." ||
    relativePath.startsWith(`..${path.sep}`) ||
    path.isAbsolute(relativePath)
  ) {
    throw new Error(
      `Refusing to write ${filePath}, which is not inside ${root}`
    );
  }

  let current = root;
  for (const segment of relativePath.split(path.sep)) {
    current = path.join(current, segment);
    if (isSymbolicLink(current)) {
      throw new Error(
        `Refusing to write ${filePath}, because ${current} is a symbolic link`
      );
    }
  }
}

function isSymbolicLink(filePath: string): boolean {
  try {
    return fs.lstatSync(filePath).isSymbolicLink();
  } catch {
    return false;
  }
}
