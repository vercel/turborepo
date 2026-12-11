import { readRegularFile } from "@turbo/utils";
import { parse as JSON5Parse } from "json5";

export function loadTurboJson<T>(filePath: string): T {
  const contents = readRegularFile(filePath).toString("utf8");
  return JSON5Parse(contents);
}
