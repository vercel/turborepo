//! Matching bracket pairs over a token stream.
//!
//! The walk is the same for every language; each language crate keeps its
//! bracket token pairs as a table ([`Brackets`]). The recovery policy says
//! what a closer that does not pair with the innermost opener does
//! ([`Recovery`]).

/// How a walk recovers from a closer that does not pair with the innermost
/// opener.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Recovery {
    /// Ignore the mismatched closer and leave both unmatched (Go).
    #[default]
    Ignore,
    /// Any closer closes the innermost opener, whatever its kind (Rust and
    /// JavaScript depth scanners).
    Depth,
    /// Abandon the walk and return `None` (JavaScript exports).
    Fail,
}

/// The matching partner of every token: `None` when unmatched.
pub type Matches = Vec<Option<usize>>;

/// The matching partners and the innermost unmatched opener of every token.
pub type Nest = (Matches, Matches);

/// A language's bracket rules: the token pairs that open and close a group.
#[derive(Clone, Copy)]
pub struct Brackets<K: 'static> {
    pairs: &'static [(K, K)],
    /// `(continuation token, opener kind)`: a token that continues the group
    /// of that opener without the group being closed (a JavaScript template
    /// literal's middle).
    continues: &'static [(K, K)],
    recovery: Recovery,
}

impl<K: Copy + 'static> Brackets<K> {
    /// Rules with `(open, close)` token pairs and [`Recovery::Ignore`].
    pub const fn new(pairs: &'static [(K, K)]) -> Self {
        Brackets {
            pairs,
            continues: &[],
            recovery: Recovery::Ignore,
        }
    }

    /// A continuation token and the opener kind of the group it continues.
    pub const fn continues(mut self, continues: &'static [(K, K)]) -> Self {
        self.continues = continues;
        self
    }

    /// How a mismatched closer is handled.
    pub const fn recovery(mut self, recovery: Recovery) -> Self {
        self.recovery = recovery;
        self
    }
}

impl<K: Copy + PartialEq + 'static> Brackets<K> {
    /// Whether `k` opens a pair.
    pub fn is_open(&self, k: K) -> bool {
        self.pairs.iter().any(|&(open, _)| open == k)
    }

    /// Whether `k` closes a pair.
    pub fn is_close(&self, k: K) -> bool {
        self.pairs.iter().any(|&(_, close)| close == k)
    }

    fn open_pair(&self, k: K) -> Option<usize> {
        self.pairs.iter().position(|&(open, _)| open == k)
    }

    fn close_pair(&self, k: K) -> Option<usize> {
        self.pairs.iter().position(|&(_, close)| close == k)
    }

    fn continuation(&self, k: K) -> Option<K> {
        self.continues
            .iter()
            .find_map(|&(token, open)| (token == k).then_some(open))
    }

    /// Partners for each token index and, when `want_open`, the innermost
    /// unmatched opener enclosing each token. `None` only under
    /// [`Recovery::Fail`].
    fn walk<F: Fn(usize) -> K>(&self, len: usize, kind: F, want_open: bool) -> Option<Nest> {
        let mut mates = vec![None; len];
        let mut open_of = if want_open {
            vec![None; len]
        } else {
            Vec::new()
        };
        let mut stack: Vec<(usize, Option<usize>)> = Vec::new();
        for i in 0..len {
            let k = kind(i);
            if let Some(open_kind) = self.continuation(k) {
                if self.recovery == Recovery::Fail {
                    let Some(&(_, Some(p))) = stack.last() else {
                        return None;
                    };
                    if self.pairs[p].0 != open_kind {
                        return None;
                    }
                }
                if want_open {
                    open_of[i] = stack.last().map(|&(o, _)| o);
                }
                continue;
            }
            if let Some(p) = self.open_pair(k) {
                if want_open {
                    open_of[i] = stack.last().map(|&(o, _)| o);
                }
                stack.push((i, Some(p)));
                continue;
            }
            if let Some(p) = self.close_pair(k) {
                match self.recovery {
                    Recovery::Ignore => {
                        if let Some(&(o, Some(op))) = stack.last()
                            && op == p
                        {
                            stack.pop();
                            mates[o] = Some(i);
                            mates[i] = Some(o);
                        }
                    }
                    Recovery::Depth => {
                        if let Some((o, _)) = stack.pop() {
                            mates[o] = Some(i);
                            mates[i] = Some(o);
                        }
                    }
                    Recovery::Fail => {
                        let (o, op) = stack.pop()?;
                        if op != Some(p) {
                            return None;
                        }
                        mates[o] = Some(i);
                        mates[i] = Some(o);
                    }
                }
            }
            if want_open {
                open_of[i] = stack.last().map(|&(o, _)| o);
            }
        }
        if self.recovery == Recovery::Fail && !stack.is_empty() {
            return None;
        }
        Some((mates, open_of))
    }

    /// The matching partner of each token, if matched. `None` when the walk
    /// fails under [`Recovery::Fail`].
    pub fn mates<F: Fn(usize) -> K>(&self, len: usize, kind: F) -> Option<Matches> {
        self.walk(len, kind, false).map(|(m, _)| m)
    }

    /// The matching partners and the innermost unmatched opener enclosing every
    /// token. `None` when the walk fails under [`Recovery::Fail`].
    pub fn nest<F: Fn(usize) -> K>(&self, len: usize, kind: F) -> Option<Nest> {
        self.walk(len, kind, true)
    }

    /// The index of the token closing the bracket opened at `open`, scanning
    /// `open..limit` (exclusive). `None` when unclosed within `limit`.
    pub fn close_from<F: Fn(usize) -> K>(
        &self,
        open: usize,
        limit: usize,
        kind: F,
    ) -> Option<usize> {
        let mut stack: Vec<Option<usize>> = Vec::new();
        for j in open..limit {
            let k = kind(j);
            if self.continuation(k).is_some() {
                continue;
            }
            if let Some(p) = self.open_pair(k) {
                stack.push(Some(p));
                continue;
            }
            if let Some(p) = self.close_pair(k) {
                match self.recovery {
                    Recovery::Ignore => {
                        if stack.last().is_some_and(|op| *op == Some(p)) {
                            stack.pop();
                            if stack.is_empty() {
                                return Some(j);
                            }
                        }
                    }
                    Recovery::Depth => {
                        stack.pop();
                        if stack.is_empty() {
                            return Some(j);
                        }
                    }
                    Recovery::Fail => {
                        let op = stack.pop()?;
                        if op != Some(p) {
                            return None;
                        }
                        if stack.is_empty() {
                            return Some(j);
                        }
                    }
                }
            }
        }
        None
    }

    /// Top-level comma-separated ranges inside the bracket at `open..close`,
    /// counting nested brackets with [`Recovery::Depth`] (Rust arguments).
    pub fn depth_elements<F: Fn(usize) -> K, C: Fn(usize) -> bool>(
        &self,
        open: usize,
        close: usize,
        kind: F,
        is_comma: C,
    ) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut depth = 0usize;
        let mut start = open + 1;
        for j in open + 1..close {
            let k = kind(j);
            if self.is_open(k) {
                depth += 1;
            } else if self.is_close(k) {
                depth = depth.saturating_sub(1);
            } else if depth == 0 && is_comma(j) {
                out.push((start, j));
                start = j + 1;
            }
        }
        if start < close {
            out.push((start, close));
        }
        out
    }
}

/// Top-level comma-separated ranges inside the bracket `open` of a token
/// stream with matching `mate` index table (`none` is an unmatched index).
pub fn elements<F: Fn(usize) -> bool, C: Fn(usize) -> bool>(
    mate: &[usize],
    none: usize,
    open: usize,
    is_open: F,
    is_comma: C,
) -> Vec<(usize, usize)> {
    let close = mate.get(open).copied().unwrap_or(none);
    let mut out = Vec::new();
    if close == none {
        return out;
    }
    let mut start = open + 1;
    let mut k = open + 1;
    while k < close {
        if is_open(k) && mate.get(k).copied().unwrap_or(none) != none {
            k = mate[k] + 1;
            continue;
        }
        if is_comma(k) {
            out.push((start, k));
            start = k + 1;
        }
        k += 1;
    }
    if start < close {
        out.push((start, close));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GO: Brackets<u8> = Brackets::new(&[(b'(', b')'), (b'[', b']'), (b'{', b'}')]);
    const DEPTH: Brackets<u8> = GO.recovery(Recovery::Depth);
    const FAIL: Brackets<u8> = GO.recovery(Recovery::Fail);
    const TEMPLATE: Brackets<u8> = Brackets::new(&[(b'[', b']')])
        .recovery(Recovery::Fail)
        .continues(&[(b'|', b'[')]);

    #[test]
    fn go_pairs_nested_brackets_and_ignores_a_mismatched_closer() {
        let src = b"([{}])";
        let mates = GO.mates(src.len(), |i| src[i]).unwrap();
        assert_eq!(mates[0], Some(5));
        assert_eq!(mates[1], Some(4));
        assert_eq!(mates[2], Some(3));

        // A mismatched closer leaves the opener unmatched and the walk running.
        let src = b"(]x)";
        let mates = GO.mates(src.len(), |i| src[i]).unwrap();
        assert_eq!(mates[0], Some(3));
        assert_eq!(mates[1], None);
        assert_eq!(mates[2], None);
    }

    #[test]
    fn depth_closes_the_innermost_opener_whatever_the_kind() {
        let src = b"(]x";
        let mates = DEPTH.mates(src.len(), |i| src[i]).unwrap();
        assert_eq!(mates[0], Some(1));
        assert_eq!(mates[1], Some(0));
    }

    #[test]
    fn fail_rejects_unbalanced_and_mismatched_input() {
        assert!(FAIL.mates(3, |i| b"([)"[i]).is_none());
        assert!(FAIL.mates(2, |i| b"(("[i]).is_none());
        assert!(FAIL.mates(2, |i| b"(]"[i]).is_none());
        assert_eq!(FAIL.mates(2, |i| b"()"[i]), Some(vec![Some(1), Some(0)]));
    }

    #[test]
    fn a_continuation_belongs_to_its_opener() {
        let src = b"[a|b|]";
        let mates = TEMPLATE.mates(src.len(), |i| src[i]).unwrap();
        assert_eq!(mates[0], Some(5));
        assert!(TEMPLATE.mates(3, |i| b"(a|"[i]).is_none());
    }

    #[test]
    fn nest_reports_the_innermost_enclosing_opener() {
        let src = b"a(b[c]d)e";
        let (mates, open) = DEPTH.nest(src.len(), |i| src[i]).unwrap();
        assert_eq!(mates[1], Some(7));
        assert_eq!(mates[3], Some(5));
        assert_eq!(open[0], None);
        assert_eq!(open[1], None);
        assert_eq!(open[2], Some(1));
        assert_eq!(open[4], Some(3));
        assert_eq!(open[6], Some(1));
        assert_eq!(open[7], None);
    }

    #[test]
    fn elements_split_commas_at_the_top_level_only() {
        let src = b"(a,f(x,y),b)";
        let mates: Vec<usize> = GO
            .mates(src.len(), |i| src[i])
            .unwrap()
            .into_iter()
            .map(|m| m.unwrap_or(usize::MAX))
            .collect();
        let ranges = elements(
            &mates,
            usize::MAX,
            0,
            |k| matches!(src[k], b'(' | b'[' | b'{'),
            |k| src[k] == b',',
        );
        assert_eq!(ranges, vec![(1, 2), (3, 9), (10, 11)]);
    }

    #[test]
    fn depth_elements_ignores_nested_commas() {
        let src = b"(a,f(x,y),b)";
        let ranges = DEPTH.depth_elements(0, src.len() - 1, |i| src[i], |i| src[i] == b',');
        assert_eq!(ranges, vec![(1, 2), (3, 9), (10, 11)]);
    }

    #[test]
    fn close_from_stops_at_the_cap() {
        let src = b"(a(b)c)";
        assert_eq!(DEPTH.close_from(0, src.len(), |i| src[i]), Some(6));
        assert_eq!(DEPTH.close_from(0, 3, |i| src[i]), None);
    }
}
