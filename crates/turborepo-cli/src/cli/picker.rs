use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, IsTerminal},
};

use console::{Key, Style, Term, measure_text_width, truncate_str};
use turborepo_repository::package_graph::ROOT_PKG_NAME;
use turborepo_run::opts::Opts;
use turborepo_signals::SignalHandler;
use turborepo_style::ColorConfig;

use crate::env::Env;

pub(crate) fn interactive(env: &Env) -> bool {
    io::stdin().is_terminal()
        && turborepo_stdio::stdout().is_terminal()
        && turborepo_stdio::stderr().is_terminal()
        && !env.ci()
        && env.term() != Some("dumb")
        && !(cfg!(windows)
            && turborepo_signals::listeners::wrapper_ctrl_c_enabled(
                env.var_os(turborepo_signals::listeners::WINDOWS_CTRL_C_FD_ENV),
            ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupBy {
    Task,
    Package,
}

enum KeyRead {
    Key(Key),
    Interrupted,
}

struct Choice {
    id: String,
    search: String,
    label: String,
    detail: String,
    parent: Option<usize>,
    collapse: bool,
    targets: Vec<String>,
}

impl Choice {
    fn checked(&self, selected: &BTreeSet<String>) -> bool {
        self.targets.iter().all(|id| selected.contains(id))
    }

    fn push_args(&self, out: &mut Vec<String>) {
        if self.collapse {
            out.push(self.id.clone());
        } else {
            out.extend(self.targets.iter().cloned());
        }
    }
}

/// Visibly escapes terminal control, line-separator, and bidi override
/// characters in untrusted repository text so crafted task or package names
/// cannot inject escape sequences or spoof listing labels and command previews.
pub(crate) fn escape_terminal_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_unsafe_terminal_char(c) {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

fn is_unsafe_terminal_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn choices(
    tasks: &BTreeMap<String, Vec<String>>,
    root_tasks: &BTreeSet<String>,
    grouping: GroupBy,
    single: bool,
) -> Vec<Choice> {
    let mut groups = BTreeMap::<&str, Vec<&str>>::new();
    for (task, packages) in tasks {
        if single {
            groups.entry(task).or_default().push("");
        } else {
            for package in packages {
                let (group, child) = match grouping {
                    GroupBy::Task => (task, package),
                    GroupBy::Package => (package, task),
                };
                groups.entry(group).or_default().push(child);
            }
        }
    }
    let mut rows = Vec::new();
    for (group, mut children) in groups {
        children.sort_unstable();
        let targets: Vec<_> = children
            .iter()
            .map(|child| match grouping {
                GroupBy::Task if single => group.to_owned(),
                GroupBy::Task => format!("{child}#{group}"),
                GroupBy::Package => format!("{group}#{child}"),
            })
            .collect();
        let escaped_group = escape_terminal_controls(group);
        let parent = (children.len() > 1).then_some(rows.len());
        if parent.is_some() {
            let unit = match grouping {
                GroupBy::Task => "packages",
                GroupBy::Package => "tasks",
            };
            let collapse = grouping == GroupBy::Task
                && (!root_tasks.contains(group) || children.contains(&ROOT_PKG_NAME));
            rows.push(Choice {
                id: group.to_owned(),
                search: escaped_group.to_lowercase(),
                label: escaped_group.clone(),
                detail: format!("All {unit} ({})", children.len()),
                parent: None,
                collapse,
                targets: targets.clone(),
            });
        }
        for (child, id) in children.into_iter().zip(targets) {
            let escaped_child = escape_terminal_controls(child);
            let search = escape_terminal_controls(&id).to_lowercase();
            rows.push(Choice {
                label: if parent.is_some() {
                    escaped_child.clone()
                } else {
                    escaped_group.clone()
                },
                detail: if parent.is_some() {
                    String::new()
                } else {
                    escaped_child
                },
                parent,
                collapse: false,
                targets: vec![id.clone()],
                search,
                id,
            });
        }
    }
    rows
}

fn focused_tasks(row: Option<&Choice>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(row) = row {
        row.push_args(&mut out);
    }
    out
}

fn selected_tasks(task_rows: &[Choice], selected: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut rows = task_rows.iter();
    while let Some(row) = rows.next() {
        if row.checked(selected) {
            row.push_args(&mut out);
            if row.targets.len() > 1 {
                rows.nth(row.targets.len() - 1);
            }
        }
    }
    out.sort();
    out
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum KeyOutcome {
    Continue,
    Cancel,
    Submit(Vec<String>),
}

pub(super) struct PickerState {
    task_rows: Vec<Choice>,
    package_rows: Vec<Choice>,
    single_package: bool,
    grouping: GroupBy,
    selected: BTreeSet<String>,
    query: String,
    cursor: usize,
    visible: Vec<usize>,
    column: usize,
}

impl PickerState {
    pub(super) fn new(
        tasks: &BTreeMap<String, Vec<String>>,
        root_tasks: &BTreeSet<String>,
        single_package: bool,
    ) -> Self {
        let task_rows = choices(tasks, root_tasks, GroupBy::Task, single_package);
        let package_rows = choices(tasks, root_tasks, GroupBy::Package, false);
        let mut state = Self {
            task_rows,
            package_rows,
            single_package,
            grouping: GroupBy::Task,
            selected: BTreeSet::new(),
            query: String::new(),
            cursor: 0,
            visible: Vec::new(),
            column: 12,
        };
        state.rebuild_results();
        state
    }

    fn active_choices(&self) -> &[Choice] {
        match self.grouping {
            GroupBy::Task => &self.task_rows,
            GroupBy::Package => &self.package_rows,
        }
    }

    fn current(&self) -> Option<&Choice> {
        let choices = self.active_choices();
        self.visible.get(self.cursor).map(|&index| &choices[index])
    }

    pub(super) fn resolved_tasks(&self) -> Vec<String> {
        if self.selected.is_empty() {
            focused_tasks(self.current())
        } else {
            selected_tasks(&self.task_rows, &self.selected)
        }
    }

    fn rebuild_results(&mut self) {
        let needle = self.query.to_lowercase();
        let choices = self.active_choices();
        let visible: Vec<usize> = choices
            .iter()
            .enumerate()
            .filter(|(_, row)| needle.is_empty() || row.search.contains(&needle))
            .map(|(index, _)| index)
            .collect();
        let column = visible
            .iter()
            .map(|&index| &choices[index])
            .filter(|row| row.parent.is_none())
            .map(|row| measure_text_width(&row.label))
            .max()
            .unwrap_or(0)
            .clamp(12, 28);
        self.visible = visible;
        self.column = column;
    }

    pub(super) fn handle_key(&mut self, key: Key) -> KeyOutcome {
        match key {
            Key::Escape | Key::CtrlC => return KeyOutcome::Cancel,
            Key::ArrowLeft | Key::ArrowRight if !self.single_package => {
                let next = if key == Key::ArrowLeft {
                    GroupBy::Task
                } else {
                    GroupBy::Package
                };
                if self.grouping != next {
                    let focused_target = self
                        .current()
                        .filter(|row| row.targets.len() == 1)
                        .map(|row| row.targets.clone());
                    self.grouping = next;
                    self.rebuild_results();
                    let choices = self.active_choices();
                    self.cursor = focused_target
                        .and_then(|targets| {
                            self.visible
                                .iter()
                                .position(|&index| choices[index].targets == targets)
                        })
                        .unwrap_or(0);
                }
            }
            Key::ArrowDown => {
                self.cursor = (self.cursor + 1).min(self.visible.len().saturating_sub(1));
            }
            Key::ArrowUp => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            Key::Char(' ') => {
                if let Some(row) = self.current() {
                    let targets = row.targets.clone();
                    let checked = row.checked(&self.selected);
                    if checked {
                        for id in &targets {
                            self.selected.remove(id);
                        }
                    } else {
                        self.selected.extend(targets);
                    }
                }
            }
            Key::Enter => {
                let tasks = self.resolved_tasks();
                if !tasks.is_empty() {
                    return KeyOutcome::Submit(tasks);
                }
            }
            Key::Backspace | Key::Tab | Key::Char(_) => {
                match key {
                    Key::Backspace => {
                        self.query.pop();
                    }
                    Key::Tab => self.query.clear(),
                    Key::Char(c) if !is_unsafe_terminal_char(c) => self.query.push(c),
                    _ => return KeyOutcome::Continue,
                }
                self.rebuild_results();
                self.cursor = 0;
            }
            _ => {}
        }
        KeyOutcome::Continue
    }
}

pub(crate) async fn pick(
    tasks: BTreeMap<String, Vec<String>>,
    root_tasks: BTreeSet<String>,
    opts: Opts,
    color: ColorConfig,
    handler: &SignalHandler,
) -> io::Result<Option<Vec<String>>> {
    let (wake_tx, wake_rx) = input::wake_channel()?;
    let watcher = tokio::spawn({
        let handler = handler.clone();
        async move {
            handler.signal_started().await;
            wake_tx.wake();
        }
    });
    let blocking_handler = handler.clone();
    let result = tokio::task::spawn_blocking(move || {
        pick_blocking(tasks, root_tasks, opts, color, &wake_rx, &blocking_handler)
    })
    .await
    .map_err(io::Error::other)?;
    watcher.abort();
    let _ = watcher.await;
    result
}

fn pick_blocking(
    tasks: BTreeMap<String, Vec<String>>,
    root_tasks: BTreeSet<String>,
    mut opts: Opts,
    color: ColorConfig,
    wake: &input::WakeReceiver,
    handler: &SignalHandler,
) -> io::Result<Option<Vec<String>>> {
    let mut state = PickerState::new(&tasks, &root_tasks, opts.run_opts.single_package);
    // Native Windows cursor operations bypass console's output buffer.
    let term = if cfg!(windows) {
        Term::stderr()
    } else {
        Term::buffered_stderr()
    };
    let plain = Style::new().force_styling(!color.should_strip_ansi());
    let muted = plain.clone().color256(245);
    let bold = plain.clone().bold();
    let (blue, pink) = if term.features().true_colors_supported() {
        (
            plain.clone().true_color(0, 150, 255),
            plain.clone().true_color(255, 30, 86),
        )
    } else {
        (plain.clone().color256(33), plain.clone().color256(197))
    };

    loop {
        opts.run_opts.tasks = state.resolved_tasks();
        let choices = state.active_choices();
        let command = escape_terminal_controls(&opts.synthesize_command());
        let (height, width) = term.size();
        let width = usize::from(width.saturating_sub(1));
        let spacious = height >= 16;
        let separate = height >= 12;
        let overhead = 5 + 3 * u16::from(spacious) + 2 * u16::from(separate);
        let rows = usize::from(height.saturating_sub(overhead)).clamp(1, 14);
        let mut lines = 0;
        let mut line = |text: &str| {
            lines += 1;
            term.write_line(&truncate_str(text, width, "…"))
        };
        if spacious {
            line("")?;
        }
        let tab = |name, active| {
            if active {
                format!("{} {}", pink.apply_to("●"), bold.apply_to(name))
            } else {
                format!("  {}", muted.apply_to(name))
            }
        };
        let mut title = if opts.run_opts.single_package {
            format!("  {}", bold.apply_to("Run tasks"))
        } else {
            format!(
                "  {}  {}   {}",
                tab("Tasks", state.grouping == GroupBy::Task),
                tab("Packages", state.grouping == GroupBy::Package),
                muted.apply_to("← →")
            )
        };
        if !state.selected.is_empty() {
            title.push_str(&format!(
                "    {}",
                blue.apply_to(format!("{} selected", state.selected.len()))
            ));
        }
        line(&title)?;
        if spacious {
            line("")?;
        }
        let search = if state.query.is_empty() {
            muted.apply_to("Search tasks or packages").to_string()
        } else {
            state.query.clone()
        };
        line(&format!("  {}  {search}", muted.apply_to("/")))?;
        if separate {
            line("")?;
        }
        if state.visible.is_empty() {
            line(&format!(
                "     {}",
                muted.apply_to("No matches. Tab to clear.")
            ))?;
        }
        let start = state
            .cursor
            .saturating_sub(rows / 2)
            .min(state.visible.len().saturating_sub(rows));
        let column = state.column.min(width / 2);
        let mut visible_group = None;
        for (index, &choice_index) in state.visible.iter().enumerate().skip(start).take(rows) {
            let row = &choices[choice_index];
            let focused = index == state.cursor;
            let pointer = if focused {
                blue.apply_to("›").to_string()
            } else {
                " ".to_owned()
            };
            let mark = if row.checked(&state.selected) {
                blue.apply_to("●")
            } else if row.targets.iter().any(|id| state.selected.contains(id)) {
                blue.apply_to("−")
            } else {
                muted.apply_to("○")
            };
            let (indent, label, detail) = match row.parent {
                Some(parent) if visible_group == Some(&choices[parent].id) => {
                    ("    ", &row.label, &row.detail)
                }
                Some(parent) => {
                    visible_group = Some(&choices[parent].id);
                    ("", &choices[parent].label, &row.label)
                }
                None => {
                    visible_group = Some(&row.id);
                    ("", &row.label, &row.detail)
                }
            };
            let gap = column.saturating_sub(measure_text_width(label)) + 3;
            let label = if focused {
                bold.apply_to(label)
            } else {
                plain.apply_to(label)
            };
            let mut text = format!("{indent}{pointer} {mark}  {label}");
            if !detail.is_empty() {
                text.push_str(&format!("{:gap$}{}", "", muted.apply_to(detail)));
            }
            line(&text)?;
        }
        if separate {
            line("")?;
        }
        if !opts.run_opts.tasks.is_empty() {
            line(&format!("  {}  {command}", muted.apply_to("$")))?;
        }
        if spacious {
            line("")?;
        }
        let help = if width < 39 {
            "Space toggle  Enter run  Esc cancel"
        } else if width < 51 {
            "↑↓ move  Space toggle  Enter run  Esc cancel"
        } else if state.query.is_empty() || width < 63 {
            "↑↓ move   Space toggle   Enter run   Esc cancel"
        } else {
            "↑↓ move   Space toggle   Tab clear   Enter run   Esc cancel"
        };
        line(&format!("  {}", muted.apply_to(help)))?;
        let offset = lines - if spacious { 3 } else { 1 };
        term.move_cursor_up(offset)?;
        term.move_cursor_right((5 + measure_text_width(&state.query)).min(width))?;
        term.flush()?;
        let key = input::read_key(&term, wake, handler);
        term.move_cursor_down(offset)?;
        term.clear_last_lines(lines)?;
        if key.is_err() {
            term.flush()?;
        }
        let key = match key? {
            KeyRead::Key(key) => key,
            KeyRead::Interrupted => {
                term.flush()?;
                return Ok(None);
            }
        };
        match state.handle_key(key) {
            KeyOutcome::Continue => {}
            KeyOutcome::Cancel => {
                term.flush()?;
                return Ok(None);
            }
            KeyOutcome::Submit(selected_tasks) => {
                term.write_line(&command)?;
                term.flush()?;
                return Ok(Some(selected_tasks));
            }
        }
    }
}

#[cfg(unix)]
mod input {
    use std::{
        io, mem,
        os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    };

    use console::Term;
    use turborepo_signals::{ShutdownReason, SignalHandler};

    use super::KeyRead;

    pub(super) struct WakeSender(OwnedFd);
    pub(super) struct WakeReceiver(pub(super) OwnedFd);

    pub(super) fn wake_channel() -> io::Result<(WakeSender, WakeReceiver)> {
        let mut fds = [0; 2];
        // SAFETY: `fds` points to two writable `c_int` slots.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe` succeeded and initialized both unique file descriptors.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [read.as_raw_fd(), write.as_raw_fd()] {
            // SAFETY: `fd` is a valid open descriptor owned by this function.
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        Ok((WakeSender(write), WakeReceiver(read)))
    }

    impl WakeSender {
        pub(super) fn wake(self) {
            let byte = [1u8];
            // Write a byte and drop the write end so `select`/`poll` sees both
            // readability and EOF regardless of platform quirks.
            // SAFETY: `self.0` is a valid open write fd; `byte` is 1 readable byte.
            let _ = unsafe { libc::write(self.0.as_raw_fd(), byte.as_ptr().cast(), 1) };
        }
    }

    struct RawModeGuard {
        fd: RawFd,
        original: libc::termios,
    }

    impl RawModeGuard {
        fn enter(fd: RawFd) -> io::Result<Self> {
            let mut termios = mem::MaybeUninit::uninit();
            // SAFETY: `termios` is valid writable storage for `libc::termios`.
            if unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `tcgetattr` succeeded and initialized `termios`.
            let original = unsafe { termios.assume_init() };
            let mut raw = original;
            // SAFETY: `raw` is an initialized `libc::termios`.
            unsafe { libc::cfmakeraw(&mut raw) };
            // Keep output processing enabled so stderr rendering stays unchanged.
            raw.c_oflag = original.c_oflag;
            // SAFETY: `raw` is a valid `libc::termios` for `fd`.
            if unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, &raw) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { fd, original })
        }
    }

    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            // SAFETY: `self.original` is the saved termios from `tcgetattr`.
            let _ = unsafe { libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.original) };
        }
    }

    pub(super) fn read_key(
        term: &Term,
        wake: &WakeReceiver,
        handler: &SignalHandler,
    ) -> io::Result<KeyRead> {
        if handler.shutdown_reason() == Some(ShutdownReason::Signal) {
            return Ok(KeyRead::Interrupted);
        }
        let stdin_fd = io::stdin().as_raw_fd();
        let _raw = RawModeGuard::enter(stdin_fd)?;
        if !wait_for_input_or_wake(stdin_fd, wake.0.as_raw_fd(), handler)? {
            return Ok(KeyRead::Interrupted);
        }
        match term.read_key_raw() {
            Ok(key) => Ok(KeyRead::Key(key)),
            Err(_) if handler.shutdown_reason() == Some(ShutdownReason::Signal) => {
                Ok(KeyRead::Interrupted)
            }
            Err(err) => Err(err),
        }
    }

    /// Returns `Ok(true)` when `stdin_fd` is readable and `Ok(false)` when a
    /// shutdown signal fired.
    pub(super) fn wait_for_input_or_wake(
        stdin_fd: RawFd,
        wake_fd: RawFd,
        handler: &SignalHandler,
    ) -> io::Result<bool> {
        loop {
            if handler.shutdown_reason() == Some(ShutdownReason::Signal) {
                return Ok(false);
            }
            match wait_once(stdin_fd, wake_fd) {
                Ok(WaitReady::Wake) => return Ok(false),
                Ok(WaitReady::Input) => {
                    if handler.shutdown_reason() == Some(ShutdownReason::Signal) {
                        return Ok(false);
                    }
                    return Ok(true);
                }
                Ok(WaitReady::Neither) => continue,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    enum WaitReady {
        Wake,
        Input,
        Neither,
    }

    #[cfg(target_os = "macos")]
    fn wait_once(stdin_fd: RawFd, wake_fd: RawFd) -> io::Result<WaitReady> {
        // macOS ttys cannot be polled with `poll(2)`, so use `select(2)` like
        // `console`.
        let max_fd = stdin_fd.max(wake_fd);
        if stdin_fd < 0 || wake_fd < 0 || max_fd >= libc::FD_SETSIZE as RawFd {
            return wait_once_poll(stdin_fd, wake_fd);
        }
        let mut readfds = mem::MaybeUninit::<libc::fd_set>::uninit();
        // SAFETY: `readfds` is valid storage; both fds are in `0..FD_SETSIZE`.
        let ready = unsafe {
            libc::FD_ZERO(readfds.as_mut_ptr());
            libc::FD_SET(stdin_fd, readfds.as_mut_ptr());
            libc::FD_SET(wake_fd, readfds.as_mut_ptr());
            libc::select(
                max_fd + 1,
                readfds.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `select` succeeded, so `readfds` is initialized.
        let readfds = unsafe { readfds.assume_init() };
        if unsafe { libc::FD_ISSET(wake_fd, &readfds) } {
            Ok(WaitReady::Wake)
        } else if unsafe { libc::FD_ISSET(stdin_fd, &readfds) } {
            Ok(WaitReady::Input)
        } else {
            Ok(WaitReady::Neither)
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn wait_once(stdin_fd: RawFd, wake_fd: RawFd) -> io::Result<WaitReady> {
        wait_once_poll(stdin_fd, wake_fd)
    }

    fn wait_once_poll(stdin_fd: RawFd, wake_fd: RawFd) -> io::Result<WaitReady> {
        let mut pollfds = [
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `pollfds` has length 2 and lives for the duration of `poll`.
        let ready = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        if pollfds[0].revents != 0 {
            Ok(WaitReady::Wake)
        } else if pollfds[1].revents != 0 {
            Ok(WaitReady::Input)
        } else {
            Ok(WaitReady::Neither)
        }
    }
}

#[cfg(windows)]
mod input {
    use std::{io, mem, ptr, sync::Arc};

    use console::Term;
    use turborepo_signals::{ShutdownReason, SignalHandler};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
        System::{
            Console::{
                CONSOLE_MODE, ENABLE_PROCESSED_INPUT, GetConsoleMode, GetStdHandle, INPUT_RECORD,
                KEY_EVENT, PeekConsoleInputW, ReadConsoleInputW, STD_INPUT_HANDLE, SetConsoleMode,
            },
            Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
        },
    };

    use super::KeyRead;

    struct OwnedEvent(HANDLE);

    // SAFETY: Win32 event HANDLEs are thread-safe kernel objects that can be
    // signaled and waited on from any thread.
    unsafe impl Send for OwnedEvent {}
    unsafe impl Sync for OwnedEvent {}

    impl Drop for OwnedEvent {
        fn drop(&mut self) {
            // SAFETY: `self.0` was returned by `CreateEventW` and is owned uniquely.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub(super) struct WakeSender(Arc<OwnedEvent>);
    pub(super) struct WakeReceiver(Arc<OwnedEvent>);

    pub(super) fn wake_channel() -> io::Result<(WakeSender, WakeReceiver)> {
        // Manual-reset, initially unsignaled event.
        // SAFETY: All pointers are null; Win32 allocates a new unnamed event.
        let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event = Arc::new(OwnedEvent(handle));
        Ok((WakeSender(Arc::clone(&event)), WakeReceiver(event)))
    }

    impl WakeSender {
        pub(super) fn wake(self) {
            // SAFETY: `self.0.0` is a live Win32 event handle.
            unsafe {
                SetEvent(self.0.0);
            }
        }
    }

    struct ConsoleModeGuard {
        handle: HANDLE,
        original: CONSOLE_MODE,
    }

    impl ConsoleModeGuard {
        fn disable_processed_input(handle: HANDLE) -> Option<Self> {
            let mut original: CONSOLE_MODE = 0;
            // SAFETY: `original` is valid writable storage for `GetConsoleMode`.
            if unsafe { GetConsoleMode(handle, &mut original) } == 0 {
                return None;
            }
            let raw = original & !ENABLE_PROCESSED_INPUT;
            // SAFETY: `handle` is the console input handle retrieved above.
            if unsafe { SetConsoleMode(handle, raw) } == 0 {
                return None;
            }
            Some(Self { handle, original })
        }
    }

    impl Drop for ConsoleModeGuard {
        fn drop(&mut self) {
            // SAFETY: Restores the console mode saved in `disable_processed_input`.
            unsafe {
                SetConsoleMode(self.handle, self.original);
            }
        }
    }

    pub(super) fn read_key(
        term: &Term,
        wake: &WakeReceiver,
        handler: &SignalHandler,
    ) -> io::Result<KeyRead> {
        if handler.shutdown_reason() == Some(ShutdownReason::Signal) {
            return Ok(KeyRead::Interrupted);
        }
        // SAFETY: `GetStdHandle` has no safety preconditions.
        let stdin_handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if stdin_handle == INVALID_HANDLE_VALUE || stdin_handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _mode = ConsoleModeGuard::disable_processed_input(stdin_handle);
        let handles = [wake.0.0, stdin_handle];
        loop {
            if handler.shutdown_reason() == Some(ShutdownReason::Signal) {
                return Ok(KeyRead::Interrupted);
            }
            // SAFETY: `handles` contains two valid waitable kernel handles.
            let waited = unsafe {
                WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE)
            };
            if waited == WAIT_OBJECT_0 {
                return Ok(KeyRead::Interrupted);
            }
            if waited != WAIT_OBJECT_0 + 1 {
                return Err(io::Error::last_os_error());
            }
            let mut record: INPUT_RECORD = unsafe { mem::zeroed() };
            let mut count: u32 = 0;
            // SAFETY: `record` and `count` are valid writable storage.
            if unsafe { PeekConsoleInputW(stdin_handle, &mut record, 1, &mut count) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if count == 0 {
                continue;
            }
            // SAFETY: `record.EventType == KEY_EVENT` guarantees `KeyEvent` is active.
            let is_key_down = record.EventType == KEY_EVENT as u16
                && unsafe { record.Event.KeyEvent.bKeyDown != 0 };
            if is_key_down {
                return match term.read_key_raw() {
                    Ok(key) => Ok(KeyRead::Key(key)),
                    Err(_) if handler.shutdown_reason() == Some(ShutdownReason::Signal) => {
                        Ok(KeyRead::Interrupted)
                    }
                    Err(err) => Err(err),
                };
            }
            // Discard non-key-down console records so the next wait blocks cleanly.
            // SAFETY: `record` and `count` are valid writable storage.
            if unsafe { ReadConsoleInputW(stdin_handle, &mut record, 1, &mut count) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use console::Key;

    use super::{
        GroupBy, KeyOutcome, PickerState, choices, escape_terminal_controls, focused_tasks,
        selected_tasks,
    };

    fn type_text(state: &mut PickerState, text: &str) {
        for ch in text.chars() {
            assert_eq!(state.handle_key(Key::Char(ch)), KeyOutcome::Continue);
        }
    }

    #[test]
    fn terminal_controls_are_visibly_escaped_while_preserving_execution_ids() {
        let evil_task = "pwn\x1b[2K\rbuild\n\u{009b}31m\u{202e}safe".to_owned();
        let evil_pkg = "web\x1b]0;spoof\x07".to_owned();
        let tasks = BTreeMap::from([(evil_task.clone(), vec![evil_pkg.clone()])]);
        let task_rows = choices(&tasks, &BTreeSet::new(), GroupBy::Task, false);

        assert_eq!(task_rows.len(), 1);
        let row = &task_rows[0];
        let expected_id = format!("{evil_pkg}#{evil_task}");
        assert_eq!(row.id, expected_id);
        assert_eq!(row.targets, vec![expected_id.clone()]);
        assert_eq!(focused_tasks(Some(row)), vec![expected_id]);

        assert!(
            !row.label.chars().any(super::is_unsafe_terminal_char),
            "escaped label still contained unsafe chars: {:?}",
            row.label
        );
        assert!(
            !row.detail.chars().any(super::is_unsafe_terminal_char),
            "escaped detail still contained unsafe chars: {:?}",
            row.detail
        );
        assert!(row.label.contains(r"\u{1b}"));
        assert!(row.label.contains(r"\r"));
        assert!(row.label.contains(r"\n"));
        assert!(row.label.contains(r"\u{9b}"));
        assert!(row.label.contains(r"\u{202e}"));
        assert!(row.detail.contains(r"\u{1b}"));

        let escaped_cmd = escape_terminal_controls(&format!("turbo run {evil_pkg}#{evil_task}"));
        assert!(!escaped_cmd.chars().any(super::is_unsafe_terminal_char));
        assert!(escaped_cmd.starts_with("turbo run web\\u{1b}"));
    }

    #[test]
    fn root_task_prevents_collapsing_selected_packages_to_bare_task() {
        let tasks = BTreeMap::from([
            (
                "lint".to_owned(),
                vec!["admin".to_owned(), "web".to_owned()],
            ),
            ("dev".to_owned(), vec!["admin".to_owned(), "web".to_owned()]),
        ]);
        let root_tasks = BTreeSet::from(["lint".to_owned()]);
        let task_rows = choices(&tasks, &root_tasks, GroupBy::Task, false);

        let dev_group = task_rows.iter().find(|row| row.id == "dev").unwrap();
        let lint_group = task_rows.iter().find(|row| row.id == "lint").unwrap();

        assert_eq!(focused_tasks(Some(dev_group)), vec!["dev"]);
        assert_eq!(
            selected_tasks(
                &task_rows,
                &BTreeSet::from(["admin#dev".to_owned(), "web#dev".to_owned()])
            ),
            vec!["dev"]
        );

        assert_eq!(
            focused_tasks(Some(lint_group)),
            vec!["admin#lint", "web#lint"]
        );
        assert_eq!(
            selected_tasks(
                &task_rows,
                &BTreeSet::from(["admin#lint".to_owned(), "web#lint".to_owned()])
            ),
            vec!["admin#lint", "web#lint"]
        );
    }

    #[test]
    fn visible_root_package_allows_collapsing_to_bare_task() {
        let tasks =
            BTreeMap::from([("lint".to_owned(), vec!["//".to_owned(), "admin".to_owned()])]);
        let root_tasks = BTreeSet::from(["lint".to_owned()]);
        let task_rows = choices(&tasks, &root_tasks, GroupBy::Task, false);

        let lint_group = task_rows.iter().find(|row| row.id == "lint").unwrap();
        assert_eq!(focused_tasks(Some(lint_group)), vec!["lint"]);
        assert_eq!(
            selected_tasks(
                &task_rows,
                &BTreeSet::from(["//#lint".to_owned(), "admin#lint".to_owned()])
            ),
            vec!["lint"]
        );
    }

    #[test]
    fn single_package_mode_always_uses_bare_task_names() {
        let tasks = BTreeMap::from([("lint".to_owned(), vec!["//".to_owned()])]);
        let root_tasks = BTreeSet::from(["lint".to_owned()]);
        let mut state = PickerState::new(&tasks, &root_tasks, true);

        assert_eq!(state.handle_key(Key::ArrowRight), KeyOutcome::Continue);
        assert_eq!(state.grouping, GroupBy::Task);
        assert_eq!(state.resolved_tasks(), vec!["lint"]);
        assert_eq!(
            state.handle_key(Key::Enter),
            KeyOutcome::Submit(vec!["lint".to_owned()])
        );
    }

    #[test]
    fn picker_filters_clears_with_tab_and_submits_focused_task() {
        let tasks = BTreeMap::from([
            (
                "build".to_owned(),
                vec!["my-app".to_owned(), "util".to_owned()],
            ),
            ("test".to_owned(), vec!["my-app".to_owned()]),
        ]);
        let mut state = PickerState::new(&tasks, &BTreeSet::new(), false);

        type_text(&mut state, "dev");
        assert!(state.visible.is_empty());
        assert_eq!(state.resolved_tasks(), Vec::<String>::new());
        assert_eq!(state.handle_key(Key::Enter), KeyOutcome::Continue);

        assert_eq!(state.handle_key(Key::Tab), KeyOutcome::Continue);
        assert!(state.query.is_empty());
        assert!(!state.visible.is_empty());

        type_text(&mut state, "my-app#builx");
        assert!(state.visible.is_empty());
        assert_eq!(state.handle_key(Key::Backspace), KeyOutcome::Continue);
        assert_eq!(state.handle_key(Key::Char('\x1b')), KeyOutcome::Continue);
        assert_eq!(state.query, "my-app#buil");
        assert_eq!(state.visible.len(), 1);
        assert_eq!(state.resolved_tasks(), vec!["my-app#build"]);
        assert_eq!(
            state.handle_key(Key::Enter),
            KeyOutcome::Submit(vec!["my-app#build".to_owned()])
        );
    }

    #[test]
    fn picker_group_space_toggle_and_hidden_root_task_non_collapse() {
        let tasks = BTreeMap::from([
            (
                "lint".to_owned(),
                vec!["my-app".to_owned(), "util".to_owned()],
            ),
            (
                "build".to_owned(),
                vec!["my-app".to_owned(), "util".to_owned()],
            ),
        ]);
        let root_tasks = BTreeSet::from(["lint".to_owned()]);
        let mut state = PickerState::new(&tasks, &root_tasks, false);

        type_text(&mut state, "lint");
        assert_eq!(state.current().unwrap().detail, "All packages (2)");
        assert_eq!(
            state.resolved_tasks(),
            vec!["my-app#lint".to_owned(), "util#lint".to_owned()]
        );
        assert_eq!(
            state.handle_key(Key::Enter),
            KeyOutcome::Submit(vec!["my-app#lint".to_owned(), "util#lint".to_owned()])
        );

        assert_eq!(state.handle_key(Key::Char(' ')), KeyOutcome::Continue);
        assert_eq!(state.selected.len(), 2);
        assert_eq!(
            state.handle_key(Key::Enter),
            KeyOutcome::Submit(vec!["my-app#lint".to_owned(), "util#lint".to_owned()])
        );

        assert_eq!(state.handle_key(Key::Char(' ')), KeyOutcome::Continue);
        assert!(state.selected.is_empty());

        assert_eq!(state.handle_key(Key::Tab), KeyOutcome::Continue);
        type_text(&mut state, "build");
        assert_eq!(state.handle_key(Key::Char(' ')), KeyOutcome::Continue);
        assert_eq!(
            state.handle_key(Key::Enter),
            KeyOutcome::Submit(vec!["build".to_owned()])
        );
    }

    #[test]
    fn picker_switches_grouping_preserves_single_target_focus_and_cancels() {
        let tasks = BTreeMap::from([
            (
                "build".to_owned(),
                vec!["lib-a".to_owned(), "lib-b".to_owned()],
            ),
            ("test".to_owned(), vec!["lib-a".to_owned()]),
        ]);
        let mut state = PickerState::new(&tasks, &BTreeSet::new(), false);

        assert_eq!(state.handle_key(Key::ArrowDown), KeyOutcome::Continue);
        assert_eq!(state.current().unwrap().id, "lib-a#build");

        assert_eq!(state.handle_key(Key::ArrowRight), KeyOutcome::Continue);
        assert_eq!(state.grouping, GroupBy::Package);
        assert_eq!(state.current().unwrap().id, "lib-a#build");

        assert_eq!(state.handle_key(Key::ArrowLeft), KeyOutcome::Continue);
        assert_eq!(state.grouping, GroupBy::Task);
        assert_eq!(state.current().unwrap().id, "lib-a#build");

        assert_eq!(state.handle_key(Key::Escape), KeyOutcome::Cancel);
        assert_eq!(state.handle_key(Key::CtrlC), KeyOutcome::Cancel);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_wait_wakes_immediately_on_shutdown_signal() {
        use std::{os::fd::AsRawFd, time::Duration};

        use futures::stream;
        use tokio::sync::oneshot;
        use turborepo_signals::{SignalHandler, signals::Signal};

        let (sig_tx, sig_rx) = oneshot::channel();
        let handler = SignalHandler::new(stream::once(async move {
            sig_rx.await.ok();
            Some(Signal::Terminate)
        }));

        let (_idle_stdin_tx, idle_stdin_rx) = super::input::wake_channel().unwrap();
        let (wake_tx, wake_rx) = super::input::wake_channel().unwrap();
        let watcher = tokio::spawn({
            let handler = handler.clone();
            async move {
                handler.signal_started().await;
                wake_tx.wake();
            }
        });

        let wait = tokio::task::spawn_blocking({
            let handler = handler.clone();
            move || {
                super::input::wait_for_input_or_wake(
                    idle_stdin_rx.0.as_raw_fd(),
                    wake_rx.0.as_raw_fd(),
                    &handler,
                )
            }
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        sig_tx.send(()).unwrap();

        let readable = tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .expect("wait should wake promptly on signal")
            .unwrap()
            .unwrap();
        assert!(!readable, "shutdown signal should interrupt input wait");
        watcher.await.unwrap();
    }
}
