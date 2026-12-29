#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;

pub(crate) struct Rng {
    state: u64,
}

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self {
            state: seed.wrapping_add(0x9E37_79B9_7F4A_7C15),
        }
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() % bound as u64) as usize
        }
    }

    pub(crate) fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 0
    }
}

pub(crate) fn env_count(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|&count| count > 0)
        .unwrap_or(default)
}

pub(crate) fn replay_input(name: &str) -> Option<String> {
    let path = PathBuf::from(std::env::var(name).ok()?);
    match std::fs::read_to_string(&path) {
        Ok(input) => Some(input),
        Err(error) => panic!("unable to read replay file {}: {error}", path.display()),
    }
}

pub(crate) fn save_failure(name: &str, input: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("target")
        .join("lockfile-differential");
    std::fs::create_dir_all(&dir)
        .unwrap_or_else(|error| panic!("unable to create {}: {error}", dir.display()));
    let path = dir.join(name);
    std::fs::write(&path, input)
        .unwrap_or_else(|error| panic!("unable to write {}: {error}", path.display()));
    path
}

pub(crate) fn shrink<T: Clone + PartialEq>(
    mut case: T,
    mut candidates: impl FnMut(&T) -> Vec<T>,
    mut fails: impl FnMut(&T) -> bool,
) -> T {
    for _ in 0..256 {
        let Some(next) = candidates(&case)
            .into_iter()
            .find(|candidate| candidate != &case && fails(candidate))
        else {
            break;
        };
        case = next;
    }
    case
}
