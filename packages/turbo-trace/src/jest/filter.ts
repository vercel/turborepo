import {
  inRepository,
  keepEverything,
  loadSelection,
  report
} from "../selection";

/**
 * Jest's `filter` option: the test files jest found, without those the
 * selection drops. Jest calls it once for each project, with paths alone:
 * it cannot tell which run this is. So it drops nothing for a document that
 * was made for one run (version 3): `withTurboTrace` reads those.
 */
async function filter(
  tests: string[]
): Promise<{ filtered: (string | { test: string })[] }> {
  let selection = loadSelection("jest");
  if (selection && selection.version >= 3) {
    keepEverything(
      "the selection was made by turbo run for one run, which the filter module cannot check (use withTurboTrace)"
    );
    selection = undefined;
  }
  const kept = tests.filter(
    (test) => !selection?.dropped.has(inRepository(selection, test))
  );
  if (selection) {
    report(selection, "jest", process.cwd(), kept.length, tests.length);
  }
  // Jest 30 reads the paths and jest 27 to 29 read the objects. Each ignores
  // the other form.
  return { filtered: [...kept, ...kept.map((test) => ({ test }))] };
}

export default filter;
