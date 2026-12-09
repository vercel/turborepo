const { withTurboTrace } = require("@turbo/trace/jest");

module.exports = withTurboTrace({
  testEnvironment: "node",
  testMatch: ["<rootDir>/test/**/*.test.js"],
});
