import { expect, test } from "vitest";
import { id } from "../src/id";

test("id", () => {
  expect(id(1)).toBe(1);
});
