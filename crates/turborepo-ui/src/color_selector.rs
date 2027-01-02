use std::{
    collections::HashMap,
    sync::{Arc, OnceLock, RwLock},
};

use console::{Style, StyledObject};

static COLORS: OnceLock<[Style; 5]> = OnceLock::new();

pub(crate) fn get_terminal_package_colors() -> &'static [Style; 5] {
    COLORS.get_or_init(|| {
        [
            Style::new().cyan(),
            Style::new().magenta(),
            Style::new().green(),
            Style::new().yellow(),
            Style::new().blue(),
        ]
    })
}

/// Selects colors for tasks and caches accordingly.
/// Shared between tasks so allows for concurrent access.
#[derive(Default)]
pub(crate) struct ColorSelector {
    inner: Arc<RwLock<ColorSelectorInner>>,
}

#[derive(Default)]
struct ColorSelectorInner {
    idx: usize,
    cache: HashMap<String, &'static Style>,
}

impl ColorSelector {
    #[allow(clippy::let_and_return)]
    pub(crate) fn color_for_key(&self, key: &str) -> &'static Style {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(style) = inner.color(key) {
            return style;
        }
        drop(inner);

        let color = {
            self.inner
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert_color(key.to_string())
        };

        color
    }

    pub(crate) fn prefix_with_color(&self, cache_key: &str, prefix: &str) -> StyledObject<String> {
        if prefix.is_empty() {
            return Style::new().apply_to(String::new());
        }

        let style = self.color_for_key(cache_key);
        style.apply_to(format!("{prefix}: "))
    }
}

impl ColorSelectorInner {
    fn color(&self, key: &str) -> Option<&'static Style> {
        self.cache.get(key).copied()
    }

    fn insert_color(&mut self, key: String) -> &'static Style {
        let colors = get_terminal_package_colors();
        let chosen_color = &colors[self.idx % colors.len()];
        self.cache.entry(key).or_insert_with(|| {
            self.idx += 1;
            chosen_color
        })
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::{ColorSelector, get_terminal_package_colors};

    #[test]
    fn assigns_stable_distinct_colors_wraps_and_formats_prefixes() {
        let selector = ColorSelector::default();
        let palette_len = get_terminal_package_colors().len();
        let keys: Vec<String> = (0..=palette_len).map(|i| format!("task-{i}")).collect();
        let assigned: Vec<_> = keys.iter().map(|k| selector.color_for_key(k)).collect();

        for (key, &color) in keys.iter().zip(&assigned) {
            assert_eq!(selector.color_for_key(key), color, "key {key} is stable");
        }
        for i in 0..palette_len {
            for j in (i + 1)..palette_len {
                assert_ne!(assigned[i], assigned[j], "first {palette_len} keys differ");
            }
        }
        assert_eq!(
            assigned[0], assigned[palette_len],
            "color assignment wraps after palette exhaustion"
        );

        let colored = selector.prefix_with_color("task-0", "app:build");
        assert_eq!(
            colored.clone().force_styling(false).to_string(),
            "app:build: "
        );
        assert_eq!(
            colored.force_styling(true).to_string(),
            assigned[0]
                .apply_to("app:build: ")
                .force_styling(true)
                .to_string()
        );

        let empty = selector.prefix_with_color("task-0", "");
        assert_eq!(empty.clone().force_styling(true).to_string(), "");
        assert_eq!(empty.force_styling(false).to_string(), "");
    }

    #[test]
    fn multithreaded_selector_keeps_assignments_stable() {
        let selector = ColorSelector::default();
        let (c1, c2) = thread::scope(|s| {
            let t1 = s.spawn(|| {
                let color = selector.color_for_key("key1");
                assert_eq!(color, selector.color_for_key("key1"));
                color
            });
            let t2 = s.spawn(|| {
                let color = selector.color_for_key("key2");
                assert_eq!(color, selector.color_for_key("key2"));
                color
            });
            let t3 = s.spawn(|| {
                let color1 = selector.color_for_key("key1");
                let color2 = selector.color_for_key("key2");
                assert_eq!(color1, selector.color_for_key("key1"));
                assert_eq!(color2, selector.color_for_key("key2"));
                assert_ne!(color1, color2);
            });
            t3.join().unwrap();
            (t1.join().unwrap(), t2.join().unwrap())
        });
        assert_ne!(c1, c2);
        assert_eq!(selector.color_for_key("key1"), c1);
        assert_eq!(selector.color_for_key("key2"), c2);
        // Only two slots were consumed, so a third distinct key gets a third color.
        let c3 = selector.color_for_key("key3");
        assert_ne!(c3, c1);
        assert_ne!(c3, c2);
    }
}
