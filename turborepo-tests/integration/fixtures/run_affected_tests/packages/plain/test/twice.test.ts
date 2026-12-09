import { expect, test } from "vitest";
import { twice } from "../src/twice";

test("twice", () => {
  expect(twice(2)).toBe(4);
});
