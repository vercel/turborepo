import { readTurboJson } from "@turbo/utils";

export function loadTurboJson<T>(filePath: string): T {
  return readTurboJson<T>(filePath).value;
}
