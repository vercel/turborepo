import nodeFs from "node:fs";
import path from "node:path";

function directoryInfo({ directory }: { directory: string }) {
  const dir = path.resolve(process.cwd(), directory);
  return { exists: nodeFs.existsSync(dir), absolute: dir };
}

export { directoryInfo };
