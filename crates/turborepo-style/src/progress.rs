use std::{
    sync::{Arc, Mutex, Weak},
    thread::{self, JoinHandle},
    time::Duration,
};

use console::Term;

/// A stderr progress bar or spinner that is hidden when stderr is not a
/// terminal.
#[derive(Clone)]
pub struct ProgressBar {
    inner: Option<Arc<Inner>>,
}

struct Inner {
    state: Mutex<State>,
    ticker: Mutex<Option<Ticker>>,
    term: Term,
}

struct Ticker {
    handle: Option<JoinHandle<()>>,
}

struct State {
    kind: Kind,
    message: String,
    finished: bool,
    drawn: bool,
}

enum Kind {
    Spinner { frames: Vec<String>, tick: u64 },
    Bar { len: u64, pos: u64, width: usize },
}

impl ProgressBar {
    pub fn new(len: u64) -> Self {
        Self::visible(Kind::Bar {
            len,
            pos: 0,
            width: usize::from(Term::stderr().size().1),
        })
    }

    pub fn hidden() -> Self {
        Self { inner: None }
    }

    pub(crate) fn spinner(frames: Vec<String>, message: String) -> Self {
        let term = Term::stderr();
        if !term.is_term() {
            return Self::hidden();
        }
        let state = State {
            kind: Kind::Spinner { frames, tick: 0 },
            message,
            finished: false,
            drawn: false,
        };
        Self {
            inner: Some(Arc::new(Inner::new(state, term))),
        }
        .initial_draw()
    }

    fn visible(kind: Kind) -> Self {
        let term = Term::stderr();
        if !term.is_term() {
            return Self::hidden();
        }
        let state = State {
            kind,
            message: String::new(),
            finished: false,
            drawn: false,
        };
        Self {
            inner: Some(Arc::new(Inner::new(state, term))),
        }
    }

    fn initial_draw(self) -> Self {
        if let Some(inner) = &self.inner {
            let mut state = inner.lock();
            state.draw(&inner.term);
        }
        self
    }

    pub fn set_message(&self, message: impl Into<String>) {
        let Some(inner) = &self.inner else {
            return;
        };
        let mut state = inner.lock();
        state.message = message.into();
        state.draw(&inner.term);
    }

    pub fn enable_steady_tick(&self, interval: Duration) {
        let Some(inner) = &self.inner else {
            return;
        };
        if interval.is_zero() {
            return;
        }
        let mut ticker = inner.ticker.lock().unwrap_or_else(|e| e.into_inner());
        if ticker.is_some() {
            return;
        }
        let weak = Arc::downgrade(inner);
        let handle = thread::spawn(move || ticker_loop(weak, interval));
        *ticker = Some(Ticker {
            handle: Some(handle),
        });
    }

    pub fn inc(&self, delta: u64) {
        let Some(inner) = &self.inner else {
            return;
        };
        let mut state = inner.lock();
        if let Kind::Bar { pos, .. } = &mut state.kind {
            *pos = pos.saturating_add(delta);
        }
        state.draw(&inner.term);
    }

    pub fn finish_and_clear(&self) {
        let Some(inner) = &self.inner else {
            return;
        };
        let mut state = inner.lock();
        state.finished = true;
        state.clear(&inner.term);
    }

    pub fn suspend<T>(&self, f: impl FnOnce() -> T) -> T {
        let Some(inner) = &self.inner else {
            return f();
        };
        let mut state = inner.lock();
        state.clear(&inner.term);
        let result = f();
        if !state.finished {
            state.draw(&inner.term);
        }
        result
    }
}

impl Inner {
    fn new(state: State, term: Term) -> Self {
        Self {
            state: Mutex::new(state),
            ticker: Mutex::new(None),
            term,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let ticker = self
            .ticker
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(ticker) = ticker {
            ticker.stop();
        }
        self.lock().clear(&self.term);
    }
}

impl Ticker {
    fn stop(mut self) {
        if let Some(handle) = self.handle.take() {
            let thread = handle.thread();
            if thread.id() != thread::current().id() {
                thread.unpark();
                let _ = handle.join();
            }
        }
    }
}

fn ticker_loop(weak: Weak<Inner>, interval: Duration) {
    loop {
        let Some(inner) = weak.upgrade() else {
            break;
        };
        let finished = {
            let mut state = inner.lock();
            if state.finished {
                true
            } else {
                state.tick(&inner.term);
                false
            }
        };
        drop(inner);
        if finished || weak.strong_count() == 0 {
            break;
        }
        thread::park_timeout(interval);
    }
}

impl State {
    fn tick(&mut self, term: &Term) {
        if let Kind::Spinner { tick, .. } = &mut self.kind {
            *tick = tick.wrapping_add(1);
        }
        self.draw(term);
    }

    fn draw(&mut self, term: &Term) {
        if self.finished {
            return;
        }
        let line = self.render();
        if self.drawn {
            let _ = term.clear_line();
        }
        let _ = term.write_str(&line);
        self.drawn = true;
    }

    fn clear(&mut self, term: &Term) {
        if self.drawn {
            let _ = term.clear_line();
            self.drawn = false;
        }
    }

    fn render(&self) -> String {
        match &self.kind {
            Kind::Spinner { frames, tick } => {
                let index = if frames.len() > 1 {
                    (*tick as usize) % (frames.len() - 1)
                } else {
                    0
                };
                let frame = frames.get(index).map_or("", String::as_str);
                format!("{frame} {}", self.message)
            }
            Kind::Bar { len, pos, width } => {
                let suffix = format!(" {pos}/{len}");
                let bar_width = width.saturating_sub(suffix.chars().count());
                let filled = if *len == 0 {
                    bar_width
                } else {
                    (pos.min(len).saturating_mul(bar_width as u64) / len) as usize
                };
                format!(
                    "{}{}{}",
                    "█".repeat(filled),
                    "░".repeat(bar_width.saturating_sub(filled)),
                    suffix
                )
            }
        }
    }
}
