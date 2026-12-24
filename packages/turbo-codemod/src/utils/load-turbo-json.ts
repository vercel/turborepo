import { readTurboJson } from "@turbo/utils/turbo-json";

export function loadTurboJson<T>(filePath: string): T {
  return readTurboJson<T>(filePath).value;
}
