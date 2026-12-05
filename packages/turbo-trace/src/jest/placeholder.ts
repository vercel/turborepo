// The test file that jest runs when the plugin drops every test file of a
// run: see `PLACEHOLDER`. It is run as a test file of the project, with the
// project's environment, whether or not that puts `test` in the globals.
const from = "@jest/globals";
const { test } =
  typeof (globalThis as { test?: unknown }).test === "function"
    ? (globalThis as unknown as {
        test: (name: string, fn: () => void) => void;
      })
    : (require(from) as { test: (name: string, fn: () => void) => void });

test("no test file of this run is affected by the change", () => undefined);
