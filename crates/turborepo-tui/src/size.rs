use super::{PANE_LEFT_PADDING_WITH_SIDEBAR, table::width_hint};

const PANE_SIZE_RATIO: f32 = 3.0 / 4.0;

#[derive(Debug, Clone, Copy)]
pub(crate) struct SizeInfo {
    task_width_hint: u16,
    rows: u16,
    cols: u16,
}

impl SizeInfo {
    pub(crate) fn new<'a>(rows: u16, cols: u16, tasks: impl Iterator<Item = &'a str>) -> Self {
        let task_width_hint = width_hint(tasks);
        Self {
            rows,
            cols,
            task_width_hint,
        }
    }

    pub(crate) fn resize(&mut self, rows: u16, cols: u16) {
        self.rows = rows;
        self.cols = cols;
    }

    pub(crate) fn pane_rows(&self) -> u16 {
        self.rows
            // Account for header and footer in layout
            .saturating_sub(2)
            // Always allocate at least one row as the terminal backend requires
            // a non-zero render area.
            .max(1)
    }

    pub(crate) fn task_list_width(&self) -> u16 {
        self.cols.saturating_sub(self.rendered_pane_cols())
    }

    /// Number of task rows visible in the task list, accounting for the
    /// header row and the two key-bind footer rows rendered by the table.
    pub(crate) fn task_list_visible_task_rows(&self) -> u16 {
        self.rows.saturating_sub(3)
    }

    pub(crate) fn pane_cols_with_sidebar(&self, has_sidebar: bool) -> u16 {
        if has_sidebar {
            // Want to maximize pane width
            let ratio_pane_width = (f32::from(self.cols) * PANE_SIZE_RATIO) as u16;
            let full_task_width = self.cols.saturating_sub(self.task_width_hint);
            full_task_width
                .max(ratio_pane_width)
                // Account for the task list border and the spacer before pane content.
                .saturating_sub(1 + PANE_LEFT_PADDING_WITH_SIDEBAR)
        } else {
            // When sidebar is hidden, pane takes full width minus border
            self.cols.saturating_sub(1)
        }
    }

    pub(crate) fn rendered_pane_cols(&self) -> u16 {
        self.rendered_pane_cols_with_sidebar(true)
    }

    pub(crate) fn rendered_pane_cols_with_sidebar(&self, has_sidebar: bool) -> u16 {
        self.pane_cols_with_sidebar(has_sidebar)
            .saturating_add(if has_sidebar {
                PANE_LEFT_PADDING_WITH_SIDEBAR
            } else {
                0
            })
    }

    pub(crate) fn pane_left_padding_with_sidebar(&self, has_sidebar: bool) -> u16 {
        if has_sidebar {
            PANE_LEFT_PADDING_WITH_SIDEBAR
        } else {
            0
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_rendered_pane_includes_left_padding_when_sidebar_visible() {
        let size = SizeInfo::new(20, 100, ["app-a#dev"].into_iter());

        assert_eq!(
            size.rendered_pane_cols(),
            size.pane_cols_with_sidebar(true) + 1
        );
        assert_eq!(size.task_list_width() + size.rendered_pane_cols(), 100);
    }

    #[test]
    fn test_rendered_pane_has_no_padding_when_sidebar_hidden() {
        let size = SizeInfo::new(20, 100, ["app-a#dev"].into_iter());

        assert_eq!(
            size.rendered_pane_cols_with_sidebar(false),
            size.pane_cols_with_sidebar(false)
        );
        assert_eq!(size.pane_left_padding_with_sidebar(false), 0);
    }
}
