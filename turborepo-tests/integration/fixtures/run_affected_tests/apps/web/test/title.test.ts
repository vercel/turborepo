import { expect, test } from "vitest";
import { title } from "../src/title";

test("capitalizes", () => {
  expect(title("hello")).toBe("Hello");
});
