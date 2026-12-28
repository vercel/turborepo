//! A step-bounded backtracking matcher for the JS regex constructs the
//! `regex` crate leaves out: lookaround, backreferences and inline flags.
//!
//! [`Backtrack`] compiles a JS regex source and flags into a flat program and
//! runs it on an explicit backtrack stack under an instruction budget, so a
//! pathological pattern gives up instead of hanging or overflowing the stack.
//! Everything without lookaround or backreferences stays on the `regex` crate
//! ([`crate::pattern::JsRegex`]).

/// Instructions one match attempt may run before it gives up.
const BUDGET: u32 = 200_000;

/// Longest program the compiler emits, guarding quantifier expansion.
const MAX_PROG: usize = 4096;

/// A compiled JS regex that needs backtracking.
#[derive(Clone, Debug)]
pub(crate) struct Backtrack {
    prog: Vec<Inst>,
    /// Capturing groups, excluding the whole match.
    groups: u32,
    /// Capture slots (2 per group, index 0 the whole match) plus one per loop.
    slots: usize,
}

/// What one instruction asks the interpreter to do next.
enum Step {
    Next(usize, usize),
    Accept(usize),
    Fail,
}

#[derive(Clone, Debug)]
enum Inst {
    /// A literal character and whether the `i` flag folds case.
    Lit(char, bool),
    Class(Class),
    /// `.` and whether the `s` flag lets it match a line terminator.
    Any(bool),
    /// Try the first target, then the second.
    Split(u32, u32),
    Jmp(u32),
    /// Record the current position in a slot.
    Save(u32),
    Assert(Assert),
    /// A lookaround: its body runs from `at` to the matching [`Inst::LookEnd`],
    /// after which execution resumes at `after`.
    Look {
        at: u32,
        after: u32,
        neg: bool,
        behind: bool,
    },
    LookEnd,
    Backref(u32, bool),
    Match,
    /// A quantifier loop: record `pos` in `slot`, then enter `body` with
    /// `exit` kept as the way out.
    Loop {
        body: u32,
        exit: u32,
        slot: u32,
        lazy: bool,
    },
    /// End of a loop body: back to `head`, or out through `exit` when the
    /// body matched nothing.
    LoopBack {
        head: u32,
        exit: u32,
        slot: u32,
    },
}

#[derive(Clone, Copy, Debug)]
enum Assert {
    Start(bool),
    End(bool),
    /// `\b`, or `\B` when the flag is set.
    Word(bool),
}

#[derive(Clone, Debug)]
struct Class {
    neg: bool,
    ci: bool,
    ranges: Vec<(char, char)>,
}

impl Class {
    fn matches(&self, c: char) -> bool {
        let hit = self.contains(c)
            || (self.ci
                && (c.to_lowercase().any(|l| self.contains(l))
                    || c.to_uppercase().any(|u| self.contains(u))));
        hit != self.neg
    }

    fn contains(&self, c: char) -> bool {
        self.ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi)
    }
}

impl Assert {
    fn holds(&self, s: &str, pos: usize) -> bool {
        match self {
            Assert::Start(m) => pos == 0 || (*m && s.as_bytes()[pos - 1] == b'\n'),
            Assert::End(m) => pos == s.len() || (*m && s.as_bytes()[pos] == b'\n'),
            Assert::Word(neg) => {
                let before = s[..pos].chars().next_back().is_some_and(is_word);
                let after = s[pos..].chars().next().is_some_and(is_word);
                (before != after) != *neg
            }
        }
    }
}

fn is_word(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}

fn eq_ci(a: char, b: char, ci: bool) -> bool {
    a == b
        || (ci && (a.to_lowercase().eq(b.to_lowercase()) || a.to_uppercase().eq(b.to_uppercase())))
}

fn eq_str(got: &str, want: &str, ci: bool) -> bool {
    if !ci {
        return got == want;
    }
    let mut g = got.chars();
    let mut w = want.chars();
    loop {
        match (g.next(), w.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if eq_ci(a, b, true) => {}
            _ => return false,
        }
    }
}

/// A backtrack point: where to resume, and how long the undo log was.
struct Frame {
    pc: u32,
    pos: u32,
    log: u32,
}

/// A match attempt's mutable state, shared by nested lookaround runs.
struct Ctx<'a> {
    s: &'a str,
    slots: Vec<Option<usize>>,
    log: Vec<(u32, Option<usize>)>,
    stack: Vec<Frame>,
    steps: u32,
}

impl Ctx<'_> {
    /// Undoes slot writes made since the log was `len` long.
    fn undo(&mut self, len: usize) {
        while self.log.len() > len {
            if let Some((slot, prev)) = self.log.pop()
                && let Some(cell) = self.slots.get_mut(slot as usize)
            {
                *cell = prev;
            }
        }
    }

    /// Writes a loop guard slot: a hint about the last position the loop head
    /// ran at, so backtracking does not undo it.
    fn touch(&mut self, slot: usize, value: usize) {
        if let Some(cell) = self.slots.get_mut(slot) {
            *cell = Some(value);
        }
    }

    fn set(&mut self, slot: u32, value: Option<usize>) {
        if let Some(cell) = self.slots.get_mut(slot as usize) {
            self.log.push((slot, *cell));
            *cell = value;
        }
    }
}

impl Backtrack {
    /// Compiles `source` (JS syntax) with `flags` (`i`, `s`, `m`).
    pub(crate) fn new(source: &str, flags: &str) -> Result<Self, ()> {
        let mut p = Parser {
            src: source.chars().collect(),
            at: 0,
            flags: Flags {
                i: flags.contains('i'),
                s: flags.contains('s'),
                m: flags.contains('m'),
            },
            groups: 0,
            loops: 0,
            names: Vec::new(),
        };
        let mut body = p.alt()?;
        if p.at != p.src.len() {
            return Err(());
        }
        let mut prog = vec![Inst::Save(0)];
        shift(&mut body, 1);
        prog.extend(body);
        prog.push(Inst::Save(1));
        prog.push(Inst::Match);
        let capture_slots = 2 * (p.groups + 1);
        for inst in &mut prog {
            match inst {
                Inst::Loop { slot, .. } | Inst::LoopBack { slot, .. } => *slot += capture_slots,
                _ => {}
            }
        }
        Ok(Self {
            prog,
            groups: p.groups,
            slots: capture_slots as usize + p.loops as usize,
        })
    }

    /// The leftmost match at or after byte `from`: its byte range and groups,
    /// index 0 being the whole match.
    pub(crate) fn find(&self, s: &str, from: usize) -> Option<(usize, usize, Vec<Option<String>>)> {
        if from > s.len() {
            return None;
        }
        let mut pos = from;
        while pos < s.len() && !s.is_char_boundary(pos) {
            pos += 1;
        }
        let mut ctx = Ctx {
            s,
            slots: Vec::new(),
            log: Vec::new(),
            stack: Vec::new(),
            steps: BUDGET,
        };
        loop {
            ctx.slots.clear();
            ctx.slots.resize(self.slots, None);
            ctx.log.clear();
            ctx.stack.clear();
            ctx.steps = BUDGET;
            if let Some(end) = self.run(0, pos, &mut ctx, None) {
                let groups = (0..=self.groups)
                    .map(|g| {
                        match (
                            ctx.slots.get(2 * g as usize),
                            ctx.slots.get(2 * g as usize + 1),
                        ) {
                            (Some(Some(a)), Some(Some(b))) if a <= b && *b <= s.len() => {
                                Some(s[*a..*b].to_string())
                            }
                            _ => None,
                        }
                    })
                    .collect();
                let start = ctx.slots.first().copied().flatten().unwrap_or(pos);
                return Some((start, end, groups));
            }
            let c = s.get(pos..)?.chars().next()?;
            pos += c.len_utf8();
        }
    }

    /// Runs the program from `pc` at `pos`. `end` anchors every accepting
    /// instruction to one position, which is how a lookbehind's body is held
    /// to end where the lookbehind starts.
    fn run(&self, pc: usize, pos: usize, ctx: &mut Ctx, end: Option<usize>) -> Option<usize> {
        let mut pc = pc;
        let mut pos = pos;
        let stack_mark = ctx.stack.len();
        let log_mark = ctx.log.len();
        loop {
            if ctx.steps == 0 {
                break;
            }
            ctx.steps -= 1;
            let step = match &self.prog[pc] {
                Inst::Lit(c, ci) => match ctx.s[pos..].chars().next() {
                    Some(ch) if eq_ci(*c, ch, *ci) => Step::Next(pc + 1, pos + ch.len_utf8()),
                    Some(_) => Step::Fail,
                    None => Step::Fail,
                },
                Inst::Any(dotall) => match ctx.s[pos..].chars().next() {
                    Some(ch) if *dotall || !matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') => {
                        Step::Next(pc + 1, pos + ch.len_utf8())
                    }
                    _ => Step::Fail,
                },
                Inst::Class(cl) => match ctx.s[pos..].chars().next() {
                    Some(ch) if cl.matches(ch) => Step::Next(pc + 1, pos + ch.len_utf8()),
                    _ => Step::Fail,
                },
                Inst::Split(a, b) => {
                    ctx.stack.push(Frame {
                        pc: *b,
                        pos: pos as u32,
                        log: ctx.log.len() as u32,
                    });
                    Step::Next(*a as usize, pos)
                }
                Inst::Jmp(t) => Step::Next(*t as usize, pos),
                Inst::Save(slot) => {
                    let slot = *slot;
                    ctx.set(slot, Some(pos));
                    Step::Next(pc + 1, pos)
                }
                Inst::Assert(a) => {
                    if a.holds(ctx.s, pos) {
                        Step::Next(pc + 1, pos)
                    } else {
                        Step::Fail
                    }
                }
                Inst::Look {
                    at,
                    after,
                    neg,
                    behind,
                } => {
                    let at = *at as usize;
                    let hit = if *behind {
                        let mut hit = false;
                        for start in 0..=pos {
                            if ctx.s.is_char_boundary(start)
                                && self.run(at, start, ctx, Some(pos)).is_some()
                            {
                                hit = true;
                                break;
                            }
                        }
                        hit
                    } else {
                        self.run(at, pos, ctx, None).is_some()
                    };
                    if hit == *neg {
                        Step::Fail
                    } else {
                        Step::Next(*after as usize, pos)
                    }
                }
                Inst::LookEnd | Inst::Match => match end {
                    Some(e) if e != pos => Step::Fail,
                    _ => Step::Accept(pos),
                },
                Inst::Backref(g, ci) => {
                    let g = *g as usize;
                    match (
                        ctx.slots.get(2 * g).copied().flatten(),
                        ctx.slots.get(2 * g + 1).copied().flatten(),
                    ) {
                        (Some(a), Some(b)) => {
                            let want = ctx.s.get(a..b).unwrap_or("");
                            match pos.checked_add(want.len()).and_then(|e| ctx.s.get(pos..e)) {
                                Some(got) if eq_str(got, want, *ci) => {
                                    Step::Next(pc + 1, pos + want.len())
                                }
                                _ => Step::Fail,
                            }
                        }
                        // JS: a backreference to a group that did not take part
                        // matches the empty string.
                        _ => Step::Next(pc + 1, pos),
                    }
                }
                Inst::Loop {
                    body,
                    exit,
                    slot,
                    lazy,
                } => {
                    ctx.touch(*slot as usize, pos);
                    let (first, second) = if *lazy {
                        (*exit as usize, *body as usize)
                    } else {
                        (*body as usize, *exit as usize)
                    };
                    ctx.stack.push(Frame {
                        pc: second as u32,
                        pos: pos as u32,
                        log: ctx.log.len() as u32,
                    });
                    Step::Next(first, pos)
                }
                Inst::LoopBack { head, exit, slot } => {
                    if ctx.slots.get(*slot as usize).copied().flatten() == Some(pos) {
                        Step::Next(*exit as usize, pos)
                    } else {
                        Step::Next(*head as usize, pos)
                    }
                }
            };
            match step {
                Step::Next(npc, npos) => {
                    pc = npc;
                    pos = npos;
                }
                Step::Accept(p) => {
                    ctx.stack.truncate(stack_mark);
                    return Some(p);
                }
                Step::Fail => {
                    if !backtrack(ctx, &mut pc, &mut pos, stack_mark) {
                        break;
                    }
                }
            }
        }
        ctx.undo(log_mark);
        ctx.stack.truncate(stack_mark);
        None
    }
}

/// Pops a backtrack point and restores the state it recorded.
fn backtrack(ctx: &mut Ctx, pc: &mut usize, pos: &mut usize, mark: usize) -> bool {
    if ctx.stack.len() <= mark {
        return false;
    }
    if let Some(f) = ctx.stack.pop() {
        ctx.undo(f.log as usize);
        *pc = f.pc as usize;
        *pos = f.pos as usize;
        return true;
    }
    false
}

#[derive(Clone, Copy)]
struct Flags {
    i: bool,
    s: bool,
    m: bool,
}

type PResult<T> = Result<T, ()>;

struct Parser {
    src: Vec<char>,
    at: usize,
    flags: Flags,
    groups: u32,
    loops: u32,
    names: Vec<(String, u32)>,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.src.get(self.at).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        Some(c)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    /// An alternation: `a|b|c`.
    fn alt(&mut self) -> PResult<Vec<Inst>> {
        let mut branches = vec![self.seq()?];
        while self.eat('|') {
            branches.push(self.seq()?);
        }
        Ok(combine(branches))
    }

    /// A sequence of terms up to `|` or `)`.
    fn seq(&mut self) -> PResult<Vec<Inst>> {
        let mut out: Vec<Inst> = Vec::new();
        loop {
            match self.peek() {
                None | Some('|') | Some(')') => return Ok(out),
                _ => {
                    let mut t = self.term()?;
                    if out.len() + t.len() > MAX_PROG {
                        return Err(());
                    }
                    shift(&mut t, out.len() as u32);
                    out.extend(t);
                }
            }
        }
    }

    /// An atom and its quantifier.
    fn term(&mut self) -> PResult<Vec<Inst>> {
        let atom = self.atom()?;
        let Some((min, max, lazy)) = self.quantifier() else {
            return Ok(atom);
        };
        self.repeat(&atom, min, max, lazy)
    }

    fn quantifier(&mut self) -> Option<(u32, Option<u32>, bool)> {
        let (min, max) = match self.peek()? {
            '*' => {
                self.at += 1;
                (0, None)
            }
            '+' => {
                self.at += 1;
                (1, None)
            }
            '?' => {
                self.at += 1;
                (0, Some(1))
            }
            '{' => {
                let save = self.at;
                match self.braces() {
                    Some(q) => q,
                    None => {
                        self.at = save;
                        return None;
                    }
                }
            }
            _ => return None,
        };
        let lazy = self.eat('?');
        Some((min, max, lazy))
    }

    fn braces(&mut self) -> Option<(u32, Option<u32>)> {
        self.at += 1;
        let min = self.number()?;
        let max = if self.eat(',') {
            if self.peek() == Some('}') {
                None
            } else {
                Some(self.number()?)
            }
        } else {
            Some(min)
        };
        if !self.eat('}') || max.is_some_and(|m| m < min) {
            return None;
        }
        Some((min, max))
    }

    fn number(&mut self) -> Option<u32> {
        let start = self.at;
        let mut n: u32 = 0;
        while let Some(c) = self.peek() {
            let Some(d) = c.to_digit(10) else { break };
            n = n.checked_mul(10)?.checked_add(d)?;
            self.at += 1;
        }
        if self.at == start { None } else { Some(n) }
    }

    /// `min` copies of `atom`, then a loop or the remaining optional copies.
    fn repeat(
        &mut self,
        atom: &[Inst],
        min: u32,
        max: Option<u32>,
        lazy: bool,
    ) -> PResult<Vec<Inst>> {
        if min > 64 || max.is_some_and(|m| m > MAX_PROG as u32) {
            return Err(());
        }
        let mut out: Vec<Inst> = Vec::new();
        for _ in 0..min {
            self.push_copy(&mut out, atom)?;
        }
        match max {
            None => {
                let head = out.len();
                let mut a = atom.to_vec();
                shift(&mut a, (head + 1) as u32);
                let exit = (head + 1 + a.len() + 1) as u32;
                if exit as usize > MAX_PROG {
                    return Err(());
                }
                let slot = self.loops;
                self.loops += 1;
                out.push(Inst::Loop {
                    body: (head + 1) as u32,
                    exit,
                    slot,
                    lazy,
                });
                out.extend(a);
                out.push(Inst::LoopBack {
                    head: head as u32,
                    exit,
                    slot,
                });
            }
            Some(m) => {
                for _ in min..m {
                    let s = out.len();
                    let mut a = atom.to_vec();
                    shift(&mut a, (s + 1) as u32);
                    let after = (s + 1 + a.len()) as u32;
                    if after as usize > MAX_PROG {
                        return Err(());
                    }
                    out.push(if lazy {
                        Inst::Split(after, (s + 1) as u32)
                    } else {
                        Inst::Split((s + 1) as u32, after)
                    });
                    out.extend(a);
                }
            }
        }
        Ok(out)
    }

    fn push_copy(&self, out: &mut Vec<Inst>, atom: &[Inst]) -> PResult<()> {
        if out.len() + atom.len() > MAX_PROG {
            return Err(());
        }
        let mut a = atom.to_vec();
        shift(&mut a, out.len() as u32);
        out.extend(a);
        Ok(())
    }

    /// One atom, quantifier aside.
    fn atom(&mut self) -> PResult<Vec<Inst>> {
        let c = self.next().ok_or(())?;
        Ok(match c {
            '(' => return self.group(),
            '[' => vec![Inst::Class(self.class()?)],
            '.' => vec![Inst::Any(self.flags.s)],
            '^' => vec![Inst::Assert(Assert::Start(self.flags.m))],
            '$' => vec![Inst::Assert(Assert::End(self.flags.m))],
            '\\' => return self.escape(),
            '*' | '+' | '?' => return Err(()),
            c => vec![Inst::Lit(c, self.flags.i)],
        })
    }

    /// A group: capturing, non-capturing, lookaround, named or inline flags.
    fn group(&mut self) -> PResult<Vec<Inst>> {
        let outer = self.flags;
        let out = if self.eat('?') {
            match self.next().ok_or(())? {
                ':' => self.body()?,
                '=' => self.look(false, false)?,
                '!' => self.look(false, true)?,
                '<' => match self.next().ok_or(())? {
                    '=' => self.look(true, false)?,
                    '!' => self.look(true, true)?,
                    _ => {
                        self.at -= 1;
                        let name = self.name()?;
                        self.capture(Some(name))?
                    }
                },
                _ => {
                    self.at -= 1;
                    self.inline_flags()?
                }
            }
        } else {
            self.capture(None)?
        };
        self.flags = outer;
        Ok(out)
    }

    /// A group body, through its closing `)`.
    fn body(&mut self) -> PResult<Vec<Inst>> {
        let b = self.alt()?;
        if !self.eat(')') {
            return Err(());
        }
        Ok(b)
    }

    fn capture(&mut self, name: Option<String>) -> PResult<Vec<Inst>> {
        self.groups += 1;
        let g = self.groups;
        if let Some(n) = name {
            self.names.push((n, g));
        }
        let mut body = self.body()?;
        let mut out = vec![Inst::Save(2 * g)];
        shift(&mut body, 1);
        out.extend(body);
        out.push(Inst::Save(2 * g + 1));
        Ok(out)
    }

    /// A lookaround body behind its [`Inst::Look`].
    fn look(&mut self, behind: bool, neg: bool) -> PResult<Vec<Inst>> {
        let mut body = self.body()?;
        shift(&mut body, 1);
        let mut out = vec![Inst::Look {
            at: 1,
            after: (body.len() + 2) as u32,
            neg,
            behind,
        }];
        out.extend(body);
        out.push(Inst::LookEnd);
        Ok(out)
    }

    fn name(&mut self) -> PResult<String> {
        let start = self.at;
        while let Some(c) = self.peek() {
            if c == '>' {
                break;
            }
            self.at += 1;
        }
        if !self.eat('>') || self.at - 1 == start {
            return Err(());
        }
        Ok(self.src[start..self.at - 1].iter().collect())
    }

    /// `(?ims-ims)` or `(?ims-ims:...)`.
    fn inline_flags(&mut self) -> PResult<Vec<Inst>> {
        let mut on = true;
        loop {
            match self.next().ok_or(())? {
                'i' => self.flags.i = on,
                's' => self.flags.s = on,
                'm' => self.flags.m = on,
                '-' => on = false,
                ':' => return self.body(),
                ')' => return Ok(Vec::new()),
                _ => return Err(()),
            }
        }
    }

    /// An escape outside a class.
    fn escape(&mut self) -> PResult<Vec<Inst>> {
        let c = self.next().ok_or(())?;
        Ok(match c {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => vec![Inst::Class(Class {
                neg: c.is_uppercase(),
                ci: self.flags.i,
                ranges: perl(c.to_ascii_lowercase()).to_vec(),
            })],
            'b' | 'B' => vec![Inst::Assert(Assert::Word(c == 'B'))],
            '1'..='9' => {
                self.at -= 1;
                let n = self.number().ok_or(())?;
                if n > self.groups {
                    return Err(());
                }
                vec![Inst::Backref(n, self.flags.i)]
            }
            'k' => {
                if !self.eat('<') {
                    return Err(());
                }
                let name = self.name()?;
                let g = self
                    .names
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, g)| *g)
                    .ok_or(())?;
                vec![Inst::Backref(g, self.flags.i)]
            }
            'p' | 'P' => return Err(()),
            other => vec![Inst::Lit(self.escaped(other)?, self.flags.i)],
        })
    }

    /// A character escape that names one character.
    fn escaped(&mut self, e: char) -> PResult<char> {
        Ok(match e {
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'f' => '\u{c}',
            'v' => '\u{b}',
            'b' => '\u{8}',
            '0' => '\0',
            'x' => self.hex(2)?,
            'u' => self.unicode()?,
            'c' => {
                let ch = self.next().ok_or(())?;
                char::from_u32((ch as u32) % 32).ok_or(())?
            }
            other => other,
        })
    }

    fn hex(&mut self, n: usize) -> PResult<char> {
        let mut v: u32 = 0;
        for _ in 0..n {
            let c = self.next().ok_or(())?;
            v = v
                .checked_mul(16)
                .and_then(|x| x.checked_add(c.to_digit(16)?))
                .ok_or(())?;
        }
        char::from_u32(v).ok_or(())
    }

    fn unicode(&mut self) -> PResult<char> {
        if !self.eat('{') {
            return self.hex(4);
        }
        let mut v: u32 = 0;
        loop {
            let c = self.next().ok_or(())?;
            if c == '}' {
                break;
            }
            v = v
                .checked_mul(16)
                .and_then(|x| x.checked_add(c.to_digit(16)?))
                .ok_or(())?;
        }
        char::from_u32(v).ok_or(())
    }

    /// A `[...]` class.
    fn class(&mut self) -> PResult<Class> {
        let neg = self.eat('^');
        let ci = self.flags.i;
        let mut ranges: Vec<(char, char)> = Vec::new();
        // `[]` matches nothing and `[^]` anything: both close right away.
        if self.eat(']') {
            return Ok(Class { neg, ci, ranges });
        }
        loop {
            let c = self.next().ok_or(())?;
            if c == ']' {
                break;
            }
            let lo = match c {
                '\\' => {
                    let e = self.next().ok_or(())?;
                    match e {
                        'd' | 'D' | 'w' | 'W' | 's' | 'S' => {
                            let r = perl(e.to_ascii_lowercase());
                            if e.is_uppercase() {
                                ranges.extend(complement(r, '\u{0}', char::MAX));
                            } else {
                                ranges.extend_from_slice(r);
                            }
                            continue;
                        }
                        other => self.escaped(other)?,
                    }
                }
                c => c,
            };
            if self.peek() == Some('-') && self.src.get(self.at + 1) != Some(&']') {
                self.at += 1;
                let mut hi = self.next().ok_or(())?;
                if hi == '\\' {
                    let e = self.next().ok_or(())?;
                    hi = self.escaped(e)?;
                }
                if hi < lo {
                    return Err(());
                }
                ranges.push((lo, hi));
            } else {
                ranges.push((lo, lo));
            }
        }
        Ok(Class { neg, ci, ranges })
    }
}

/// `\d`, `\w` or `\s` as ranges.
fn perl(c: char) -> &'static [(char, char)] {
    match c {
        'd' => &[('0', '9')],
        'w' => &[('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')],
        _ => &[
            ('\t', '\r'),
            (' ', ' '),
            ('\u{a0}', '\u{a0}'),
            ('\u{1680}', '\u{1680}'),
            ('\u{2000}', '\u{200a}'),
            ('\u{2028}', '\u{2029}'),
            ('\u{202f}', '\u{202f}'),
            ('\u{205f}', '\u{205f}'),
            ('\u{3000}', '\u{3000}'),
            ('\u{feff}', '\u{feff}'),
        ],
    }
}

/// The ranges of `lo..=hi` that `ranges` leave out.
fn complement(ranges: &[(char, char)], lo: char, hi: char) -> Vec<(char, char)> {
    let mut out: Vec<(char, char)> = Vec::new();
    let mut at = u32::from(lo);
    let top = u32::from(hi);
    for &(a, b) in ranges {
        let (a, b) = (u32::from(a), u32::from(b));
        if a > at
            && let (Some(s), Some(e)) = (char::from_u32(at), char::from_u32(a - 1))
        {
            out.push((s, e));
        }
        at = at.max(b.saturating_add(1));
    }
    if at <= top
        && let (Some(s), Some(e)) = (char::from_u32(at), char::from_u32(top))
    {
        out.push((s, e));
    }
    out
}

/// Offsets a program so it can be placed at `base`.
fn shift(prog: &mut [Inst], base: u32) {
    for inst in prog {
        match inst {
            Inst::Split(a, b) => {
                *a += base;
                *b += base;
            }
            Inst::Jmp(t) => *t += base,
            Inst::Look { at, after, .. } => {
                *at += base;
                *after += base;
            }
            Inst::Loop { body, exit, .. } => {
                *body += base;
                *exit += base;
            }
            Inst::LoopBack { head, exit, .. } => {
                *head += base;
                *exit += base;
            }
            _ => {}
        }
    }
}

/// Lays out alternatives: every branch but the last jumps past the rest.
fn combine(branches: Vec<Vec<Inst>>) -> Vec<Inst> {
    let n = branches.len();
    if n == 1 {
        return branches.into_iter().next().unwrap_or_default();
    }
    let mut out: Vec<Inst> = Vec::new();
    let mut jmps: Vec<u32> = Vec::new();
    for (i, mut b) in branches.into_iter().enumerate() {
        if i + 1 == n {
            shift(&mut b, out.len() as u32);
            out.extend(b);
        } else {
            let s = out.len();
            shift(&mut b, (s + 1) as u32);
            let after = (s + 1 + b.len() + 1) as u32;
            out.push(Inst::Split((s + 1) as u32, after));
            out.extend(b);
            jmps.push(out.len() as u32);
            out.push(Inst::Jmp(0));
        }
    }
    let end = out.len() as u32;
    for j in jmps {
        if let Some(Inst::Jmp(t)) = out.get_mut(j as usize) {
            *t = end;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(re: &str, flags: &str, s: &str) -> bool {
        Backtrack::new(re, flags).is_ok_and(|b| b.find(s, 0).is_some())
    }

    fn cap(re: &str, flags: &str, s: &str, g: usize) -> Option<String> {
        Backtrack::new(re, flags)
            .ok()
            .and_then(|b| b.find(s, 0))
            .and_then(|(_, _, groups)| groups.get(g).cloned().flatten())
    }

    #[test]
    fn lookaround() {
        assert!(m(
            r"^(?!.*node_modules/(jose/)).*node_modules/",
            "",
            "a/node_modules/x"
        ));
        assert!(!m(
            r"^(?!.*node_modules/(jose/)).*node_modules/",
            "",
            "a/node_modules/jose/x"
        ));
        assert_eq!(
            cap(
                r"^#/(?!(?:app/routes\.mjs|lib/valid\.mjs)$)(.*)$",
                "",
                "#/lib/util",
                1
            ),
            Some("lib/util".to_string())
        );
        assert!(!m(
            r"^#/(?!(?:app/routes\.mjs|lib/valid\.mjs)$)(.*)$",
            "",
            "#/app/routes.mjs"
        ));
        assert!(m(
            r"^#/(?!(?:app/routes\.mjs|lib/valid\.mjs)$)(.*)$",
            "",
            "#/app/routes.mjs.map"
        ));
        assert!(m(r"(?<=\.)test\.ts$", "", "a.test.ts"));
        assert!(!m(r"(?<=\.)test\.ts$", "", "atest.ts"));
        assert!(m(r"(?<!\.)test", "", "atest"));
        assert!(!m(r"(?<!\.)test", "", "a.test"));
    }

    #[test]
    fn backreferences_and_groups() {
        assert_eq!(
            cap(r"(?<name>a)\k<name>", "", "aa", 1),
            Some("a".to_string())
        );
        assert!(!m(r"(?<name>a)\k<name>", "", "ab"));
        assert!(m(r"(a|b)\1", "", "abb"));
        assert!(!m(r"(a|b)\1", "", "abc"));
        assert!(m(r"(?i)(a)\1", "i", "aA"));
    }

    #[test]
    fn classes_quantifiers_flags() {
        assert!(m(r"[\d]{2,}x", "", "123x"));
        assert!(!m(r"[\d]{4}x", "", "123x"));
        assert!(m(r"[^\w]+", "", " a "));
        assert!(m(r"a{2}", "", "xaa"));
        assert!(!m(r"a{2}", "", "xaxa"));
        assert!(m(r"(?:ab)+?c", "", "ababc"));
        assert!(m(r"a.c", "s", "a\nc"));
        assert!(!m(r"a.c", "", "a\nc"));
        assert!(m(r"^b$", "m", "a\nb\nc"));
        assert!(!m(r"^b$", "", "a\nb\nc"));
        assert!(m(r"a\+b", "", "a+b"));
        assert!(m(r"\s\S", "", " x"));
        assert!(m(r"(?:a*)*b", "", "aaab"));
        assert!(Backtrack::new(r"(unclosed", "").is_err());
        assert!(m(r"a{1,MAX", "", "a{1,MAX"));
    }

    #[test]
    fn leftmost_and_from() {
        let Some(b) = Backtrack::new(r"a+", "").ok() else {
            return;
        };
        assert_eq!(b.find("baaab", 0).map(|(s, e, _)| (s, e)), Some((1, 4)));
        assert_eq!(b.find("baaab", 3).map(|(s, e, _)| (s, e)), Some((3, 4)));
    }
}
