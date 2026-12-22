import type { EnvWildcard } from "@turbo/types";

const wildcard = "*";
const wildcardEscape = "\\";

// Patterns come from `turbo.json`, so they are untrusted. Compiling one to a
// regex (`*a*a*...*b` to `.*a.*a.*...b`) lets a backtracking engine explore
// exponentially many wildcard splits before a failing match gives up, so
// patterns are matched by hand instead.
type PatternToken = { kind: "literal"; char: string } | { kind: "wildcard" };

export interface Testable {
  test: (input: string) => boolean;
  source: string;
}

const NO_PATTERNS: Testable = {
  source: "",
  test(_: string): boolean {
    return false;
  }
};

function parsePattern(pattern: string): Array<PatternToken> {
  const tokens: Array<PatternToken> = [];

  for (let i = 0; i < pattern.length; i++) {
    const char = pattern[i];
    if (char === wildcard) {
      // Collapse adjacent wildcards into a single one.
      if (tokens.at(-1)?.kind !== "wildcard") {
        tokens.push({ kind: "wildcard" });
      }
    } else if (char === wildcardEscape && pattern[i + 1] === wildcard) {
      // Found a literal *
      tokens.push({ kind: "literal", char: wildcard });
      i++;
    } else {
      tokens.push({ kind: "literal", char });
    }
  }

  return tokens;
}

// matches reports whether `input` matches `tokens`. It backtracks only to the
// most recently seen wildcard, and moves that wildcard forward one character at
// a time, so the work stays bounded by the pattern length times the input length.
function matches(tokens: Array<PatternToken>, input: string): boolean {
  let tokenIndex = 0;
  let inputIndex = 0;
  let wildcardTokenIndex = -1;
  let wildcardInputIndex = 0;

  while (inputIndex < input.length) {
    const token = tokens[tokenIndex];
    if (token?.kind === "literal" && token.char === input[inputIndex]) {
      tokenIndex++;
      inputIndex++;
    } else if (token?.kind === "wildcard") {
      wildcardTokenIndex = tokenIndex;
      wildcardInputIndex = inputIndex;
      tokenIndex++;
    } else if (wildcardTokenIndex !== -1) {
      // Let the last wildcard consume one more character and retry from the
      // token after it.
      wildcardInputIndex++;
      inputIndex = wildcardInputIndex;
      tokenIndex = wildcardTokenIndex + 1;
    } else {
      return false;
    }
  }

  // Any remaining tokens must all be wildcards, which match the empty rest.
  while (tokens[tokenIndex]?.kind === "wildcard") {
    tokenIndex++;
  }

  return tokenIndex === tokens.length;
}

export function wildcardMatcher(pattern: string): Testable {
  const tokens = parsePattern(pattern);

  return {
    source: pattern,
    test: (input: string) => matches(tokens, input)
  };
}

function anyOfMatcher(patterns: Array<string>): Testable {
  if (patterns.length === 0) {
    return NO_PATTERNS;
  }

  const matchers = patterns.map(wildcardMatcher);
  return {
    source: patterns.join("|"),
    test: (input: string) => matchers.some((matcher) => matcher.test(input))
  };
}

export interface WildcardTests {
  inclusions: Testable;
  exclusions: Testable;
}

// wildcardTests returns a WildcardSet after processing wildcards against it.
export function wildcardTests(
  wildcardPatterns: Array<EnvWildcard>
): WildcardTests {
  const includePatterns: Array<string> = [];
  const excludePatterns: Array<string> = [];

  for (const wildcardPattern of wildcardPatterns) {
    const isExclude = wildcardPattern.startsWith("!");
    const isLiteralLeadingExclamation = wildcardPattern.startsWith("\\!");

    if (isExclude) {
      excludePatterns.push(wildcardPattern.slice(1));
    } else if (isLiteralLeadingExclamation) {
      includePatterns.push(wildcardPattern.slice(1));
    } else {
      includePatterns.push(wildcardPattern);
    }
  }

  return {
    inclusions: anyOfMatcher(includePatterns),
    exclusions: anyOfMatcher(excludePatterns)
  };
}
