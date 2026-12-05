import { expect, test } from "vitest";
import { edge } from "../src/edge";

test("edge", () => {
  expect(edge(2, 3)).toBe(10);
});
