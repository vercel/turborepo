import { editTurboJson as editTurboJsonDocument } from "@turbo/repository";
import type { JsonEditKind } from "@turbo/repository";
import type { TurboJson, TurboJsonEdit } from "./turbo-json";

export function editTurboJson(
  file: TurboJson<unknown>,
  edits: ReadonlyArray<TurboJsonEdit>
): string {
  if (edits.length === 0) {
    return file.text;
  }

  return editTurboJsonDocument(
    file.text,
    edits.map((edit) => {
      const path = Array.from(edit.path);
      switch (edit.kind) {
        case "set": {
          const valueJson = JSON.stringify(edit.value);
          return valueJson === undefined
            ? { kind: "set" as JsonEditKind, path }
            : { kind: "set" as JsonEditKind, path, valueJson };
        }
        case "delete": {
          return { kind: "delete" as JsonEditKind, path };
        }
        case "rename": {
          return { kind: "rename" as JsonEditKind, path, to: edit.to };
        }
      }
    })
  );
}
