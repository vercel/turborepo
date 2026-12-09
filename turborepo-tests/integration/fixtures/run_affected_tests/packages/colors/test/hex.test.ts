import { expect, test } from "vitest";
import { hex } from "../src/hex";

test("hex", () => {
  expect(hex(255)).toBe("ff");
});
