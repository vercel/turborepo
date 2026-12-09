import { expect, test } from "vitest";
import { formatPrice } from "../src/format";

test("formats a price", () => {
  expect(formatPrice(1250)).toBe("12.50");
});
