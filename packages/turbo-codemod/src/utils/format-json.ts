import os from "node:os";

export function formatJson(value: object): string {
  const text = JSON.stringify(value, null, 2) ?? "";
  return text.replace(/\n/g, os.EOL) + os.EOL;
}
