use std::path::Path;

/// Reads the file at `path`: a read whose path is a parameter.
pub fn load(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// The schema every caller validates against.
pub fn schema() -> String {
    load(&Path::new("schemas").join("job.json"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/loader")
    }

    fn fixture(name: &str) -> String {
        load(&fixtures().join(name))
    }

    #[test]
    fn loads_a_shared_fixture() {
        assert_eq!(fixture("one.txt"), "one\n");
    }

    #[test]
    fn loads_a_file_of_the_package() {
        assert_eq!(load(Path::new("testdata/local.txt")), "local\n");
    }
}
