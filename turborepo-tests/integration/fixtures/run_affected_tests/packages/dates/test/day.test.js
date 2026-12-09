const { day } = require("../src/day");

test("day of the week", () => {
  expect(day(new Date(Date.UTC(2024, 0, 1)))).toBe(1);
});
