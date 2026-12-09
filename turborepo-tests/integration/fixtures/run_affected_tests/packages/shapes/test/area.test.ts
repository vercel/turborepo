import { expect, test } from "vitest";
import { area } from "../src/area";

test("area", () => {
  expect(area(2, 3)).toBe(6);
});
