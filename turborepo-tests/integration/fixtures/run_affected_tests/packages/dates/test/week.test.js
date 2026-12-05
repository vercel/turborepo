const { week } = require("../src/week");

test("week of the month", () => {
  expect(week(new Date(Date.UTC(2024, 0, 15)))).toBe(2);
});
