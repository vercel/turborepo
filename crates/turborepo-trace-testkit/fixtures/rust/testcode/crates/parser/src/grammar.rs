pub fn count(src: &str) -> usize {
    src.split_whitespace().count()
}

#[cfg(test)]
mod tests;
