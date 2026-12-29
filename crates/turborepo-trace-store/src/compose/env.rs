use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use turborepo_trace_core::{
    Fact, LangTraits, Phase, RefFlags, RefKind,
    env::{EnvAlt, EnvBase, EnvCall, EnvFact, EnvFrom, EnvName, EnvPart, EnvValue},
    glob::{Glob, is_glob},
};
use turborepo_trace_graph::{self as q, EdgeAttr, GraphView, NodeId, Patch};

use super::{
    Graph, NONE,
    cwd::{MAX_DIR_FILES, MODULE_EXTS, Resolution, SiteRef, is_module_kind},
};
use crate::shard::kind;

const MAX_VALUES: usize = 64;
const MAX_DEPTH: u32 = 8;
const MAX_STEPS: usize = 500_000;
const MAX_RECOVERY_STEPS: usize = 500_000;
const WILD: char = '\u{0}';

/// A value declared for a variable in `turbotrace.toml` (`[[env]]`): something
/// outside the repository's code sets the variable to these repository paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvDecl {
    /// The variable.
    pub name: String,
    /// Paths or globs relative to the repository root.
    pub values: Vec<String>,
}

/// A cross-file evaluator: asked for every value of the expression at a byte
/// span of a file (an assignment whose value the file's own facts could not
/// evaluate: a parameter bound by callers in other files, the result of an
/// imported function). It answers with alternatives in the facts' own form:
/// text anchored at the repository root ([`EnvBase::Root`]) or the working
/// directory, absolute text, variables, or [`EnvAlt::Unknown`] for what it
/// cannot evaluate either. An empty answer means the expression is never a path
/// in the repository (a temporary file, `undefined`). `None`: it has no answer,
/// and the file's own facts stand. The files it read to answer are
/// reported with [`EnvAnswer::files`]: they become inputs of the variable's
/// readers.
pub type EnvOracle<'a> = dyn Fn(NodeId, [u32; 2]) -> Option<EnvAnswer> + 'a;

/// The answer of an [`EnvOracle`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvAnswer {
    /// The alternatives of the expression's value.
    pub alts: Vec<EnvAlt>,
    /// The files whose content decided the answer (suppliers of arguments,
    /// definitions of called functions), besides the file of the
    /// expression.
    pub files: Vec<NodeId>,
}

/// What [`Graph::env_patch`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvStats {
    /// Uses (references whose path comes from the environment).
    pub uses: usize,
    /// Uses whose uncertainty record was dropped.
    pub resolved: usize,
    /// Uses fed by the environment that stay open: their record says why.
    pub kept: usize,
    /// Variables the uses read.
    pub variables: usize,
    /// Assignment facts of those variables.
    pub assignments: usize,
    /// Helper functions in the graph.
    pub helpers: usize,
    /// Edges added.
    pub edges: usize,
}

struct SetSite {
    node: u32,
    candidate: bool,
    line: u32,
    value: EnvValue,
    at: Option<[u32; 2]>,
}

#[derive(Default)]
struct SetIndex<'g> {
    raw: HashMap<&'g str, Vec<(u32, &'g str)>>,
    decoded: RefCell<HashMap<String, Rc<Vec<SetSite>>>>,
}

impl SetIndex<'_> {
    fn get(&self, name: &str) -> Option<Rc<Vec<SetSite>>> {
        if let Some(v) = self.decoded.borrow().get(name) {
            return Some(v.clone());
        }
        let raw = self.raw.get(name)?;
        let sites: Vec<SetSite> = raw
            .iter()
            .filter_map(|(node, f)| match EnvFact::decode(f)? {
                EnvFact::Set {
                    line,
                    value,
                    at,
                    candidate,
                    ..
                } => Some(SetSite {
                    node: *node,
                    candidate,
                    line,
                    value,
                    at,
                }),
                _ => None,
            })
            .collect();
        let sites = Rc::new(sites);
        self.decoded
            .borrow_mut()
            .insert(name.to_owned(), sites.clone());
        Some(sites)
    }

    fn count(&self, name: &str) -> usize {
        self.raw.get(name).map_or(0, Vec::len)
    }
}

#[derive(Default)]
struct NameIndex<'w> {
    by_name: std::cell::OnceCell<HashMap<&'w str, Vec<u32>>>,
}

impl<'w> NameIndex<'w> {
    fn get(&self, walked: &[&'w str]) -> &HashMap<&'w str, Vec<u32>> {
        self.by_name.get_or_init(|| {
            let mut m: HashMap<&'w str, Vec<u32>> = HashMap::new();
            for (i, f) in walked.iter().enumerate() {
                let name = f.rsplit('/').next().unwrap_or(f);
                m.entry(name).or_default().push(i as u32);
            }
            m
        })
    }
}

fn set_name(fact: &str) -> Option<&str> {
    let rest = fact.strip_prefix("env:{\"set\":{\"name\":\"")?;
    let name = &rest[..rest.find('"')?];
    (!name.contains('\\')).then_some(name)
}

struct UseSite<'g> {
    node: u32,
    span: [u32; 2],
    line: u32,
    kind: RefKind,
    origin: u8,
    value: &'g EnvValue,
    from: &'g EnvFrom,
    shared: bool,
}

#[derive(Default)]
struct Facts<'g> {
    files: Vec<(u32, Vec<EnvFact>)>,
    sets: SetIndex<'g>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CBase {
    Str,
    Cwd,
    Dir(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Conc {
    base: CBase,
    text: String,
    bare: Option<Box<str>>,
    ext_head: bool,
}

#[derive(Clone, Copy)]
struct Cx<'a> {
    node: u32,
    calls: &'a [EnvCall],
    bind: Option<&'a Bind<'a>>,
}

struct Bind<'a> {
    call: &'a EnvCall,
    cx: Cx<'a>,
}

#[derive(Clone, Copy)]
struct NameFrame<'a> {
    call: &'a EnvCall,
    calls: &'a [EnvCall],
    node: u32,
}

#[derive(Default)]
struct Recovery {
    names: Vec<String>,
    seen: HashSet<String>,
    helpers: HashSet<u64>,
    steps: usize,
}

impl Recovery {
    fn push(&mut self, name: String) {
        if self.seen.insert(name.clone()) {
            self.names.push(name);
        }
    }

    fn step(&mut self) -> bool {
        self.steps += 1;
        self.steps <= MAX_RECOVERY_STEPS
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Known {
    Outside,
    Root,
}

fn known(name: &str) -> Option<Known> {
    match name {
        "GITHUB_WORKSPACE" => Some(Known::Root),
        "HOME" | "USERPROFILE" | "PATH" | "APPDATA" | "LOCALAPPDATA" | "XDG_CACHE_HOME"
        | "XDG_CONFIG_HOME" | "XDG_DATA_HOME" | "XDG_STATE_HOME" | "XDG_RUNTIME_DIR" => {
            Some(Known::Outside)
        }
        _ => None,
    }
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

struct TaskSet {
    task: String,
    def: Option<u32>,
    dir: Option<String>,
    value: String,
}

fn task_sets(g: &Graph) -> HashMap<String, Vec<TaskSet>> {
    let mut out: HashMap<String, Vec<TaskSet>> = HashMap::new();
    for (_, t) in g.tasks() {
        let id = t.id.as_str();
        let package_script = t.sources.iter().any(|s| s.as_str() == "npm");
        let dir = id
            .strip_prefix("task:")
            .and_then(|r| r.rsplit_once('#'))
            .map(|(d, _)| d.to_owned())
            .filter(|_| package_script);
        let def = match &dir {
            Some(d) => g.lookup(&crate::paths::join_simple(d, "package.json")),
            None => t
                .runs
                .iter()
                .find_map(|r| r.as_str().strip_prefix("def:").and_then(|p| g.lookup(p))),
        };
        for line in t.lines.iter() {
            for (name, value, _) in turborepo_trace_core::env::command_assignments(line.as_str()) {
                let sets = out.entry(name.to_owned()).or_default();
                if !sets
                    .iter()
                    .any(|s| s.def == def && s.value == value && s.dir == dir)
                {
                    sets.push(TaskSet {
                        task: id.to_owned(),
                        def,
                        dir: dir.clone(),
                        value: value.to_owned(),
                    });
                }
            }
        }
    }
    out
}

const MAX_MODULE_DIRS: usize = 32;

struct Eval<'g> {
    g: &'g Graph,
    tasks: &'g HashMap<String, Vec<TaskSet>>,
    oracle: &'g EnvOracle<'g>,
    sets: &'g SetIndex<'g>,
    helpers: &'g HashMap<(u32, &'g str), &'g EnvValue>,
    decls: &'g HashMap<&'g str, Vec<&'g str>>,
    visiting: Vec<String>,
    sites: Vec<u32>,
    vars: Vec<String>,
    declared: bool,
    open_env: bool,
    memo: HashMap<String, Vec<(u32, Rc<Memo>)>>,
    steps: usize,
    cuts: usize,
}

struct Memo {
    out: Vec<Conc>,
    vars: Vec<String>,
    sites: Vec<u32>,
    declared: bool,
}

impl<'g> Eval<'g> {
    fn alts(&mut self, alts: &[EnvAlt], cx: Cx<'_>, depth: u32) -> Result<Vec<Conc>, String> {
        let mut out: Vec<Conc> = Vec::new();
        for a in alts {
            self.step()?;
            match a {
                EnvAlt::Unknown(r) => return Err(format!("cannot evaluate `{r}`")),
                EnvAlt::Term(t) => {
                    let base = match t.base {
                        EnvBase::Str => CBase::Str,
                        EnvBase::Cwd => CBase::Cwd,
                        EnvBase::Root => CBase::Dir(String::new()),
                        EnvBase::FileDir => {
                            CBase::Dir(dir_of(self.g.path_of(cx.node as usize)).to_owned())
                        }
                    };
                    for c in self.term(base, &t.parts, cx, depth)? {
                        if !out.contains(&c) {
                            out.push(c);
                        }
                    }
                }
            }
            if out.len() > MAX_VALUES {
                return Err("too many alternatives".to_owned());
            }
        }
        Ok(out)
    }

    fn read_alts(&mut self, alts: &[EnvAlt], cx: Cx<'_>) -> (Vec<Conc>, Result<(), String>) {
        let mut out = Vec::new();
        let mut status = Ok(());
        for alt in alts {
            match self.alts(std::slice::from_ref(alt), cx, 0) {
                Ok(values) => {
                    for value in values {
                        if out.contains(&value) {
                            continue;
                        }
                        if out.len() >= MAX_VALUES {
                            self.open_env = true;
                            return (out, Err("too many alternatives".to_owned()));
                        }
                        out.push(value);
                    }
                }
                Err(e) => {
                    if self.steps > MAX_STEPS {
                        self.open_env = true;
                        return (out, Err(e));
                    }
                    if status.is_ok() {
                        status = Err(e);
                    }
                }
            }
        }
        (out, status)
    }

    fn term(
        &mut self,
        base: CBase,
        parts: &[EnvPart],
        cx: Cx<'_>,
        depth: u32,
    ) -> Result<Vec<Conc>, String> {
        if depth > MAX_DEPTH {
            return Err("helper calls nest too deep".to_owned());
        }
        let mut acc = vec![Conc {
            base,
            text: String::new(),
            bare: None,
            ext_head: false,
        }];
        for (i, p) in parts.iter().enumerate() {
            self.step()?;
            let vals: Vec<Conc> = match p {
                EnvPart::Lit(s) => {
                    for c in &mut acc {
                        c.text.push_str(s);
                        c.bare = None;
                    }
                    continue;
                }
                EnvPart::Wild => {
                    for c in &mut acc {
                        c.text.push(WILD);
                        c.bare = None;
                    }
                    continue;
                }
                EnvPart::Var(name) => {
                    let names: Vec<String> = match name {
                        EnvName::Name(n) => vec![n.clone()],
                        EnvName::Arg(k) => {
                            let mut names = Vec::new();
                            for c in self.arg(cx, *k, false, depth)? {
                                if c.base != CBase::Str || c.text.contains(WILD) {
                                    return Err(
                                        "the variable's name is not a literal string".to_owned()
                                    );
                                }
                                names.push(c.text);
                            }
                            names
                        }
                    };
                    let bounded = parts
                        .iter()
                        .any(|p| matches!(p, EnvPart::Lit(s) if !s.is_empty()));
                    let mut vals = Vec::new();
                    for n in names {
                        match self.variable(&n, depth) {
                            Ok(v) => vals.extend(v),
                            Err(_) if bounded => vals.push(Conc {
                                base: CBase::Str,
                                text: WILD.to_string(),
                                bare: None,
                                ext_head: false,
                            }),
                            Err(e) => {
                                self.open_env = true;
                                return Err(e);
                            }
                        }
                    }
                    vals
                }
                EnvPart::Arg(k) => self.arg(cx, *k, false, depth)?,
                EnvPart::ArgCall(k) => self.arg(cx, *k, true, depth)?,
                EnvPart::Call(k) => {
                    let Some(call) = cx.calls.get(*k as usize) else {
                        return Err("malformed fact".to_owned());
                    };
                    self.call(call, cx, depth)?
                }
            };
            let mut next = Vec::with_capacity(acc.len() * vals.len().max(1));
            for a in &acc {
                for v in &vals {
                    next.push(splice(a, v, i == 0)?);
                }
            }
            if next.len() > MAX_VALUES {
                return Err("too many alternatives".to_owned());
            }
            acc = next;
        }
        Ok(acc)
    }

    fn arg(&mut self, cx: Cx<'_>, k: u32, returns: bool, depth: u32) -> Result<Vec<Conc>, String> {
        let Some(bind) = cx.bind else {
            return Err("malformed fact".to_owned());
        };
        let Some(arg) = bind.call.args.get(k as usize) else {
            return Ok(Vec::new());
        };
        if returns {
            if let Some(EnvAlt::Unknown(r)) =
                arg.value.iter().find(|a| matches!(a, EnvAlt::Unknown(_)))
            {
                return Err(format!("cannot evaluate `{r}`"));
            }
            return match &arg.returns {
                Some(r) => self.alts(r, bind.cx, depth + 1),
                None => Ok(Vec::new()),
            };
        }
        self.alts(&arg.value, bind.cx, depth + 1)
    }

    fn variable(&mut self, name: &str, depth: u32) -> Result<Vec<Conc>, String> {
        if self.visiting.iter().any(|v| v == name) {
            self.cuts += 1;
            self.step()?;
            return Ok(self.own(name));
        }
        if let Some(out) = self.remembered(name, depth)? {
            return Ok(out);
        }
        let (vars_at, sites_at, cuts_at) = (self.vars.len(), self.sites.len(), self.cuts);
        let out = self.evaluate(name, depth);
        if let Ok(v) = &out
            && self.cuts == cuts_at
        {
            let memo = Rc::new(Memo {
                out: v.clone(),
                vars: self.vars[vars_at..].to_vec(),
                sites: self.sites[sites_at..].to_vec(),
                declared: self.declared,
            });
            self.memo
                .entry(name.to_owned())
                .or_default()
                .push((depth, memo));
        }
        out
    }

    fn remembered(&mut self, name: &str, depth: u32) -> Result<Option<Vec<Conc>>, String> {
        let Some(memo) = self
            .memo
            .get(name)
            .and_then(|es| es.iter().find(|(d, _)| *d == depth))
            .map(|(_, m)| Rc::clone(m))
        else {
            return Ok(None);
        };
        self.step()?;
        for v in &memo.vars {
            if !self.vars.iter().any(|x| x == v) {
                self.vars.push(v.clone());
            }
        }
        for &s in &memo.sites {
            if !self.sites.contains(&s) {
                self.sites.push(s);
            }
        }
        self.declared |= memo.declared;
        Ok(Some(memo.out.clone()))
    }

    fn own(&mut self, name: &str) -> Vec<Conc> {
        if !self.vars.iter().any(|v| v == name) {
            self.vars.push(name.to_owned());
        }
        let mut out = Vec::new();
        match known(name) {
            Some(Known::Root) => out.push(Conc {
                base: CBase::Dir(String::new()),
                text: String::new(),
                bare: None,
                ext_head: false,
            }),
            Some(Known::Outside) => {}
            None => out.push(Conc {
                base: CBase::Str,
                text: WILD.to_string(),
                bare: Some(name.into()),
                ext_head: true,
            }),
        }
        if let Some(values) = self.decls.get(name) {
            self.declared = true;
            for v in values {
                out.push(Conc {
                    base: CBase::Dir(String::new()),
                    text: glob_text(v),
                    bare: None,
                    ext_head: false,
                });
            }
        }
        out
    }

    fn step(&mut self) -> Result<(), String> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err("the value takes too many steps to evaluate".to_owned());
        }
        Ok(())
    }

    fn assignment_files(&self, roots: &[String]) -> Vec<u32> {
        let mut queue: Vec<String> = roots.to_vec();
        let mut seen: HashSet<String> = queue.iter().cloned().collect();
        let mut found: Vec<u32> = Vec::new();
        let mut recovery = Recovery::default();
        while let Some(name) = queue.pop() {
            for t in self.tasks.get(&name).map_or(&[][..], Vec::as_slice) {
                if let Some(d) = t.def
                    && !found.contains(&d)
                {
                    found.push(d);
                }
            }
            let Some(sites) = self.sets.get(&name) else {
                continue;
            };
            for s in sites.iter() {
                if !found.contains(&s.node) {
                    found.push(s.node);
                }
                let mut bindings = Vec::new();
                self.named_vars(
                    &s.value.alts,
                    &s.value.calls,
                    s.node,
                    &mut bindings,
                    &mut recovery,
                    0,
                );
                if let Some(at) = s.at
                    && let Some(answer) = (self.oracle)(NodeId(s.node), at)
                {
                    for f in &answer.files {
                        if !found.contains(&f.0) {
                            found.push(f.0);
                        }
                    }
                    let mut bindings = Vec::new();
                    self.named_vars(&answer.alts, &[], s.node, &mut bindings, &mut recovery, 0);
                }
                for n in recovery.names.drain(..) {
                    if seen.insert(n.clone()) {
                        queue.push(n);
                    }
                }
            }
        }
        found
    }

    fn named_vars<'a>(
        &'a self,
        alts: &'a [EnvAlt],
        calls: &'a [EnvCall],
        node: u32,
        bindings: &mut Vec<NameFrame<'a>>,
        out: &mut Recovery,
        depth: u32,
    ) {
        if depth > MAX_DEPTH || !out.step() {
            return;
        }
        for a in alts {
            let EnvAlt::Term(t) = a else { continue };
            for p in &t.parts {
                match p {
                    EnvPart::Var(EnvName::Name(n)) => out.push(n.clone()),
                    EnvPart::Var(EnvName::Arg(i)) => {
                        self.arg_name_vars(*i, bindings, out, depth + 1);
                    }
                    EnvPart::Arg(i) | EnvPart::ArgCall(i) => {
                        self.arg_value_vars(*i, bindings, out, depth + 1);
                    }
                    EnvPart::Call(i) => {
                        self.call_vars(*i, calls, node, bindings, out, depth + 1);
                    }
                    _ => {}
                }
            }
        }
    }

    fn arg_name_vars<'a>(
        &'a self,
        i: u32,
        bindings: &mut Vec<NameFrame<'a>>,
        out: &mut Recovery,
        depth: u32,
    ) {
        let Some(frame) = bindings.pop() else {
            return;
        };
        if let Some(arg) = frame.call.args.get(i as usize) {
            let names = self.name_values(&arg.value, frame.calls, frame.node, bindings, out, depth);
            for name in names {
                out.push(name);
            }
            if let Some(returns) = &arg.returns {
                let names =
                    self.name_values(returns, frame.calls, frame.node, bindings, out, depth);
                for name in names {
                    out.push(name);
                }
            }
        }
        bindings.push(frame);
    }

    fn arg_name_values<'a>(
        &'a self,
        i: u32,
        returns: bool,
        bindings: &mut Vec<NameFrame<'a>>,
        out: &mut Recovery,
        depth: u32,
    ) -> Vec<String> {
        let Some(frame) = bindings.pop() else {
            return Vec::new();
        };
        let mut names = Vec::new();
        if let Some(arg) = frame.call.args.get(i as usize) {
            if returns {
                if let Some(r) = &arg.returns {
                    names = self.name_values(r, frame.calls, frame.node, bindings, out, depth);
                }
            } else {
                names = self.name_values(&arg.value, frame.calls, frame.node, bindings, out, depth);
            }
        }
        bindings.push(frame);
        names
    }

    fn arg_value_vars<'a>(
        &'a self,
        i: u32,
        bindings: &mut Vec<NameFrame<'a>>,
        out: &mut Recovery,
        depth: u32,
    ) {
        let Some(frame) = bindings.pop() else {
            return;
        };
        if let Some(arg) = frame.call.args.get(i as usize) {
            self.named_vars(&arg.value, frame.calls, frame.node, bindings, out, depth);
            if let Some(returns) = &arg.returns {
                self.named_vars(returns, frame.calls, frame.node, bindings, out, depth);
            }
        }
        bindings.push(frame);
    }

    fn call_vars<'a>(
        &'a self,
        i: u32,
        calls: &'a [EnvCall],
        node: u32,
        bindings: &mut Vec<NameFrame<'a>>,
        out: &mut Recovery,
        depth: u32,
    ) {
        if depth > MAX_DEPTH || !out.step() {
            return;
        }
        let Some(call) = calls.get(i as usize) else {
            return;
        };
        for arg in &call.args {
            self.named_vars(&arg.value, calls, node, bindings, out, depth);
            if let Some(returns) = &arg.returns {
                self.named_vars(returns, calls, node, bindings, out, depth);
            }
        }
        for e in GraphView::out_edges(self.g, NodeId(node)) {
            if e.specifier == Some(call.module.as_str())
                && let Some(target) = e.to
                && GraphView::lang(self.g, target).is_some_and(|l| LangTraits::of(l).env_facts)
                && let Some(helper) = self.helpers.get(&(target.0, call.export.as_str()))
            {
                let key = self.helper_key(target.0, call, calls, bindings, depth);
                if !out.helpers.insert(key) {
                    continue;
                }
                bindings.push(NameFrame { call, calls, node });
                self.named_vars(&helper.alts, &helper.calls, target.0, bindings, out, depth);
                bindings.pop();
            }
        }
    }

    fn name_values<'a>(
        &'a self,
        alts: &'a [EnvAlt],
        calls: &'a [EnvCall],
        node: u32,
        bindings: &mut Vec<NameFrame<'a>>,
        out: &mut Recovery,
        depth: u32,
    ) -> Vec<String> {
        if depth > MAX_DEPTH || !out.step() {
            return Vec::new();
        }
        let mut names: Vec<String> = Vec::new();
        for a in alts {
            let EnvAlt::Term(t) = a else { continue };
            if !matches!(t.base, EnvBase::Str) {
                self.named_vars(
                    std::slice::from_ref(a),
                    calls,
                    node,
                    bindings,
                    out,
                    depth + 1,
                );
                continue;
            }
            let mut acc = vec![String::new()];
            let mut literal = true;
            for part in &t.parts {
                let values: Vec<String> = match part {
                    EnvPart::Lit(s) => vec![s.clone()],
                    EnvPart::Wild => {
                        literal = false;
                        break;
                    }
                    EnvPart::Arg(i) => self.arg_name_values(*i, false, bindings, out, depth + 1),
                    EnvPart::ArgCall(i) => self.arg_name_values(*i, true, bindings, out, depth + 1),
                    EnvPart::Var(EnvName::Arg(i)) => {
                        self.arg_name_values(*i, false, bindings, out, depth + 1)
                    }
                    EnvPart::Var(EnvName::Name(n)) => {
                        out.push(n.clone());
                        literal = false;
                        break;
                    }
                    EnvPart::Call(i) => {
                        self.call_vars(*i, calls, node, bindings, out, depth + 1);
                        literal = false;
                        break;
                    }
                };
                if values.is_empty() {
                    literal = false;
                    break;
                }
                let mut next: Vec<String> = Vec::new();
                'combine: for prefix in &acc {
                    for value in &values {
                        let mut joined = prefix.clone();
                        joined.push_str(value);
                        if !next.contains(&joined) {
                            next.push(joined);
                            if next.len() > MAX_VALUES {
                                break 'combine;
                            }
                        }
                    }
                }
                if next.len() > MAX_VALUES {
                    literal = false;
                    break;
                }
                acc = next;
            }
            if literal {
                for name in acc {
                    if !name.is_empty() && !names.contains(&name) {
                        names.push(name);
                        if names.len() >= MAX_VALUES {
                            return names;
                        }
                    }
                }
            }
        }
        names
    }

    fn helper_key<'a>(
        &'a self,
        target: u32,
        call: &'a EnvCall,
        calls: &'a [EnvCall],
        bindings: &[NameFrame<'a>],
        depth: u32,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        target.hash(&mut h);
        call.module.hash(&mut h);
        call.export.hash(&mut h);
        call.args.len().hash(&mut h);
        for arg in &call.args {
            self.hash_value(&arg.value, calls, bindings, &mut h, 0);
            match &arg.returns {
                Some(returns) => {
                    1u8.hash(&mut h);
                    self.hash_value(returns, calls, bindings, &mut h, 0);
                }
                None => 0u8.hash(&mut h),
            }
        }
        depth.hash(&mut h);
        h.finish()
    }

    fn hash_value<'a>(
        &'a self,
        alts: &'a [EnvAlt],
        calls: &'a [EnvCall],
        bindings: &[NameFrame<'a>],
        h: &mut impl std::hash::Hasher,
        depth: u32,
    ) {
        use std::hash::Hash;
        if depth > MAX_DEPTH {
            255u8.hash(h);
            return;
        }
        alts.len().hash(h);
        for a in alts {
            match a {
                EnvAlt::Unknown(reason) => {
                    0u8.hash(h);
                    reason.hash(h);
                }
                EnvAlt::Term(t) => {
                    1u8.hash(h);
                    t.base.hash(h);
                    t.parts.len().hash(h);
                    for p in &t.parts {
                        match p {
                            EnvPart::Lit(s) => {
                                0u8.hash(h);
                                s.hash(h);
                            }
                            EnvPart::Wild => 1u8.hash(h),
                            EnvPart::Var(EnvName::Name(n)) => {
                                2u8.hash(h);
                                n.hash(h);
                            }
                            EnvPart::Var(EnvName::Arg(k)) => {
                                3u8.hash(h);
                                self.hash_frame_arg(*k, false, bindings, h, depth + 1);
                            }
                            EnvPart::Arg(k) => {
                                4u8.hash(h);
                                self.hash_frame_arg(*k, false, bindings, h, depth + 1);
                            }
                            EnvPart::ArgCall(k) => {
                                5u8.hash(h);
                                self.hash_frame_arg(*k, true, bindings, h, depth + 1);
                            }
                            EnvPart::Call(k) => {
                                6u8.hash(h);
                                match calls.get(*k as usize) {
                                    Some(call) => {
                                        call.module.hash(h);
                                        call.export.hash(h);
                                        call.args.len().hash(h);
                                        for arg in &call.args {
                                            self.hash_value(
                                                &arg.value,
                                                calls,
                                                bindings,
                                                h,
                                                depth + 1,
                                            );
                                            match &arg.returns {
                                                Some(r) => {
                                                    1u8.hash(h);
                                                    self.hash_value(
                                                        r,
                                                        calls,
                                                        bindings,
                                                        h,
                                                        depth + 1,
                                                    );
                                                }
                                                None => 0u8.hash(h),
                                            }
                                        }
                                    }
                                    None => 7u8.hash(h),
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn hash_frame_arg<'a>(
        &'a self,
        k: u32,
        returns: bool,
        bindings: &[NameFrame<'a>],
        h: &mut impl std::hash::Hasher,
        depth: u32,
    ) {
        use std::hash::Hash;
        let Some(frame) = bindings.last() else {
            0u8.hash(h);
            return;
        };
        let Some(arg) = frame.call.args.get(k as usize) else {
            0u8.hash(h);
            return;
        };
        if returns {
            match &arg.returns {
                Some(r) => {
                    1u8.hash(h);
                    self.hash_value(r, frame.calls, &bindings[..bindings.len() - 1], h, depth);
                }
                None => 0u8.hash(h),
            }
        } else {
            self.hash_value(
                &arg.value,
                frame.calls,
                &bindings[..bindings.len() - 1],
                h,
                depth,
            );
        }
    }

    fn evaluate(&mut self, name: &str, depth: u32) -> Result<Vec<Conc>, String> {
        let mut out = self.own(name);
        let mut failed = None;
        for t in self.tasks.get(name).map_or(&[][..], Vec::as_slice) {
            self.step()?;
            if let Some(d) = t.def
                && !self.sites.contains(&d)
            {
                self.sites.push(d);
            }
            let mut v = t.value.as_str();
            for cwd in ["$PWD/", "${PWD}/", "$(pwd)/", "$INIT_CWD/", "${INIT_CWD}/"] {
                if let Some(rest) = v.strip_prefix(cwd) {
                    v = rest;
                    break;
                }
            }
            if v.contains(['$', '`']) {
                if failed.is_none() {
                    failed = Some(format!(
                        "{name} is assigned in {}: shell expansion `{}`",
                        t.task, t.value
                    ));
                }
                continue;
            }
            if v.is_empty() {
                continue;
            }
            let base = match &t.dir {
                Some(d) if !v.starts_with('/') => CBase::Dir(d.clone()),
                Some(_) => CBase::Str,
                None => CBase::Cwd,
            };
            let c = Conc {
                base,
                text: v.to_owned(),
                bare: None,
                ext_head: false,
            };
            if !out.contains(&c) {
                out.push(c);
            }
        }
        let Some(sites) = self.sets.get(name) else {
            return match failed {
                Some(e) => Err(e),
                None => Ok(out),
            };
        };
        self.visiting.push(name.to_owned());
        let mut spent = false;
        for s in sites.iter() {
            if !self.sites.contains(&s.node) {
                self.sites.push(s.node);
            }
            if !spent && let Err(e) = self.step() {
                failed.get_or_insert(e);
                spent = true;
            }
            if spent {
                continue;
            }
            let cx = Cx {
                node: s.node,
                calls: &s.value.calls,
                bind: None,
            };
            let asked = s.at.and_then(|at| (self.oracle)(NodeId(s.node), at));
            let evaluated = match asked {
                Some(answer) => {
                    for f in &answer.files {
                        if !self.sites.contains(&f.0) {
                            self.sites.push(f.0);
                        }
                    }
                    let acx = Cx {
                        node: s.node,
                        calls: &[],
                        bind: None,
                    };
                    self.alts(&answer.alts, acx, depth + 1)
                }
                None => self.alts(&s.value.alts, cx, depth + 1),
            };
            match evaluated {
                Ok(vals) => {
                    for v in vals {
                        if !out.contains(&v) {
                            out.push(v);
                        }
                    }
                }
                Err(e) if failed.is_none() => {
                    failed = Some(format!(
                        "{name} is assigned at {}:{}: {e}",
                        self.g.path_of(s.node as usize),
                        s.line
                    ));
                }
                Err(_) => {}
            }
        }
        self.visiting.pop();
        match failed {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    fn call(&mut self, call: &EnvCall, cx: Cx<'_>, depth: u32) -> Result<Vec<Conc>, String> {
        let mut targets: Vec<u32> = Vec::new();
        for e in GraphView::out_edges(self.g, NodeId(cx.node)) {
            if e.specifier == Some(call.module.as_str())
                && let Some(t) = e.to
                && GraphView::lang(self.g, t).is_some_and(|l| LangTraits::of(l).env_facts)
                && !targets.contains(&t.0)
            {
                targets.push(t.0);
            }
        }
        if targets.is_empty() {
            return Err(format!(
                "call {}#{}: the module is not in the graph",
                call.module, call.export
            ));
        }
        let mut out = Vec::new();
        for t in targets {
            self.step()?;
            let Some(helper) = self.helpers.get(&(t, call.export.as_str())) else {
                return Err(format!(
                    "call {}#{}: not an environment helper in {}",
                    call.module,
                    call.export,
                    self.g.path_of(t as usize)
                ));
            };
            let bind = Bind { call, cx };
            let hcx = Cx {
                node: t,
                calls: &helper.calls,
                bind: Some(&bind),
            };
            out.extend(self.alts(&helper.alts, hcx, depth + 1)?);
        }
        Ok(out)
    }
}

fn glob_text(glob: &str) -> String {
    glob.replace("**", &WILD.to_string())
        .replace('*', &WILD.to_string())
}

fn env_fed(
    alts: &[EnvAlt],
    cx: Cx<'_>,
    helpers: &HashMap<(u32, &str), &EnvValue>,
    g: &Graph,
) -> bool {
    let helper = |k: u32| {
        cx.calls.get(k as usize).is_some_and(|call| {
            GraphView::out_edges(g, NodeId(cx.node)).any(|e| {
                e.specifier == Some(call.module.as_str())
                    && e.to
                        .is_some_and(|t| helpers.contains_key(&(t.0, call.export.as_str())))
            })
        })
    };
    !alts.is_empty()
        && alts.iter().all(|a| match a {
            EnvAlt::Unknown(_) => false,
            EnvAlt::Term(t) => {
                let mut fed = false;
                for p in &t.parts {
                    match p {
                        EnvPart::Var(_) => fed = true,
                        EnvPart::Call(k) if helper(*k) => fed = true,
                        EnvPart::Call(_) => return false,
                        _ => {}
                    }
                }
                fed
            }
        })
}

fn splice(prefix: &Conc, v: &Conc, head: bool) -> Result<Conc, String> {
    if head && prefix.text.is_empty() {
        let absolute = v.text.starts_with('/') || v.text.starts_with(WILD);
        return match (&prefix.base, &v.base) {
            (CBase::Str, _) | (CBase::Cwd, CBase::Dir(_) | CBase::Cwd) => Ok(v.clone()),
            (CBase::Cwd, CBase::Str) => Ok(Conc {
                base: if absolute { CBase::Str } else { CBase::Cwd },
                text: v.text.clone(),
                bare: v.bare.clone(),
                ext_head: v.ext_head,
            }),
            (CBase::Dir(d), CBase::Str) if !v.text.starts_with('/') => Ok(Conc {
                base: CBase::Dir(d.clone()),
                text: v.text.clone(),
                bare: None,
                ext_head: false,
            }),
            (CBase::Dir(_), _) => Err("an absolute value joined to a file's directory".to_owned()),
        };
    }
    if v.base != CBase::Str {
        return Err("an anchored path inside a path".to_owned());
    }
    Ok(Conc {
        base: prefix.base.clone(),
        text: format!("{}{}", prefix.text, v.text),
        bare: None,
        ext_head: prefix.ext_head,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Nothing,
    Exact(String),
    Glob(String),
    Suffix(String, bool),
    Relative(String),
}

fn normalize(dir: &str, text: &str) -> Option<Result<String, String>> {
    let mut parts: Vec<String> = dir
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let mut wild = false;
    let segs: Vec<&str> = text.split('/').collect();
    for (i, seg) in segs.iter().copied().enumerate() {
        match seg {
            "" | "." => {}
            ".." => {
                if wild {
                    return Some(Err("`..` after unknown path segments".to_owned()));
                }
                parts.pop()?;
            }
            s if s.contains(WILD) => {
                wild = true;
                if s.chars().all(|c| c == WILD) {
                    parts.push("**".to_owned());
                } else {
                    let pat = s.replace(WILD, "*");
                    if !s.ends_with(WILD) {
                        parts.push(pat);
                    } else if segs[i + 1..].iter().all(|r| r.is_empty() || *r == ".") {
                        parts.push(format!("{pat}{{,/**}}"));
                    } else {
                        parts.push(pat);
                        parts.push("**".to_owned());
                    }
                }
            }
            s => parts.push(s.to_owned()),
        }
    }
    Some(Ok(parts.join("/")))
}

fn absolute_targets(
    text: &str,
    module: bool,
    walked: &[&str],
    truncated: &mut bool,
) -> Result<Vec<Target>, String> {
    let literal = text.replace(WILD, "");
    if is_glob(&literal) {
        return Err(format!("glob characters in `{literal}`"));
    }
    let seen = turborepo_trace_core::fs::seen_from_elsewhere(None, text);
    if seen.truncated {
        *truncated = true;
        return Err(format!(
            "`{literal}` is too long to read as the repository seen from another place"
        ));
    }
    let mut out = Vec::new();
    for e in seen.readings {
        let known: Vec<&str> = e.rel.split('/').take_while(|c| !c.contains(WILD)).collect();
        if known.is_empty() {
            continue;
        }
        let known = known.join("/");
        let below = format!("{known}/");
        let at = walked.partition_point(|f| *f < known.as_str());
        let with_extension = module && known == e.rel;
        let in_tree = walked[at..]
            .iter()
            .take_while(|f| f.starts_with(known.as_str()))
            .any(|f| {
                *f == known
                    || f.starts_with(below.as_str())
                    || (with_extension && f[known.len()..].starts_with('.'))
            });
        if !in_tree {
            continue;
        }
        match normalize("", &e.rel) {
            None => {}
            Some(Err(e)) => return Err(e),
            Some(Ok(p)) if is_glob(&p) => out.push(Target::Glob(p)),
            Some(Ok(p)) => out.push(Target::Exact(p)),
        }
    }
    if out.is_empty() {
        out.push(Target::Nothing);
    }
    Ok(out)
}

impl Graph {
    fn env_targets(
        &self,
        c: &Conc,
        module: bool,
        walked: &[&str],
        truncated: &mut bool,
    ) -> Result<Vec<Target>, String> {
        let text = c.text.strip_prefix("file://").unwrap_or(&c.text);
        let absolute =
            c.bare.is_none() && matches!(c.base, CBase::Str | CBase::Cwd) && text.starts_with('/');
        if !absolute {
            return Ok(vec![self.env_target(c, module)?]);
        }
        absolute_targets(text, module, walked, truncated)
    }

    fn env_target(&self, c: &Conc, module: bool) -> Result<Target, String> {
        if c.bare.is_some() {
            return Ok(Target::Nothing);
        }
        let literal = c.text.replace(WILD, "");
        if is_glob(&literal) {
            return Err(format!("glob characters in `{literal}`"));
        }
        let from_dir = |dir: &str, text: &str| -> Result<Target, String> {
            match normalize(dir, text) {
                None => Ok(Target::Nothing),
                Some(Err(e)) => Err(e),
                Some(Ok(p)) if is_glob(&p) => Ok(Target::Glob(p)),
                Some(Ok(p)) => Ok(Target::Exact(p)),
            }
        };
        match &c.base {
            CBase::Dir(d) => from_dir(d, &c.text),
            CBase::Str | CBase::Cwd => {
                let t = c.text.as_str();
                if t.is_empty() {
                    return Ok(Target::Nothing);
                }
                let t = t.strip_prefix("file://").unwrap_or(t);
                if t.starts_with('/') {
                    return Ok(Target::Nothing);
                }
                let scheme = t.split_once("://").is_some_and(|(s, _)| {
                    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '+')
                });
                if scheme || t.starts_with('~') || t.as_bytes().get(1) == Some(&b':') {
                    return Ok(Target::Nothing);
                }
                if module && c.base == CBase::Str && !t.starts_with(WILD) {
                    return if t.starts_with("./") || t.starts_with("../") {
                        Ok(Target::Relative(t.to_owned()))
                    } else {
                        Err(format!(
                            "module specifier `{t}` from the environment: packages are not \
                             resolved here"
                        ))
                    };
                }
                let ext = c.ext_head && t.starts_with(WILD);
                let mut rest = t;
                loop {
                    if let Some(r) = rest.strip_prefix("../") {
                        rest = r;
                    } else if let Some(r) = rest.strip_prefix("./") {
                        rest = r;
                    } else if let Some(r) = rest.strip_prefix(WILD) {
                        if r.is_empty() {
                            return if ext {
                                Ok(Target::Nothing)
                            } else {
                                Err("an unknown path".to_owned())
                            };
                        }
                        if !r.starts_with('/') && !r.starts_with(WILD) {
                            return match normalize("", &format!("{WILD}{r}")) {
                                Some(Ok(p)) => Ok(Target::Suffix(p, ext)),
                                Some(Err(e)) => Err(e),
                                None => Ok(Target::Nothing),
                            };
                        }
                        rest = r.trim_start_matches('/');
                    } else {
                        break;
                    }
                }
                match normalize("", rest) {
                    None => Ok(Target::Nothing),
                    Some(Err(e)) => Err(e),
                    Some(Ok(p)) if p.is_empty() => Err("the working directory itself".to_owned()),
                    Some(Ok(p)) => Ok(Target::Suffix(p, ext)),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn env_resolve<'w>(
        &self,
        walked: &[&'w str],
        names: &NameIndex<'w>,
        reader: u32,
        kind: RefKind,
        from: &EnvFrom,
        target: Target,
        out: &mut Resolution,
    ) -> Result<(), String> {
        let site = |spec: String| SiteRef {
            kind,
            attr: 0,
            specs: Some(vec![spec]),
            line: 0,
            unc_span: [0, 0],
            js: true,
        };
        let mut add = |res: Option<Resolution>, what: &str| -> Result<(), String> {
            let Some(res) = res else {
                return Err(format!("`{what}` cannot be resolved here"));
            };
            out.edges.extend(res.edges);
            out.probes.extend(res.probes);
            out.inputs.extend(res.inputs);
            out.members.extend(res.members);
            Ok(())
        };
        let module = is_module_kind(kind);
        match target {
            Target::Nothing => Ok(()),
            Target::Exact(p) => {
                if p.is_empty() {
                    return Err("the repository root".to_owned());
                }
                add(self.resolve_in_cwd(walked, "", &site(p.clone())), &p)
            }
            Target::Relative(rel) => {
                let own = dir_of(self.path_of(reader as usize));
                let dir = match from {
                    EnvFrom::File => own.to_owned(),
                    EnvFrom::Dir(d) => match normalize(own, d) {
                        Some(Ok(p)) if !is_glob(&p) => p,
                        _ => {
                            return Err(format!(
                                "`{rel}` is searched from `{d}`, which is not a directory of the \
                                 repository"
                            ));
                        }
                    },
                    EnvFrom::Unknown => {
                        return Err(format!(
                            "`{rel}` is relative to the place the `require` function searches \
                             from, which is not known"
                        ));
                    }
                };
                add(self.resolve_in_cwd(walked, &dir, &site(rel.clone())), &rel)
            }
            Target::Glob(_) if module => Err("a module path with unknown parts".to_owned()),
            Target::Suffix(p, _) if module && is_glob(&p) => {
                Err("a module path with unknown parts".to_owned())
            }
            Target::Suffix(p, _) if module => {
                let mut cands: Vec<String> = vec![p.clone()];
                cands.extend(MODULE_EXTS.iter().map(|e| format!("{p}{e}")));
                cands.extend(MODULE_EXTS.iter().map(|e| format!("{p}/index{e}")));
                cands.push(format!("{p}/package.json"));
                let by_name = names.get(walked);
                let mut dirs: Vec<&str> = Vec::new();
                for c in &cands {
                    let name = c.rsplit('/').next().unwrap_or(c);
                    let tail = format!("/{c}");
                    for &i in by_name.get(name).map_or(&[][..], Vec::as_slice) {
                        let f = walked[i as usize];
                        let dir = if f == c.as_str() {
                            ""
                        } else if let Some(d) = f.strip_suffix(tail.as_str()) {
                            d
                        } else {
                            continue;
                        };
                        if !dirs.contains(&dir) {
                            if dirs.len() == MAX_MODULE_DIRS {
                                return Err(format!(
                                    "`**/{p}` names modules in more than {MAX_MODULE_DIRS} \
                                     directories"
                                ));
                            }
                            dirs.push(dir);
                        }
                    }
                }
                for d in dirs {
                    add(self.resolve_in_cwd(walked, d, &site(p.clone())), &p)?;
                }
                for pattern in [
                    format!("**/{p}"),
                    format!("**/{p}.*"),
                    format!("**/{p}/index.*"),
                    format!("**/{p}/package.json"),
                ] {
                    out.members.push((String::new(), pattern));
                }
                Ok(())
            }
            Target::Glob(p) => {
                let g = Glob::new(&p).map_err(|e| format!("`{p}`: {e}"))?;
                let (dir, pattern) = split_glob(&p);
                if kind == RefKind::FsReadDir {
                    out.members.push((dir_of(&p).to_owned(), "*".to_owned()));
                    out.members.push((dir, pattern));
                    return Ok(());
                }
                let prefix = if dir.is_empty() {
                    String::new()
                } else {
                    format!("{dir}/")
                };
                let lo = walked.partition_point(|f| *f < prefix.as_str());
                let mut n = 0;
                let lit = crate::build::required_literal(&p).unwrap_or("");
                for f in walked[lo..]
                    .iter()
                    .take_while(|f| f.starts_with(prefix.as_str()))
                {
                    if f.contains(lit) && g.matches(f) {
                        n += 1;
                        if n > MAX_DIR_FILES {
                            return Err(format!("`{p}` matches too many files"));
                        }
                        match self.lookup(f) {
                            Some(x) => out.edges.push(x),
                            None => out.inputs.push((*f).to_owned()),
                        }
                    }
                }
                out.members.push((dir, pattern));
                Ok(())
            }
            Target::Suffix(p, outside_if_broad) => {
                let pattern = format!("**/{p}");
                if kind == RefKind::FsReadDir {
                    out.members.push((String::new(), format!("{pattern}/*")));
                    return Ok(());
                }
                let glob = is_glob(&p)
                    .then(|| Glob::new(&pattern).map_err(|e| format!("`{p}`: {e}")))
                    .transpose()?;
                let tail = format!("/{p}");
                let mut hits: Vec<&str> = Vec::new();
                let mut broad = false;
                match &glob {
                    Some(g) => {
                        let lit = crate::build::required_literal(&p).unwrap_or("");
                        for f in walked {
                            if f.contains(lit) && g.matches(f) {
                                hits.push(f);
                                if hits.len() > MAX_DIR_FILES {
                                    broad = true;
                                    break;
                                }
                            }
                        }
                    }
                    None => {
                        let name = p.rsplit('/').next().unwrap_or(&p);
                        for &i in names.get(walked).get(name).map_or(&[][..], Vec::as_slice) {
                            let f = walked[i as usize];
                            if f == p || f.ends_with(tail.as_str()) {
                                hits.push(f);
                                if hits.len() > MAX_DIR_FILES {
                                    broad = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                if broad {
                    return if outside_if_broad {
                        Ok(())
                    } else {
                        Err(format!("`{pattern}` matches too many files"))
                    };
                }
                for f in hits {
                    match self.lookup(f) {
                        Some(x) => out.edges.push(x),
                        None => out.inputs.push(f.to_owned()),
                    }
                }
                out.members.push((String::new(), pattern));
                Ok(())
            }
        }
    }

    fn env_facts(&self) -> Facts<'_> {
        let mut facts = Facts::default();
        for (ni, node) in self.nodes.iter().enumerate() {
            if node.shard == NONE {
                continue;
            }
            let a = self.shards[node.shard as usize].get();
            if a.package.kind != kind::FIRST_PARTY {
                continue;
            }
            let Some(ex) = a.files[node.file as usize].extraction.as_ref() else {
                continue;
            };
            if ex.facts.is_empty() {
                continue;
            }
            let mut decoded: Vec<EnvFact> = Vec::new();
            for f in ex.facts.iter() {
                let f = f.as_str();
                if let Some(name) = set_name(f) {
                    facts.sets.raw.entry(name).or_default().push((ni as u32, f));
                } else if f.starts_with("env:{\"set\"") {
                } else if let Some(d) = EnvFact::decode(f) {
                    decoded.push(d);
                }
            }
            if !decoded.is_empty() {
                facts.files.push((ni as u32, decoded));
            }
        }
        facts
    }

    /// The resolution of references whose path comes from the environment (see
    /// the module documentation): apply it with
    /// [`turborepo_trace_graph::Patched`]. `decls` are the values
    /// declared in the hints file.
    pub fn env_patch(&self, decls: &[EnvDecl]) -> (Patch, EnvStats) {
        self.env_patch_with(decls, &|_, _| None)
    }

    /// [`Graph::env_patch_with`] through the store's cache of derived layers
    /// ([`Graph::cached_patch`]): the patch is a function of the graph and the
    /// declared values, so an unchanged repository reads it back. (An
    /// evaluator must answer for the graph's state, as [`EnvOracle`]
    /// requires, for this to hold with one.) With
    /// `TURBO_TRACE_DEBUG_ENV_REPORT` it is always computed. The last value:
    /// read from the cache.
    pub fn env_patch_cached(
        &self,
        decls: &[EnvDecl],
        oracle: &EnvOracle<'_>,
    ) -> (Patch, EnvStats, bool) {
        if turborepo_trace_core::debug::var_os("ENV_REPORT").is_some_and(|p| !p.is_empty()) {
            let (p, s) = self.env_patch_with(decls, oracle);
            return (p, s, false);
        }
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        for d in decls {
            h.update(d.name.as_bytes());
            h.update(&[0]);
            for v in &d.values {
                h.update(v.as_bytes());
                h.update(&[1]);
            }
            h.update(&[2]);
        }
        let (patch, meta, hit) =
            self.cached_patch(crate::cache_file::DERIVED_ENV, h.digest128(), || {
                let (p, s) = self.env_patch_with(decls, oracle);
                let meta = [
                    s.uses,
                    s.resolved,
                    s.kept,
                    s.variables,
                    s.assignments,
                    s.helpers,
                    s.edges,
                ]
                .map(|v| v as u64)
                .to_vec();
                (p, meta)
            });
        let m = |i: usize| meta.get(i).copied().unwrap_or(0) as usize;
        let stats = EnvStats {
            uses: m(0),
            resolved: m(1),
            kept: m(2),
            variables: m(3),
            assignments: m(4),
            helpers: m(5),
            edges: m(6),
        };
        (patch, stats, hit)
    }

    /// [`Graph::env_patch`] with a cross-file evaluator for the assigned
    /// expressions the per-file facts left unknown ([`EnvOracle`]).
    pub fn env_patch_with(&self, decls: &[EnvDecl], oracle: &EnvOracle<'_>) -> (Patch, EnvStats) {
        let mut patch = Patch::new();
        let mut stats = EnvStats::default();
        turborepo_trace_core::timing::mark("env: start");
        let facts = self.env_facts();
        turborepo_trace_core::timing::mark("env: facts");
        let sets = &facts.sets;
        let mut helpers: HashMap<(u32, &str), &EnvValue> = HashMap::new();
        let mut uses: Vec<UseSite<'_>> = Vec::new();
        for (node, fs) in &facts.files {
            for f in fs {
                match f {
                    EnvFact::Set { .. } => {}
                    EnvFact::Helper { export, value } => {
                        helpers.insert((*node, export.as_str()), value);
                    }
                    EnvFact::Use {
                        span,
                        line,
                        kind,
                        origin,
                        value,
                        from,
                        shared,
                    } => {
                        let Some(&kind) = RefKind::ALL.get(*kind as usize) else {
                            continue;
                        };
                        uses.push(UseSite {
                            node: *node,
                            span: *span,
                            line: *line,
                            kind,
                            origin: *origin,
                            value,
                            from,
                            shared: *shared,
                        });
                    }
                }
            }
        }
        stats.uses = uses.len();
        stats.helpers = helpers.len();
        if uses.is_empty() {
            return (patch, stats);
        }
        let mut declared: HashMap<&str, Vec<&str>> = HashMap::new();
        for d in decls {
            declared
                .entry(d.name.as_str())
                .or_default()
                .extend(d.values.iter().map(String::as_str));
        }
        let walked_buf = self.walked_files();
        let walked: Vec<&str> = walked_buf
            .as_deref()
            .map(|b| crate::manifest::files_in(b).collect())
            .unwrap_or_default();
        let names = NameIndex::default();
        let task_sets = task_sets(self);
        turborepo_trace_core::timing::mark("env: walked files");
        let mut report = turborepo_trace_core::debug::var_os("ENV_REPORT")
            .filter(|p| !p.is_empty())
            .map(|_| Vec::<serde_json::Value>::new());
        let mut all_vars: HashSet<String> = HashSet::new();
        for u in &uses {
            let started = std::time::Instant::now();
            let mut ev = Eval {
                g: self,
                tasks: &task_sets,
                oracle,
                sets,
                helpers: &helpers,
                decls: &declared,
                visiting: Vec::new(),
                sites: Vec::new(),
                vars: Vec::new(),
                declared: false,
                open_env: false,
                memo: HashMap::new(),
                steps: 0,
                cuts: 0,
            };
            let cx = Cx {
                node: u.node,
                calls: &u.value.calls,
                bind: None,
            };
            let module = is_module_kind(u.kind);
            let mut res = Resolution::default();
            let mut values: Vec<String> = Vec::new();
            let mut truncated = false;
            let outcome: Result<(), String> = (|| {
                if walked_buf.is_none() {
                    return Err("the snapshot has no file list".to_owned());
                }
                let (concs, status) = if module {
                    (ev.alts(&u.value.alts, cx, 0)?, Ok(()))
                } else {
                    ev.read_alts(&u.value.alts, cx)
                };
                if module
                    && !ev.declared
                    && !concs.is_empty()
                    && concs.iter().all(|c| c.bare.is_some())
                {
                    return Err(format!(
                        "the repository never assigns {}: the module is named outside it",
                        ev.vars.join(", ")
                    ));
                }
                let mut unbound: Option<String> = None;
                for c in &concs {
                    if !module
                        && let Some(name) = c.bare.as_deref()
                        && !declared.contains_key(name)
                        && !task_sets.contains_key(name)
                        && sets.get(name).is_none_or(|v| v.iter().all(|s| s.candidate))
                    {
                        ev.open_env = true;
                        unbound.get_or_insert_with(|| name.to_owned());
                        continue;
                    }
                    for target in self.env_targets(c, module, &walked, &mut truncated)? {
                        if report.is_some() {
                            values.push(format!("{target:?}"));
                        }
                        let (node, kind) = (u.node, u.kind);
                        self.env_resolve(&walked, &names, node, kind, u.from, target, &mut res)?;
                    }
                }
                status?;
                if let Some(name) = unbound {
                    return Err(format!(
                        "the repository never assigns {name}: the path could name any file"
                    ));
                }
                Ok(())
            })();
            let from = NodeId(u.node);
            if !res.edges.is_empty() {
                let label = patch.intern(&format!(
                    "env {}: {}:{}",
                    ev.vars.join(", "),
                    self.path_of(u.node as usize),
                    u.line
                ));
                let attr = EdgeAttr(crate::convert::edge_attr(
                    u.kind,
                    Phase::Runtime,
                    RefFlags::empty(),
                ));
                res.edges.sort_unstable();
                res.edges.dedup();
                for &t in &res.edges {
                    if t != u.node {
                        patch.edge_id(from, NodeId(t), attr, label);
                        stats.edges += 1;
                    }
                }
            }
            for p in &res.probes {
                patch.probe(from, p);
            }
            for p in &res.inputs {
                patch.input(from, p);
            }
            for (d, p) in &res.members {
                patch.membership(from, d, p);
            }
            for &s in &ev.sites {
                if s != u.node {
                    patch.input(from, self.path_of(s as usize));
                }
            }
            if ev.steps > MAX_STEPS {
                let mut roots = ev.vars.clone();
                let mut bindings = Vec::new();
                let mut recovery = Recovery::default();
                ev.named_vars(
                    &u.value.alts,
                    &u.value.calls,
                    u.node,
                    &mut bindings,
                    &mut recovery,
                    0,
                );
                for name in recovery.names {
                    if !roots.contains(&name) {
                        roots.push(name);
                    }
                }
                for s in ev.assignment_files(&roots) {
                    if s != u.node && !ev.sites.contains(&s) {
                        patch.input(from, self.path_of(s as usize));
                    }
                }
            }
            let origin = crate::convert::query_origin(u.origin);
            let span = q::Span {
                start: u.span[0],
                end: u.span[1],
            };
            let records: Vec<(q::UncertaintyKind, u32, Option<q::Span>, String, q::Effect)> =
                GraphView::uncertainties(self, from)
                    .filter(|r| {
                        r.span == Some(span)
                            && r.origin == origin
                            && !r.is_covered()
                            && matches!(
                                r.kind,
                                q::UncertaintyKind::EnvDependent
                                    | q::UncertaintyKind::ComputedSpecifier
                            )
                    })
                    .map(|r| (r.kind, r.line, r.span, r.detail.to_owned(), r.effect))
                    .collect();
            let shared = u.shared
                || GraphView::uncertainties(self, from).any(|r| {
                    r.origin != origin
                        && records.iter().any(|(kind, line, span, ..)| {
                            (*kind, *line, *span) == (r.kind, r.line, r.span)
                        })
                });
            match &outcome {
                Err(reason)
                    if !module
                        && ev.open_env
                        && (shared || !env_fed(&u.value.alts, cx, &helpers, self)) =>
                {
                    patch.add_uncertainty_from(
                        from,
                        q::UncertaintyKind::EnvDependent,
                        u.line,
                        reason,
                        q::Effect::Read,
                        q::Origin::Env,
                    );
                    stats.kept += 1;
                }
                _ if shared => {}
                Ok(()) => {
                    for (kind, line, span, _, _) in records {
                        patch.drop_uncertainty(from, kind, line, span);
                    }
                    stats.resolved += 1;
                }
                Err(reason) if truncated => {
                    for (kind, line, span, detail, effect) in records {
                        patch.drop_uncertainty(from, kind, line, span);
                        patch.add_uncertainty_from(
                            from,
                            q::UncertaintyKind::PatternTooBroad,
                            line,
                            &format!("{detail}; {reason}"),
                            effect,
                            q::Origin::Unknown,
                        );
                    }
                    stats.kept += 1;
                }
                Err(reason) if env_fed(&u.value.alts, cx, &helpers, self) => {
                    for (kind, line, span, detail, effect) in records {
                        patch.drop_uncertainty(from, kind, line, span);
                        patch.add_uncertainty_from(
                            from,
                            q::UncertaintyKind::EnvDependent,
                            line,
                            &format!("{detail}; {reason}"),
                            effect,
                            q::Origin::Env,
                        );
                    }
                    stats.kept += 1;
                }
                Err(_) => {}
            }
            if let Some(rep) = &mut report {
                rep.push(serde_json::json!({
                    "file": self.path_of(u.node as usize),
                    "micros": started.elapsed().as_micros() as u64,
                    "line": u.line,
                    "kind": u.kind.as_str(),
                    "origin": crate::convert::query_origin(u.origin).as_str(),
                    "variables": ev.vars,
                    "resolved": outcome.is_ok(),
                    "shared": shared,
                    "reason": outcome.as_ref().err(),
                    "values": values,
                    "edges": res.edges.len(),
                    "probes": res.probes.len(),
                    "inputs": res.inputs.len(),
                    "memberships": res.members.len(),
                    "assignment_files": ev.sites.iter().map(|&s| self.path_of(s as usize)).collect::<Vec<_>>(),
                }));
            }
            all_vars.extend(ev.vars);
        }
        turborepo_trace_core::timing::mark("env: uses");
        stats.variables = all_vars.len();
        stats.assignments = all_vars
            .iter()
            .map(|v| sets.count(v) + task_sets.get(v).map_or(0, Vec::len))
            .sum();
        if let (Some(rep), Some(path)) = (report, turborepo_trace_core::debug::var_os("ENV_REPORT"))
        {
            let mut text = String::new();
            for r in rep {
                text.push_str(&r.to_string());
                text.push('\n');
            }
            let _ = std::fs::write(path, text);
        }
        (patch, stats)
    }
}

fn split_glob(p: &str) -> (String, String) {
    let segs: Vec<&str> = p.split('/').collect();
    let k = segs.iter().position(|s| is_glob(s)).unwrap_or(segs.len());
    (segs[..k].join("/"), segs[k..].join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conc(base: CBase, text: &str) -> Conc {
        Conc {
            base,
            text: text.replace('\u{1}', "\u{0}"),
            bare: None,
            ext_head: false,
        }
    }

    #[test]
    fn normalizes_paths_and_globs() {
        assert_eq!(
            normalize("a/b", "../c/./d.json"),
            Some(Ok("a/c/d.json".to_owned()))
        );
        assert_eq!(normalize("a", "../../x"), None);
        assert_eq!(
            normalize("a", "\u{0}/x.json"),
            Some(Ok("a/**/x.json".to_owned()))
        );
        assert_eq!(
            normalize("a", "pre-\u{0}.json"),
            Some(Ok("a/pre-*.json".to_owned()))
        );
        assert_eq!(
            normalize("a", "dir-\u{0}"),
            Some(Ok("a/dir-*{,/**}".to_owned()))
        );
        assert_eq!(
            normalize("a", "dir-\u{0}/x.json"),
            Some(Ok("a/dir-*/**/x.json".to_owned()))
        );
        let g = Glob::new("a/dir-*{,/**}").unwrap();
        assert!(g.matches("a/dir-x") && g.matches("a/dir-x/y/z.json") && !g.matches("a/other"));
        assert_eq!(
            split_glob("a/dir-*{,/**}"),
            ("a".to_owned(), "dir-*{,/**}".to_owned())
        );
        assert_eq!(
            glob_text("fixtures/**/a-*.json"),
            "fixtures/\u{0}/a-\u{0}.json"
        );
        assert!(matches!(normalize("a", "\u{0}/../x"), Some(Err(_))));
        assert_eq!(
            split_glob("a/b/**/x.json"),
            ("a/b".to_owned(), "**/x.json".to_owned())
        );
    }

    #[test]
    fn an_absolute_value_of_an_unreadable_length_is_open_not_nothing() {
        let walked = ["data/x.json", "packages/lib/index.js"];
        let mut truncated = false;
        assert_eq!(
            absolute_targets("/app/data/x.json", false, &walked, &mut truncated),
            Ok(vec![Target::Exact("data/x.json".to_owned())])
        );
        assert!(!truncated);
        assert_eq!(
            absolute_targets("/app/data/missing.json", false, &walked, &mut truncated),
            Ok(vec![Target::Nothing])
        );
        assert!(!truncated);
        let long = format!("/{}/data/x.json", vec!["a"; 200].join("/"));
        let got = absolute_targets(&long, true, &walked, &mut truncated);
        assert!(got.is_err(), "{got:?}");
        assert!(truncated);
        assert!(!got.as_ref().unwrap_err().contains("glob"), "{got:?}");
        let deep = format!("/{}/x.json", vec!["a"; 63].join("/"));
        let mut deep_truncated = false;
        assert_eq!(
            absolute_targets(&deep, true, &walked, &mut deep_truncated),
            Ok(vec![Target::Nothing]),
            "the deep reading names no file of the tree"
        );
        assert!(!deep_truncated);
    }

    #[test]
    fn splices_values() {
        let head = conc(CBase::Str, "");
        let abs = conc(CBase::Str, "/var/run/token");
        let rel = conc(CBase::Str, "dev/sample.json");
        let anchored = conc(CBase::Dir("pkg".into()), "fixtures/a.json");
        assert_eq!(splice(&head, &abs, true), Ok(abs.clone()));
        assert_eq!(splice(&head, &anchored, true), Ok(anchored.clone()));
        let cwd = conc(CBase::Cwd, "");
        assert_eq!(splice(&cwd, &abs, true), Ok(abs.clone()));
        assert_eq!(
            splice(&cwd, &rel, true),
            Ok(conc(CBase::Cwd, "dev/sample.json"))
        );
        let pre = conc(CBase::Str, "config/");
        assert_eq!(
            splice(&pre, &conc(CBase::Str, "test"), false),
            Ok(conc(CBase::Str, "config/test"))
        );
        assert!(splice(&pre, &anchored, false).is_err());
        assert!(splice(&conc(CBase::Dir("p".into()), ""), &abs, true).is_err());
    }
}
