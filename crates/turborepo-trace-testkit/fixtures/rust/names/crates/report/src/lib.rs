use std::path::Path;

/// Renders the report template in `dir`.
pub fn render(dir: &Path) -> String {
    loader::load(&dir.join("report.txt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_template() {
        assert_eq!(render(Path::new("templates")), "report\n");
    }
}
