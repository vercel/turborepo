//! Built-in adapter identifiers and their lock spellings.

use std::fmt;

/// The adapters `turborepo-setup` resolves and provisions tools for, spelled
/// as `turbo.lock` records them. Unknown identifiers stay strings in the lock
/// document and are rejected by the activation or execution policy that owns
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AdapterId {
    Node,
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Rust,
    Rustup,
    Uv,
    Python,
    Go,
    Artifact,
}

impl AdapterId {
    pub const ALL: [Self; 11] = [
        Self::Node,
        Self::Npm,
        Self::Pnpm,
        Self::Yarn,
        Self::Bun,
        Self::Rust,
        Self::Rustup,
        Self::Uv,
        Self::Python,
        Self::Go,
        Self::Artifact,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Bun => "bun",
            Self::Rust => "rust",
            Self::Rustup => "rustup",
            Self::Uv => "uv",
            Self::Python => "python",
            Self::Go => "go",
            Self::Artifact => "artifact",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "node" => Some(Self::Node),
            "npm" => Some(Self::Npm),
            "pnpm" => Some(Self::Pnpm),
            "yarn" => Some(Self::Yarn),
            "bun" => Some(Self::Bun),
            "rust" => Some(Self::Rust),
            "rustup" => Some(Self::Rustup),
            "uv" => Some(Self::Uv),
            "python" => Some(Self::Python),
            "go" => Some(Self::Go),
            "artifact" => Some(Self::Artifact),
            _ => None,
        }
    }
}

impl fmt::Display for AdapterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_round_trip_the_lock_values() {
        for id in AdapterId::ALL {
            assert_eq!(AdapterId::parse(id.as_str()), Some(id));
            assert_eq!(id.to_string(), id.as_str());
        }
        assert_eq!(AdapterId::parse("future"), None);
    }
}
