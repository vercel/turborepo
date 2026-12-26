//! The terminal UI's keymap. The key handler, the keybinds popup, and the
//! footers all read this table, so a key is only ever named the way it is
//! bound.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{
    app::LayoutSections,
    event::{Direction, Event, StreamScope},
    input::{InputOptions, encode_key},
};

/// A key as the terminal reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    /// A character, whatever other modifiers came with it.
    Char(char),
    /// A letter typed with Shift, which the terminal reports as its uppercase
    /// form.
    Shift(char),
    /// A character typed with Ctrl held.
    Ctrl(char),
    Esc,
    Enter,
    Backspace,
    Up,
    Down,
    PageUp,
    PageDown,
    /// Any character: the search box takes it.
    Text,
    /// Any key at all: the focused task's stdin takes it.
    Any,
}

impl Key {
    fn matches(self, key_event: KeyEvent) -> bool {
        match self {
            Key::Char(c) => key_event.code == KeyCode::Char(c),
            Key::Shift(c) => key_event.code == KeyCode::Char(c.to_ascii_uppercase()),
            Key::Ctrl(c) => {
                key_event.code == KeyCode::Char(c) && key_event.modifiers == KeyModifiers::CONTROL
            }
            Key::Esc => key_event.code == KeyCode::Esc,
            Key::Enter => key_event.code == KeyCode::Enter,
            Key::Backspace => key_event.code == KeyCode::Backspace,
            Key::Up => key_event.code == KeyCode::Up,
            Key::Down => key_event.code == KeyCode::Down,
            Key::PageUp => key_event.code == KeyCode::PageUp,
            Key::PageDown => key_event.code == KeyCode::PageDown,
            Key::Text => matches!(key_event.code, KeyCode::Char(_)),
            Key::Any => true,
        }
    }

    /// How the keybinds popup and the footers write the key, such as
    /// `Shift+h` or `↑`.
    fn label(self) -> String {
        match self {
            Key::Char(c) => c.to_string(),
            Key::Shift(c) => format!("Shift+{c}"),
            Key::Ctrl(c) => format!("Ctrl+{c}"),
            Key::Esc => "ESC".to_owned(),
            Key::Enter => "Enter".to_owned(),
            Key::Backspace => "Backspace".to_owned(),
            Key::Up => "↑".to_owned(),
            Key::Down => "↓".to_owned(),
            Key::PageUp => "PageUp".to_owned(),
            Key::PageDown => "PageDown".to_owned(),
            Key::Text => "character".to_owned(),
            Key::Any => "any key".to_owned(),
        }
    }
}

/// When a row of the keymap applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    /// Whatever has focus and whatever is open.
    Anywhere,
    /// With the terminal pane focused, where keys go to the task's stdin.
    Pane,
    /// With the task list focused.
    TaskList,
    /// While typing a search query.
    Search,
    /// With a locked search filter applied.
    SearchLocked,
    /// While the help popup is open.
    HelpPopupOpen,
    /// While the log panel is open.
    LogPanelOpen,
    /// While the active task's output has a text selection.
    Selection,
}

impl When {
    fn matches(self, options: InputOptions<'_>) -> bool {
        match self {
            When::Anywhere => true,
            When::Pane => matches!(options.focus, LayoutSections::Pane),
            When::TaskList => matches!(options.focus, LayoutSections::TaskList),
            When::Search => matches!(options.focus, LayoutSections::Search { .. }),
            When::SearchLocked => matches!(options.focus, LayoutSections::SearchLocked { .. }),
            When::HelpPopupOpen => options.is_help_popup_open,
            When::LogPanelOpen => options.is_log_panel_open,
            When::Selection => options.has_selection,
        }
    }
}

/// What a key does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    /// Stops the run through the app's interrupt callback, the same way a
    /// Ctrl+C outside the terminal UI does.
    Interrupt,
    CopySelection,
    ExitInteractive,
    ForwardToTask,
    SearchEnter,
    SearchExit {
        restore_scroll: bool,
    },
    SearchLock,
    SearchScroll(Direction),
    SearchBackspace,
    /// Adds the typed character to the search query.
    SearchChar,
    ToggleLogPanel,
    ToggleHelpPopup,
    ToggleSidebar,
    TogglePinnedTask,
    ToggleStream(StreamScope),
    Up,
    Down,
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    JumpToLogsTop,
    JumpToLogsBottom,
    ClearLogs,
    EnterInteractive,
}

/// One row of the keymap.
struct Binding {
    /// The keys that run the action. The first is the one the footers name.
    keys: &'static [Key],
    when: When,
    action: Action,
    /// The line the keybinds popup shows for the row. `None` leaves the row
    /// out of the popup.
    help: Option<&'static str>,
}

impl Binding {
    /// The keys as the keybinds popup names them, such as `↑ or k`.
    fn label(&self) -> String {
        self.keys
            .iter()
            .map(|key| key.label())
            .collect::<Vec<_>>()
            .join(" or ")
    }

    fn matches(&self, options: InputOptions<'_>, key_event: KeyEvent) -> bool {
        self.when.matches(options) && self.keys.iter().any(|key| key.matches(key_event))
    }

    /// The event the key produces. `None` when the key produces no app event.
    fn event(&self, key_event: KeyEvent) -> Option<Event> {
        Some(match &self.action {
            Action::Interrupt => Event::Interrupt,
            Action::CopySelection => Event::CopySelection,
            Action::ExitInteractive => Event::ExitInteractive,
            Action::ForwardToTask => Event::Input {
                bytes: encode_key(key_event),
            },
            Action::SearchEnter => Event::SearchEnter,
            Action::SearchExit { restore_scroll } => Event::SearchExit {
                restore_scroll: *restore_scroll,
            },
            Action::SearchLock => Event::SearchLock,
            Action::SearchScroll(direction) => Event::SearchScroll {
                direction: *direction,
            },
            Action::SearchBackspace => Event::SearchBackspace,
            Action::SearchChar => match key_event.code {
                KeyCode::Char(c) => Event::SearchEnterChar(c),
                _ => return None,
            },
            Action::ToggleLogPanel => Event::ToggleLogPanel,
            Action::ToggleHelpPopup => Event::ToggleHelpPopup,
            Action::ToggleSidebar => Event::ToggleSidebar,
            Action::TogglePinnedTask => Event::TogglePinnedTask,
            Action::ToggleStream(scope) => Event::ToggleStream {
                scope: scope.clone(),
            },
            Action::Up => Event::Up,
            Action::Down => Event::Down,
            Action::ScrollUp => Event::ScrollUp,
            Action::ScrollDown => Event::ScrollDown,
            Action::PageUp => Event::PageUp,
            Action::PageDown => Event::PageDown,
            Action::JumpToLogsTop => Event::JumpToLogsTop,
            Action::JumpToLogsBottom => Event::JumpToLogsBottom,
            Action::ClearLogs => Event::ClearLogs,
            Action::EnterInteractive => Event::EnterInteractive,
        })
    }
}

const fn row(
    keys: &'static [Key],
    when: When,
    action: Action,
    help: Option<&'static str>,
) -> Binding {
    Binding {
        keys,
        when,
        action,
        help,
    }
}

/// The terminal UI's key bindings. Rows are read top to bottom and the first
/// row that matches decides what a key does, so a row for one view or one
/// overlay comes before the keys the task list shares.
const KEYMAP: &[Binding] = &[
    // Ctrl+C stops the run wherever the user is, even with logs selected.
    row(&[Key::Ctrl('c')], When::Anywhere, Action::Interrupt, None),
    row(
        &[Key::Char('c')],
        When::Selection,
        Action::CopySelection,
        Some("Copy logs selection (Only when logs are selected)"),
    ),
    row(
        &[Key::Ctrl('z')],
        When::Pane,
        Action::ExitInteractive,
        Some("Stop interacting with task"),
    ),
    // The pane forwards every key the rows above do not claim to the task.
    row(&[Key::Any], When::Pane, Action::ForwardToTask, None),
    // Esc closes the topmost thing that is open before it leaves the search.
    row(
        &[Key::Esc],
        When::HelpPopupOpen,
        Action::ToggleHelpPopup,
        None,
    ),
    row(
        &[Key::Esc],
        When::LogPanelOpen,
        Action::ToggleLogPanel,
        None,
    ),
    row(
        &[Key::Esc],
        When::Search,
        Action::SearchExit {
            restore_scroll: true,
        },
        Some("Clear filter"),
    ),
    row(
        &[Key::Esc],
        When::SearchLocked,
        Action::SearchExit {
            restore_scroll: false,
        },
        None,
    ),
    // The search box takes characters and the list navigation instead of
    // running the bindings they have in the task list.
    row(&[Key::Enter], When::Search, Action::SearchLock, None),
    row(
        &[Key::Up],
        When::Search,
        Action::SearchScroll(Direction::Up),
        None,
    ),
    row(
        &[Key::Down],
        When::Search,
        Action::SearchScroll(Direction::Down),
        None,
    ),
    row(
        &[Key::Backspace],
        When::Search,
        Action::SearchBackspace,
        None,
    ),
    row(&[Key::Text], When::Search, Action::SearchChar, None),
    row(
        &[Key::Char('l')],
        When::Anywhere,
        Action::ToggleLogPanel,
        Some("Toggle log panel"),
    ),
    row(
        &[Key::Char('m')],
        When::Anywhere,
        Action::ToggleHelpPopup,
        Some("Toggle this help popup"),
    ),
    row(
        &[Key::Up, Key::Char('k')],
        When::Anywhere,
        Action::Up,
        Some("Select previous task"),
    ),
    row(
        &[Key::Down, Key::Char('j')],
        When::Anywhere,
        Action::Down,
        Some("Select next task"),
    ),
    row(
        &[Key::Char('h')],
        When::Anywhere,
        Action::ToggleStream(StreamScope::SelectedTask),
        Some("Show selected task logs full-screen (toggle)"),
    ),
    row(
        &[Key::Char('s')],
        When::Anywhere,
        Action::ToggleStream(StreamScope::All),
        Some("Stream all task logs (toggle)"),
    ),
    row(
        &[Key::Shift('h')],
        When::Anywhere,
        Action::ToggleSidebar,
        Some("Toggle task list"),
    ),
    row(
        &[Key::Char('p')],
        When::Anywhere,
        Action::TogglePinnedTask,
        Some("Toggle pinned task selection"),
    ),
    row(
        &[Key::Char('/')],
        When::TaskList,
        Action::SearchEnter,
        Some("Filter tasks to search term"),
    ),
    row(
        &[Key::Char('/')],
        When::SearchLocked,
        Action::SearchExit {
            restore_scroll: false,
        },
        None,
    ),
    row(
        &[Key::Char('i'), Key::Enter],
        When::Anywhere,
        Action::EnterInteractive,
        Some("Interact with task"),
    ),
    row(
        &[Key::Char('u')],
        When::Anywhere,
        Action::ScrollUp,
        Some("Scroll logs up"),
    ),
    row(
        &[Key::Char('d')],
        When::Anywhere,
        Action::ScrollDown,
        Some("Scroll logs down"),
    ),
    row(
        &[Key::Shift('u'), Key::PageUp],
        When::Anywhere,
        Action::PageUp,
        Some("Page logs up"),
    ),
    row(
        &[Key::Shift('d'), Key::PageDown],
        When::Anywhere,
        Action::PageDown,
        Some("Page logs down"),
    ),
    row(
        &[Key::Shift('c')],
        When::Anywhere,
        Action::ClearLogs,
        Some("Clear logs"),
    ),
    row(
        &[Key::Char('t')],
        When::Anywhere,
        Action::JumpToLogsTop,
        Some("Jump to top of logs"),
    ),
    row(
        &[Key::Char('b')],
        When::Anywhere,
        Action::JumpToLogsBottom,
        Some("Jump to bottom of logs"),
    ),
];

/// The row that claims a key in the given context.
fn binding_for(options: InputOptions<'_>, key_event: KeyEvent) -> Option<&'static Binding> {
    KEYMAP
        .iter()
        .find(|binding| binding.matches(options, key_event))
}

/// The event a key produces in the given context, or `None` when no row
/// claims the key.
pub(crate) fn resolve(options: InputOptions<'_>, key_event: KeyEvent) -> Option<Event> {
    binding_for(options, key_event).and_then(|binding| binding.event(key_event))
}

/// The keybinds popup's lines: every row that has help text, in keymap order,
/// with single-key labels padded into one column.
pub(crate) fn help_lines() -> Vec<String> {
    let rows = KEYMAP
        .iter()
        .filter_map(|binding| {
            binding
                .help
                .map(|help| (binding.keys, binding.label(), help))
        })
        .collect::<Vec<_>>();
    // Pad to the widest single-key label so a long multi-key alias (such as
    // `Shift+d or PageDown`) does not push every other row's description right
    // and clip the popup in narrow terminals.
    let width = rows
        .iter()
        .filter(|(keys, _, _)| keys.len() == 1)
        .map(|(_, label, _)| label.chars().count())
        .max()
        .unwrap_or_default();
    rows.into_iter()
        .map(|(_, label, help)| format!("{label:<width$} - {help}"))
        .collect()
}

/// A footer hint: the keys it advertises and the words after them.
pub(crate) struct Hint {
    keys: &'static [Key],
    text: &'static str,
}

impl Hint {
    const fn new(keys: &'static [Key], text: &'static str) -> Self {
        Self { keys, text }
    }

    /// The hint as a footer shows it, such as `u/d - Scroll logs`.
    pub(crate) fn line(&self) -> String {
        let keys = self
            .keys
            .iter()
            .map(|key| key.label())
            .collect::<Vec<_>>()
            .join("/");
        format!("{keys} - {}", self.text)
    }
}

/// The hints the footers show, written with the same key names as the popup.
pub(crate) mod hints {
    use super::{Hint, Key};

    pub(crate) const EXIT_INTERACTIVE: Hint = Hint::new(&[Key::Ctrl('z')], "Stop interacting");
    pub(crate) const ENTER_INTERACTIVE: Hint = Hint::new(&[Key::Char('i')], "Interact");
    pub(crate) const COPY_SELECTION: Hint =
        Hint::new(&[Key::Char('c')], "Copy to clipboard | Click to unselect");
    pub(crate) const SCROLL_LOGS: Hint =
        Hint::new(&[Key::Char('u'), Key::Char('d')], "Scroll logs");
    pub(crate) const PAGE_LOGS: Hint = Hint::new(&[Key::Shift('u'), Key::Shift('d')], "Page logs");
    pub(crate) const JUMP_LOGS: Hint =
        Hint::new(&[Key::Char('t'), Key::Char('b')], "Jump to top/bottom");
    pub(crate) const TASK_LIST: Hint = Hint::new(&[Key::Shift('h')], "Show task list");
    pub(crate) const SELECT_TASK: Hint = Hint::new(&[Key::Up, Key::Down], "Select");
    pub(crate) const HELP_POPUP: Hint = Hint::new(&[Key::Char('m')], "More binds");
    pub(crate) const SEARCH: Hint = Hint::new(&[Key::Char('/')], "Search");
}

/// Checks that every key a rendered hint names is bound to a TUI action, and
/// returns the events those keys produce.
#[cfg(test)]
pub(super) fn bound_hint_events(hint: &str) -> Vec<Event> {
    hint_key_labels(hint)
        .into_iter()
        .map(|label| {
            let key = hint_key_event(&label);
            hint_contexts()
                .into_iter()
                .filter_map(|options| resolve(options, key))
                .find(|event| !matches!(event, Event::Input { .. }))
                .unwrap_or_else(|| panic!("hint {hint:?} names unbound key {label:?}"))
        })
        .collect()
}

/// The key labels at the start of a hint, such as the `Shift+h` in
/// `Shift+h - Show task list` or the `u/d` in `u/d - Scroll logs`.
#[cfg(test)]
fn hint_key_labels(hint: &str) -> Vec<String> {
    let Some((keys, _)) = hint.split_once(" - ") else {
        return Vec::new();
    };
    let keys = keys.rsplit_once('(').map_or(keys, |(_, keys)| keys);
    keys.split(' ')
        .filter(|token| !token.is_empty() && *token != "or")
        .flat_map(|token| {
            if token == "/" {
                vec![token]
            } else {
                token.split('/').filter(|key| !key.is_empty()).collect()
            }
        })
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
fn hint_key_event(label: &str) -> KeyEvent {
    let (modifiers, code) = match label {
        "ESC" => (KeyModifiers::empty(), KeyCode::Esc),
        "Enter" => (KeyModifiers::empty(), KeyCode::Enter),
        "Backspace" => (KeyModifiers::empty(), KeyCode::Backspace),
        "PageUp" => (KeyModifiers::empty(), KeyCode::PageUp),
        "PageDown" => (KeyModifiers::empty(), KeyCode::PageDown),
        "↑" => (KeyModifiers::empty(), KeyCode::Up),
        "↓" => (KeyModifiers::empty(), KeyCode::Down),
        label => {
            let (modifiers, name) = if let Some(name) = label.strip_prefix("Shift+") {
                (KeyModifiers::SHIFT, name)
            } else if let Some(name) = label
                .strip_prefix("Ctrl-")
                .or_else(|| label.strip_prefix("Ctrl+"))
            {
                (KeyModifiers::CONTROL, name)
            } else {
                (KeyModifiers::empty(), label)
            };
            let mut chars = name.chars();
            let Some(ch) = chars.next() else {
                panic!("hint key label {label:?} is empty");
            };
            assert!(
                chars.next().is_none(),
                "hint key label {label:?} is not one key"
            );
            (
                modifiers,
                super::input::normalize_shift_to_upper_case(KeyCode::Char(ch), &modifiers),
            )
        }
    };
    KeyEvent::new(code, modifiers)
}

/// The focus contexts a hint can be shown in. The terminal pane is last so its
/// forwarding does not count as a binding.
#[cfg(test)]
fn hint_contexts() -> Vec<InputOptions<'static>> {
    fn options(focus: &'static LayoutSections, has_selection: bool) -> InputOptions<'static> {
        InputOptions {
            focus,
            has_selection,
            is_selecting: false,
            is_help_popup_open: false,
            is_log_panel_open: false,
        }
    }

    vec![
        options(task_list(), false),
        options(task_list(), true),
        options(search_locked(), false),
        options(pane(), false),
    ]
}

#[cfg(test)]
fn task_list() -> &'static LayoutSections {
    static TASK_LIST: std::sync::OnceLock<LayoutSections> = std::sync::OnceLock::new();
    TASK_LIST.get_or_init(|| LayoutSections::TaskList)
}

#[cfg(test)]
fn search() -> &'static LayoutSections {
    static SEARCH: std::sync::OnceLock<LayoutSections> = std::sync::OnceLock::new();
    SEARCH.get_or_init(|| LayoutSections::Search {
        previous_selection: String::new(),
        results: search_results(),
    })
}

#[cfg(test)]
fn search_locked() -> &'static LayoutSections {
    static SEARCH_LOCKED: std::sync::OnceLock<LayoutSections> = std::sync::OnceLock::new();
    SEARCH_LOCKED.get_or_init(|| LayoutSections::SearchLocked {
        results: search_results(),
    })
}

#[cfg(test)]
fn pane() -> &'static LayoutSections {
    static PANE: std::sync::OnceLock<LayoutSections> = std::sync::OnceLock::new();
    PANE.get_or_init(|| LayoutSections::Pane)
}

#[cfg(test)]
fn search_results() -> crate::search::SearchResults {
    use crate::search::SearchResults;
    SearchResults::new(std::iter::empty())
}

#[cfg(test)]
mod test {
    use super::*;

    fn options(focus: &'static LayoutSections) -> InputOptions<'static> {
        InputOptions {
            focus,
            has_selection: false,
            is_selecting: false,
            is_help_popup_open: false,
            is_log_panel_open: false,
        }
    }

    fn press(key: Key) -> KeyEvent {
        let (code, modifiers) = match key {
            Key::Char(c) => (KeyCode::Char(c), KeyModifiers::empty()),
            Key::Shift(c) => (KeyCode::Char(c.to_ascii_uppercase()), KeyModifiers::SHIFT),
            Key::Ctrl(c) => (KeyCode::Char(c), KeyModifiers::CONTROL),
            Key::Esc => (KeyCode::Esc, KeyModifiers::empty()),
            Key::Enter => (KeyCode::Enter, KeyModifiers::empty()),
            Key::Backspace => (KeyCode::Backspace, KeyModifiers::empty()),
            Key::Up => (KeyCode::Up, KeyModifiers::empty()),
            Key::Down => (KeyCode::Down, KeyModifiers::empty()),
            Key::PageUp => (KeyCode::PageUp, KeyModifiers::empty()),
            Key::PageDown => (KeyCode::PageDown, KeyModifiers::empty()),
            Key::Text => (KeyCode::Char('x'), KeyModifiers::empty()),
            Key::Any => (KeyCode::Char('x'), KeyModifiers::empty()),
        };
        KeyEvent::new(code, modifiers)
    }

    /// The options that put a row's context in front of the key it binds.
    fn context(when: When) -> InputOptions<'static> {
        let mut options = options(match when {
            When::Pane => pane(),
            When::Search => search(),
            When::SearchLocked => search_locked(),
            When::TaskList
            | When::Anywhere
            | When::HelpPopupOpen
            | When::LogPanelOpen
            | When::Selection => task_list(),
        });
        match when {
            When::HelpPopupOpen => options.is_help_popup_open = true,
            When::LogPanelOpen => options.is_log_panel_open = true,
            When::Selection => options.has_selection = true,
            _ => {}
        }
        options
    }

    fn action(options: InputOptions<'_>, key: Key) -> Option<Action> {
        binding_for(options, press(key)).map(|binding| binding.action.clone())
    }

    #[test]
    fn every_row_is_reached_by_the_keys_it_names() {
        for binding in KEYMAP {
            for key in binding.keys {
                if matches!(key, Key::Any | Key::Text) {
                    continue;
                }
                assert!(
                    key.matches(press(*key)),
                    "{key:?} does not match its own key press"
                );
                assert!(
                    key.matches(hint_key_event(&key.label())),
                    "{key:?} does not match the label it writes"
                );
            }
        }
    }

    #[test]
    fn no_row_hides_another_row_in_its_own_context() {
        for binding in KEYMAP {
            let options = context(binding.when);
            for key in binding.keys {
                let reached = binding_for(options, press(*key));
                let reached = reached
                    .unwrap_or_else(|| panic!("{:?} in {:?} matches no row", key, binding.when));
                assert_eq!(
                    reached.action, binding.action,
                    "{key:?} in {:?} runs another row",
                    binding.when
                );
            }
        }
    }

    #[test]
    fn ctrl_c_interrupts_a_selection_with_the_pane_focused() {
        let mut options = context(When::Pane);
        options.has_selection = true;
        assert_eq!(action(options, Key::Ctrl('c')), Some(Action::Interrupt));
    }

    /// The terminal UI consumes Ctrl+C itself in raw mode, so every platform
    /// gets the interrupt as an app event that reaches the signal handler.
    /// Raising an OS signal here instead would leave Unix with a second path
    /// to the same shutdown.
    #[test]
    fn ctrl_c_reaches_the_app_as_an_interrupt_event() {
        for focus in [task_list(), pane(), search(), search_locked()] {
            let mut options = options(focus);
            options.has_selection = true;
            options.is_help_popup_open = true;
            options.is_log_panel_open = true;
            assert!(
                matches!(
                    resolve(options, press(Key::Ctrl('c'))),
                    Some(Event::Interrupt)
                ),
                "Ctrl+C in the {focus:?} layout should interrupt the run like it does on Windows"
            );
        }
    }

    #[test]
    fn the_pane_forwards_every_key_it_does_not_claim() {
        let mut options = context(When::Pane);
        options.is_help_popup_open = true;
        options.is_log_panel_open = true;
        for key in [
            Key::Esc,
            Key::Char('h'),
            Key::Char('m'),
            Key::Shift('h'),
            Key::Char('/'),
        ] {
            assert_eq!(
                action(options, key),
                Some(Action::ForwardToTask),
                "{key:?} was taken from the task"
            );
        }
        assert_eq!(
            action(options, Key::Ctrl('z')),
            Some(Action::ExitInteractive)
        );
        assert_eq!(action(options, Key::Char('c')), Some(Action::ForwardToTask));

        options.has_selection = true;
        assert_eq!(action(options, Key::Char('c')), Some(Action::CopySelection));
    }

    #[test]
    fn shift_h_toggles_the_task_list_where_h_streams() {
        let options = options(task_list());
        assert_eq!(
            action(options, Key::Shift('h')),
            Some(Action::ToggleSidebar)
        );
        assert_eq!(
            action(options, Key::Char('h')),
            Some(Action::ToggleStream(StreamScope::SelectedTask))
        );
        assert_eq!(
            action(options, Key::Char('s')),
            Some(Action::ToggleStream(StreamScope::All))
        );
    }

    #[test]
    fn the_search_box_takes_characters_and_the_list_keys() {
        let options = options(search());
        assert_eq!(action(options, Key::Char('h')), Some(Action::SearchChar));
        assert_eq!(action(options, Key::Char('m')), Some(Action::SearchChar));
        assert_eq!(action(options, Key::Enter), Some(Action::SearchLock));
        assert_eq!(
            action(options, Key::Up),
            Some(Action::SearchScroll(Direction::Up))
        );
        assert_eq!(
            action(options, Key::Down),
            Some(Action::SearchScroll(Direction::Down))
        );
        assert_eq!(
            action(options, Key::Backspace),
            Some(Action::SearchBackspace)
        );
        assert_eq!(action(options, Key::PageUp), Some(Action::PageUp));
        assert_eq!(action(options, Key::PageDown), Some(Action::PageDown));
    }

    #[test]
    fn esc_closes_the_help_popup_then_the_log_panel_then_the_search() {
        let mut both_open = options(task_list());
        both_open.is_help_popup_open = true;
        both_open.is_log_panel_open = true;
        assert_eq!(action(both_open, Key::Esc), Some(Action::ToggleHelpPopup));

        let mut log_panel_open = options(search());
        log_panel_open.is_log_panel_open = true;
        assert_eq!(
            action(log_panel_open, Key::Esc),
            Some(Action::ToggleLogPanel)
        );

        assert_eq!(
            action(options(search()), Key::Esc),
            Some(Action::SearchExit {
                restore_scroll: true
            })
        );
        assert_eq!(
            action(options(search_locked()), Key::Esc),
            Some(Action::SearchExit {
                restore_scroll: false
            })
        );
        assert_eq!(action(options(task_list()), Key::Esc), None);
    }

    #[test]
    fn slash_enters_and_clears_the_search() {
        assert_eq!(
            action(options(task_list()), Key::Char('/')),
            Some(Action::SearchEnter)
        );
        assert_eq!(
            action(options(search_locked()), Key::Char('/')),
            Some(Action::SearchExit {
                restore_scroll: false
            })
        );
        assert_eq!(
            action(options(search()), Key::Char('/')),
            Some(Action::SearchChar)
        );
    }

    #[test]
    fn the_popup_lists_the_keymap_in_order() {
        let helps = KEYMAP
            .iter()
            .filter_map(|binding| binding.help)
            .collect::<Vec<_>>();
        let lines = help_lines();
        assert_eq!(lines.len(), helps.len());
        for (line, help) in lines.iter().zip(&helps) {
            assert!(line.ends_with(&format!(" - {help}")), "{line}");
        }
    }

    #[test]
    fn the_popup_and_the_footers_name_the_same_keys() {
        assert_eq!(hints::PAGE_LOGS.line(), "Shift+u/Shift+d - Page logs");
        assert_eq!(hints::EXIT_INTERACTIVE.line(), "Ctrl+z - Stop interacting");
        assert!(
            help_lines()
                .iter()
                .any(|line| line.starts_with("Shift+u or PageUp ")
                    && line.ends_with(" - Page logs up")),
            "{:?}",
            help_lines()
        );
    }

    #[test]
    fn hints_name_keys_that_are_bound() {
        for hint in [
            hints::EXIT_INTERACTIVE,
            hints::ENTER_INTERACTIVE,
            hints::COPY_SELECTION,
            hints::SCROLL_LOGS,
            hints::PAGE_LOGS,
            hints::JUMP_LOGS,
            hints::TASK_LIST,
            hints::SELECT_TASK,
            hints::HELP_POPUP,
            hints::SEARCH,
        ] {
            assert!(!bound_hint_events(&hint.line()).is_empty());
        }
    }
}
