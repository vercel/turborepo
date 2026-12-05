// The test file that jest runs when the plugin drops every test file of a
// run: see `PLACEHOLDER`. It is run as a test file of the project, with the
// project's environment, whether or not that puts `test` in the globals.
const from = "@jest/globals";

interface Expect {
  (value: unknown): { toBe(expected: unknown): void };
  setState(state: Record<string, unknown>): void;
}

type Test = (name: string, fn: () => void) => void;

const globals = globalThis as { test?: unknown; expect?: unknown };

const test: Test =
  typeof globals.test === "function"
    ? (globals.test as Test)
    : (require(from) as { test: Test }).test;

/** Jest's own `expect`, also where a setup file put another one in the globals. */
const jestExpect = (): Expect => {
  try {
    return (require(from) as { expect: Expect }).expect;
  } catch {
    return globals.expect as Expect;
  }
};

test("no test file of this run is affected by the change", () => {
  // A setup file can want something of every test: an assertion
  // (`expect.hasAssertions()`), or a number of them (`expect.assertions(n)`).
  // This test makes one assertion, and then takes back what was asked of it.
  // Nothing here may fail the test: it stands for a run that passes.
  try {
    const expect = jestExpect();
    expect(true).toBe(true);
    expect.setState({
      expectedAssertionsNumber: null,
      expectedAssertionsNumberError: undefined,
      isExpectingAssertions: false,
      isExpectingAssertionsError: undefined
    });
  } catch {
    // An `expect` that is not jest's.
  }
});
