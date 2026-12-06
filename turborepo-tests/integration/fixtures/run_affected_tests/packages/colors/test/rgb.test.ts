import { expect, test } from "vitest";
import { red } from "../src/rgb";

test("rgb", () => {
  expect(red(0xff0000)).toBe(255);
});
