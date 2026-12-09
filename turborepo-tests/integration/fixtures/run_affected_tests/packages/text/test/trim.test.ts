import { expect, test } from "vitest";
import { trimEnd } from "../src/trim";

test("trims the end", () => {
  expect(trimEnd("a  ")).toBe("a");
});
