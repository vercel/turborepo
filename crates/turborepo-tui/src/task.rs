use std::collections::BTreeMap;

use super::{
    Error, TerminalOutput,
    event::{OutputLogs, TaskResult},
};

/// Where a task is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Planned,
    Running,
    Finished { result: TaskResult },
}

impl TaskState {
    pub fn result(self) -> Option<TaskResult> {
        match self {
            TaskState::Planned | TaskState::Running => None,
            TaskState::Finished { result } => Some(result),
        }
    }
}

/// How the task list groups finished tasks: failures first, then successes,
/// then cache hits.
fn finished_rank(result: TaskResult) -> u8 {
    match result {
        TaskResult::Failure => 0,
        TaskResult::Success => 1,
        TaskResult::CacheHit => 2,
    }
}

/// One task's lifecycle, its terminal output, and how much of that output the
/// stream sink has already received.
pub struct TaskEntry<W> {
    state: TaskState,
    /// Stamped when the task starts or finishes. Running tasks are listed in
    /// the order they started and finished ones in the order they finished.
    order: u64,
    output: TerminalOutput<W>,
    replayed: usize,
}

impl<W> TaskEntry<W> {
    fn new(rows: u16, cols: u16, scrollback_len: u64) -> Result<Self, Error> {
        Ok(Self {
            state: TaskState::Planned,
            order: 0,
            output: TerminalOutput::new(rows, cols, None, scrollback_len)?,
            replayed: 0,
        })
    }

    pub fn state(&self) -> TaskState {
        self.state
    }

    pub fn result(&self) -> Option<TaskResult> {
        self.state.result()
    }

    pub fn output(&self) -> &TerminalOutput<W> {
        &self.output
    }

    pub fn output_mut(&mut self) -> &mut TerminalOutput<W> {
        &mut self.output
    }

    /// Bytes of `output` a previous TUI to stream excursion already emitted to
    /// the sink, so a repeat excursion backfills only what is new.
    pub fn replayed(&self) -> usize {
        self.replayed
    }

    pub fn set_replayed(&mut self, replayed: usize) {
        self.replayed = replayed;
    }
}

/// Every task the run has, one entry per task.
pub struct Tasks<W> {
    entries: BTreeMap<String, TaskEntry<W>>,
    next_order: u64,
    scrollback_len: u64,
}

impl<W> Tasks<W> {
    pub fn new(
        rows: u16,
        cols: u16,
        names: Vec<String>,
        scrollback_len: u64,
    ) -> Result<Self, Error> {
        let mut tasks = Self {
            entries: BTreeMap::new(),
            next_order: 0,
            scrollback_len,
        };
        tasks.replace(names, rows, cols)?;
        Ok(tasks)
    }

    /// Replace the task list, keeping the terminal output of tasks that are
    /// still in it. Every task starts as planned: this is the list a watch run
    /// hands over before it spawns its tasks.
    pub fn replace(&mut self, mut names: Vec<String>, rows: u16, cols: u16) -> Result<(), Error> {
        let scrollback_len = self.scrollback_len;
        names.sort_unstable();
        names.dedup();
        let mut new_entries = Vec::new();
        for name in &names {
            if !self.entries.contains_key(name) {
                new_entries.push((name.clone(), TaskEntry::new(rows, cols, scrollback_len)?));
            }
        }
        self.entries
            .retain(|name, _| names.binary_search(name).is_ok());
        for (name, entry) in new_entries {
            self.entries.insert(name, entry);
        }
        for entry in self.entries.values_mut() {
            entry.state = TaskState::Planned;
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    pub fn get(&self, name: &str) -> Option<&TaskEntry<W>> {
        self.entries.get(name)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut TaskEntry<W>> {
        self.entries.get_mut(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &TaskEntry<W>)> {
        self.entries
            .iter()
            .map(|(name, entry)| (name.as_str(), entry))
    }

    /// The list in the order the terminal UI shows it: running tasks in the
    /// order they started, then planned tasks by name, then finished tasks by
    /// result and finish order.
    pub fn displayed(&self) -> impl DoubleEndedIterator<Item = (&str, TaskState)> + '_ {
        let mut running: Vec<(u64, &str)> = Vec::new();
        let mut planned: Vec<&str> = Vec::new();
        let mut finished: Vec<(u8, u64, TaskResult, &str)> = Vec::new();
        for (name, entry) in &self.entries {
            match entry.state {
                TaskState::Planned => planned.push(name.as_str()),
                TaskState::Running => running.push((entry.order, name.as_str())),
                TaskState::Finished { result } => {
                    finished.push((finished_rank(result), entry.order, result, name.as_str()));
                }
            }
        }
        running.sort_unstable();
        finished.sort_unstable_by_key(|(rank, order, ..)| (*rank, *order));

        let mut rows = Vec::with_capacity(self.entries.len());
        rows.extend(
            running
                .into_iter()
                .map(|(_, name)| (name, TaskState::Running)),
        );
        rows.extend(planned.into_iter().map(|name| (name, TaskState::Planned)));
        rows.extend(
            finished
                .into_iter()
                .map(|(_, _, result, name)| (name, TaskState::Finished { result })),
        );
        rows.into_iter()
    }

    pub fn names_in_displayed_order(&self) -> impl DoubleEndedIterator<Item = &str> + '_ {
        self.displayed().map(|(name, _)| name)
    }

    pub fn name_at(&self, index: usize) -> Result<&str, Error> {
        self.names_in_displayed_order()
            .nth(index)
            .ok_or_else(|| Error::TaskNotFoundIndex {
                index,
                len: self.len(),
            })
    }

    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.names_in_displayed_order()
            .position(|task| task == name)
    }

    /// Mark the task as running. A finished task runs again, as it does when a
    /// watch run starts a task that completed in an earlier run, and a task
    /// that is already running keeps its place: a watch run can send
    /// `StartTask` for a task that has not stopped yet.
    pub fn start(&mut self, name: &str, output_logs: OutputLogs) -> Result<(), Error> {
        let order = self.stamp();
        let entry = self.entry_mut(name)?;
        if entry.state != TaskState::Running {
            entry.state = TaskState::Running;
            entry.order = order;
        }
        entry.output.output_logs = Some(output_logs);
        Ok(())
    }

    /// Mark the task as finished. A cache hit finishes without ever running.
    pub fn finish(&mut self, name: &str, result: TaskResult) -> Result<(), Error> {
        let order = self.stamp();
        let entry = self.entry_mut(name)?;
        entry.state = TaskState::Finished { result };
        entry.order = order;
        entry.output.task_result = Some(result);
        Ok(())
    }

    /// Move the named tasks back to planned, adding the ones the list does not
    /// have: watch mode can restart a task that did not exist before.
    pub fn restart<'a>(
        &mut self,
        names: impl Iterator<Item = &'a str>,
        rows: u16,
        cols: u16,
    ) -> Result<(), Error> {
        let scrollback_len = self.scrollback_len;
        for name in names {
            match self.entries.get_mut(name) {
                Some(entry) => entry.state = TaskState::Planned,
                None => {
                    self.entries
                        .insert(name.to_owned(), TaskEntry::new(rows, cols, scrollback_len)?);
                }
            }
        }
        Ok(())
    }

    /// Tasks whose output the terminal prints on exit, in the order it prints
    /// them: what finished first, then what is still running, then the
    /// failures, which most likely carry what the user wants to read.
    pub fn started_names(&self) -> Vec<String> {
        let mut passed = Vec::new();
        let mut running = Vec::new();
        let mut failed = Vec::new();
        for (name, state) in self.displayed() {
            match state {
                TaskState::Planned => {}
                TaskState::Running => running.push(name.to_owned()),
                TaskState::Finished {
                    result: TaskResult::Failure,
                } => failed.push(name.to_owned()),
                TaskState::Finished { .. } => passed.push(name.to_owned()),
            }
        }
        passed.into_iter().chain(running).chain(failed).collect()
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.entries
            .values_mut()
            .for_each(|entry| entry.output.resize(rows, cols));
    }

    fn entry_mut(&mut self, name: &str) -> Result<&mut TaskEntry<W>, Error> {
        self.entries
            .get_mut(name)
            .ok_or_else(|| Error::TaskNotFound {
                name: name.to_owned(),
            })
    }

    fn stamp(&mut self) -> u64 {
        let order = self.next_order;
        self.next_order += 1;
        order
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn tasks(names: &[&str]) -> Tasks<()> {
        Tasks::new(
            10,
            80,
            names.iter().map(|name| (*name).to_owned()).collect(),
            2048,
        )
        .expect("failed to create tasks")
    }

    fn displayed(tasks: &Tasks<()>) -> Vec<&str> {
        tasks.names_in_displayed_order().collect()
    }

    #[test]
    fn planned_tasks_are_listed_by_name() {
        let tasks = tasks(&["c", "a", "b"]);

        assert_eq!(displayed(&tasks), ["a", "b", "c"]);
    }

    #[test]
    fn running_tasks_precede_planned_tasks_in_start_order() {
        let mut tasks = tasks(&["a", "b", "c"]);
        tasks.start("c", OutputLogs::Full).unwrap();
        tasks.start("a", OutputLogs::Full).unwrap();

        assert_eq!(displayed(&tasks), ["c", "a", "b"]);
    }

    #[test]
    fn finished_tasks_follow_planned_tasks_by_result_and_finish_order() {
        let mut tasks = tasks(&["a", "b", "c", "d", "e", "f"]);
        tasks.finish("a", TaskResult::Success).unwrap();
        tasks.finish("b", TaskResult::Failure).unwrap();
        tasks.finish("c", TaskResult::CacheHit).unwrap();
        tasks.finish("d", TaskResult::Failure).unwrap();
        tasks.finish("e", TaskResult::Success).unwrap();
        tasks.finish("f", TaskResult::CacheHit).unwrap();

        assert_eq!(displayed(&tasks), ["b", "d", "a", "e", "c", "f"]);
    }

    #[test]
    fn a_running_task_that_starts_again_keeps_its_place() {
        let mut tasks = tasks(&["a", "b", "c"]);
        tasks.start("a", OutputLogs::Full).unwrap();
        tasks.start("c", OutputLogs::Full).unwrap();

        tasks.start("a", OutputLogs::Full).unwrap();

        assert_eq!(displayed(&tasks), ["a", "c", "b"]);
    }

    #[test]
    fn a_finished_task_that_starts_again_returns_to_the_top() {
        let mut tasks = tasks(&["a", "b"]);
        tasks.start("a", OutputLogs::Full).unwrap();
        tasks.finish("a", TaskResult::Success).unwrap();
        assert_eq!(displayed(&tasks), ["b", "a"]);

        tasks.start("a", OutputLogs::Full).unwrap();

        assert_eq!(displayed(&tasks), ["a", "b"]);
        assert_eq!(tasks.get("a").unwrap().state(), TaskState::Running);
    }

    #[test]
    fn restarting_returns_tasks_to_planned_and_adds_unknown_ones() {
        let mut tasks = tasks(&["a", "b"]);
        tasks.start("a", OutputLogs::Full).unwrap();
        tasks.finish("b", TaskResult::Success).unwrap();

        tasks.restart(["a", "b", "c"].into_iter(), 10, 80).unwrap();

        assert_eq!(tasks.len(), 3);
        assert_eq!(displayed(&tasks), ["a", "b", "c"]);
        assert_eq!(tasks.get("c").unwrap().state(), TaskState::Planned);
    }

    #[test]
    fn replacing_the_task_list_keeps_only_its_tasks_and_restarts_them() {
        let mut tasks = tasks(&["a", "b"]);
        tasks.start("a", OutputLogs::Full).unwrap();
        tasks.finish("b", TaskResult::Success).unwrap();

        tasks.replace(vec!["b".into(), "c".into()], 10, 80).unwrap();

        assert_eq!(displayed(&tasks), ["b", "c"]);
        assert_eq!(tasks.get("b").unwrap().state(), TaskState::Planned);
    }

    #[test]
    fn started_names_print_successes_then_running_then_failures() {
        let mut tasks = tasks(&["a", "b", "c", "d"]);
        tasks.start("a", OutputLogs::Full).unwrap();
        tasks.finish("a", TaskResult::Success).unwrap();
        tasks.start("b", OutputLogs::Full).unwrap();
        tasks.finish("b", TaskResult::Failure).unwrap();
        tasks.start("c", OutputLogs::Full).unwrap();
        tasks.finish("c", TaskResult::CacheHit).unwrap();
        tasks.start("d", OutputLogs::Full).unwrap();

        assert_eq!(tasks.started_names(), ["a", "c", "d", "b"]);
    }

    #[test]
    fn unknown_tasks_are_reported_not_created() {
        let mut tasks = tasks(&["a"]);

        assert!(matches!(
            tasks.start("missing", OutputLogs::Full),
            Err(Error::TaskNotFound { .. })
        ));
        assert!(matches!(
            tasks.finish("missing", TaskResult::Success),
            Err(Error::TaskNotFound { .. })
        ));
        assert!(!tasks.contains("missing"));
    }

    #[test]
    fn name_at_errors_past_the_end_of_the_list() {
        let tasks = tasks(&["a", "b"]);

        assert_eq!(tasks.name_at(1).unwrap(), "b");
        assert!(tasks.name_at(2).is_err());
        assert_eq!(tasks.index_of("b"), Some(1));
        assert_eq!(tasks.index_of("missing"), None);
    }
}
