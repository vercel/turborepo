pub(crate) fn location_ups(ups: u32) -> u32 {
    ups.saturating_sub(1)
}

pub(crate) fn test_cwd(path: &str) -> Option<&str> {
    path.ends_with("_test.go")
        .then(|| path.rsplit_once('/').map_or("", |x| x.0))
}
