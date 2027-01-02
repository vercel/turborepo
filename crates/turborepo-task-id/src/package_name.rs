use std::fmt;

use serde::Serialize;

pub const ROOT_PKG_NAME: &str = "//";

#[derive(Debug, Clone, Hash, Eq, PartialEq, Ord, PartialOrd)]
pub enum PackageName {
    Root,
    Other(String),
}

impl Serialize for PackageName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            PackageName::Root => serializer.serialize_str(ROOT_PKG_NAME),
            PackageName::Other(other) => serializer.serialize_str(other),
        }
    }
}

impl PackageName {
    pub fn as_str(&self) -> &str {
        match self {
            PackageName::Root => ROOT_PKG_NAME,
            PackageName::Other(name) => name,
        }
    }
}

impl fmt::Display for PackageName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PackageName::Root => f.write_str("//"),
            PackageName::Other(other) => f.write_str(other),
        }
    }
}

impl From<String> for PackageName {
    fn from(value: String) -> Self {
        match value == "//" {
            true => Self::Root,
            false => Self::Other(value),
        }
    }
}

impl<'a> From<&'a str> for PackageName {
    fn from(value: &'a str) -> Self {
        Self::from(value.to_string())
    }
}

impl AsRef<str> for PackageName {
    fn as_ref(&self) -> &str {
        match self {
            PackageName::Root => "//",
            PackageName::Other(package) => package,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn package_name_spelling_and_serde_are_stable() {
        assert_eq!(ROOT_PKG_NAME, "//");
        assert_eq!(PackageName::Root.as_str(), "//");
        assert_eq!(PackageName::Root.to_string(), "//");
        assert_eq!(PackageName::from("//"), PackageName::Root);
        assert_eq!(PackageName::from(String::from("//")), PackageName::Root);
        assert_eq!(AsRef::<str>::as_ref(&PackageName::Root), "//");
        assert_eq!(
            serde_json::to_value(PackageName::Root).ok(),
            Some(serde_json::json!("//"))
        );

        for name in ["web", "@scope/foo", "example.com/api", "//sub", "///"] {
            let pkg = PackageName::from(name);
            assert_eq!(pkg, PackageName::Other(name.to_string()));
            assert_eq!(pkg.to_string(), name);
            assert_eq!(pkg.as_str(), name);
            assert_eq!(AsRef::<str>::as_ref(&pkg), name);
            assert!(PackageName::Root < pkg);
            assert_eq!(
                serde_json::to_value(&pkg).ok(),
                Some(serde_json::json!(name))
            );
        }
    }
}
