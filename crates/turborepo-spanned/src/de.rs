use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    hash::{BuildHasher, Hash},
    marker::PhantomData,
    ops::Range,
    str::FromStr,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextRange {
    start: usize,
    end: usize,
}

impl TextRange {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub fn start(&self) -> usize {
        self.start
    }

    pub fn end(&self) -> usize {
        self.end
    }

    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }
}

impl From<TextRange> for Range<usize> {
    fn from(range: TextRange) -> Self {
        range.start..range.end
    }
}

impl From<Range<usize>> for TextRange {
    fn from(range: Range<usize>) -> Self {
        Self {
            start: range.start,
            end: range.end,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VisitableType(u8);

impl VisitableType {
    pub const NULL: Self = Self(1 << 0);
    pub const BOOL: Self = Self(1 << 1);
    pub const NUMBER: Self = Self(1 << 2);
    pub const STR: Self = Self(1 << 3);
    pub const ARRAY: Self = Self(1 << 4);
    pub const MAP: Self = Self(1 << 5);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn all() -> Self {
        Self(0b111111)
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = Self> {
        [
            Self::NULL,
            Self::BOOL,
            Self::NUMBER,
            Self::STR,
            Self::ARRAY,
            Self::MAP,
        ]
        .into_iter()
        .filter(move |kind| self.0 & kind.0 != 0)
    }
}

impl fmt::Display for VisitableType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("no value");
        }
        for (index, kind) in self.iter().enumerate() {
            if index != 0 {
                f.write_str(", or ")?;
            }
            f.write_str(match kind {
                VisitableType::NULL => "null",
                VisitableType::BOOL => "a boolean",
                VisitableType::NUMBER => "a number",
                VisitableType::STR => "a string",
                VisitableType::ARRAY => "an array",
                VisitableType::MAP => "an object",
                _ => "a value",
            })?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct DeserializationDiagnostic {
    message: String,
    range: Option<TextRange>,
}

impl DeserializationDiagnostic {
    pub fn new(reason: impl fmt::Display) -> Self {
        Self {
            message: reason.to_string(),
            range: None,
        }
    }

    pub fn new_incorrect_type(
        actual_type: VisitableType,
        expected_type: VisitableType,
        range: impl Into<TextRange>,
    ) -> Self {
        Self::new(format!(
            "Incorrect type, expected {expected_type}, but received {actual_type}."
        ))
        .with_range(range)
    }

    pub fn new_incorrect_type_with_name(
        actual_type: VisitableType,
        expected_type: VisitableType,
        name: &str,
        range: impl Into<TextRange>,
    ) -> Self {
        if name.is_empty() {
            return Self::new_incorrect_type(actual_type, expected_type, range);
        }
        Self::new(format!(
            "{name} has an incorrect type, expected {expected_type}, but received {actual_type}."
        ))
        .with_range(range)
    }

    pub fn new_missing_key(
        key_name: &str,
        range: impl Into<TextRange>,
        _required_keys: &[&str],
    ) -> Self {
        Self::new(format!("The key `{key_name}` is missing.")).with_range(range)
    }

    pub fn new_out_of_bound_integer(
        min: impl fmt::Display,
        max: impl fmt::Display,
        range: impl Into<TextRange>,
    ) -> Self {
        Self::new(format!(
            "The number should be an integer between {min} and {max}."
        ))
        .with_range(range)
    }

    pub fn new_unknown_key(
        key_name: &str,
        range: impl Into<TextRange>,
        _allowed_keys: &[&str],
    ) -> Self {
        Self::new(format!("Found an unknown key `{key_name}`.")).with_range(range)
    }

    pub fn new_unknown_value(
        variant_name: &str,
        range: impl Into<TextRange>,
        _allowed_variants: &[&str],
    ) -> Self {
        Self::new(format!("Found an unknown value `{variant_name}`.")).with_range(range)
    }

    pub fn with_range(mut self, span: impl Into<TextRange>) -> Self {
        self.range = Some(span.into());
        self
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn range(&self) -> Option<TextRange> {
        self.range
    }
}

impl fmt::Display for DeserializationDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

pub trait Deserializable: Sized {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self>;
}

pub trait DeserializableValue {
    fn range(&self) -> TextRange;

    fn deserialize<V: DeserializationVisitor>(
        &self,
        visitor: V,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<V::Output>;

    fn visitable_type(&self) -> Option<VisitableType>;

    fn as_str(&self) -> Option<&str> {
        None
    }
}

impl<T: DeserializableValue + ?Sized> DeserializableValue for &T {
    fn range(&self) -> TextRange {
        (*self).range()
    }

    fn deserialize<V: DeserializationVisitor>(
        &self,
        visitor: V,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<V::Output> {
        (*self).deserialize(visitor, name, diagnostics)
    }

    fn visitable_type(&self) -> Option<VisitableType> {
        (*self).visitable_type()
    }

    fn as_str(&self) -> Option<&str> {
        (*self).as_str()
    }
}

pub trait DeserializationVisitor: Sized {
    type Output;
    const EXPECTED_TYPE: VisitableType;

    fn visit_null(
        self,
        range: TextRange,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self::Output> {
        diagnostics.push(DeserializationDiagnostic::new_incorrect_type_with_name(
            VisitableType::NULL,
            Self::EXPECTED_TYPE,
            name,
            range,
        ));
        None
    }

    fn visit_bool(
        self,
        _value: bool,
        range: TextRange,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self::Output> {
        diagnostics.push(DeserializationDiagnostic::new_incorrect_type_with_name(
            VisitableType::BOOL,
            Self::EXPECTED_TYPE,
            name,
            range,
        ));
        None
    }

    fn visit_number(
        self,
        _value: &str,
        range: TextRange,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self::Output> {
        diagnostics.push(DeserializationDiagnostic::new_incorrect_type_with_name(
            VisitableType::NUMBER,
            Self::EXPECTED_TYPE,
            name,
            range,
        ));
        None
    }

    fn visit_str(
        self,
        _value: &str,
        range: TextRange,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self::Output> {
        diagnostics.push(DeserializationDiagnostic::new_incorrect_type_with_name(
            VisitableType::STR,
            Self::EXPECTED_TYPE,
            name,
            range,
        ));
        None
    }

    fn visit_array(
        self,
        _items: impl Iterator<Item = Option<impl DeserializableValue>>,
        range: TextRange,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self::Output> {
        diagnostics.push(DeserializationDiagnostic::new_incorrect_type_with_name(
            VisitableType::ARRAY,
            Self::EXPECTED_TYPE,
            name,
            range,
        ));
        None
    }

    fn visit_map(
        self,
        _members: impl Iterator<
            Item = Option<(impl DeserializableValue, impl DeserializableValue)>,
        >,
        range: TextRange,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self::Output> {
        diagnostics.push(DeserializationDiagnostic::new_incorrect_type_with_name(
            VisitableType::MAP,
            Self::EXPECTED_TYPE,
            name,
            range,
        ));
        None
    }
}

impl Deserializable for () {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        struct Visitor;
        impl DeserializationVisitor for Visitor {
            type Output = ();
            const EXPECTED_TYPE: VisitableType = VisitableType::empty();
        }
        value.deserialize(Visitor, name, diagnostics)
    }
}

impl Deserializable for bool {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        struct Visitor;
        impl DeserializationVisitor for Visitor {
            type Output = bool;
            const EXPECTED_TYPE: VisitableType = VisitableType::BOOL;
            fn visit_bool(
                self,
                value: bool,
                _range: TextRange,
                _name: &str,
                _diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                Some(value)
            }
        }
        value.deserialize(Visitor, name, diagnostics)
    }
}

impl Deserializable for String {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        struct Visitor;
        impl DeserializationVisitor for Visitor {
            type Output = String;
            const EXPECTED_TYPE: VisitableType = VisitableType::STR;
            fn visit_str(
                self,
                value: &str,
                _range: TextRange,
                _name: &str,
                _diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                Some(value.to_owned())
            }
        }
        value.deserialize(Visitor, name, diagnostics)
    }
}

fn deserialize_number<T: FromStr>(
    value: &impl DeserializableValue,
    name: &str,
    diagnostics: &mut Vec<DeserializationDiagnostic>,
    min: &str,
    max: &str,
) -> Option<T> {
    struct Visitor;
    impl DeserializationVisitor for Visitor {
        type Output = String;
        const EXPECTED_TYPE: VisitableType = VisitableType::NUMBER;
        fn visit_number(
            self,
            value: &str,
            _range: TextRange,
            _name: &str,
            _diagnostics: &mut Vec<DeserializationDiagnostic>,
        ) -> Option<Self::Output> {
            Some(value.to_owned())
        }
    }
    let text = value.deserialize(Visitor, name, diagnostics)?;
    match text.parse::<T>() {
        Ok(parsed) => Some(parsed),
        Err(_) => {
            diagnostics.push(DeserializationDiagnostic::new_out_of_bound_integer(
                min,
                max,
                value.range(),
            ));
            None
        }
    }
}

macro_rules! impl_integer {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Deserializable for $ty {
                fn deserialize(
                    value: &impl DeserializableValue,
                    name: &str,
                    diagnostics: &mut Vec<DeserializationDiagnostic>,
                ) -> Option<Self> {
                    deserialize_number::<Self>(
                        value,
                        name,
                        diagnostics,
                        &Self::MIN.to_string(),
                        &Self::MAX.to_string(),
                    )
                }
            }
        )*
    };
}

impl_integer!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);

impl Deserializable for f32 {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        deserialize_number::<Self>(value, name, diagnostics, "f32::MIN", "f32::MAX")
    }
}

impl Deserializable for f64 {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        deserialize_number::<Self>(value, name, diagnostics, "f64::MIN", "f64::MAX")
    }
}

impl<T: Deserializable> Deserializable for Option<T> {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        T::deserialize(value, name, diagnostics).map(Some)
    }
}

impl<T: Deserializable> Deserializable for Vec<T> {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        struct Visitor<T>(PhantomData<T>);
        impl<T: DeserializableMarker> DeserializationVisitor for Visitor<T> {
            type Output = Vec<T>;
            const EXPECTED_TYPE: VisitableType = VisitableType::ARRAY;
            fn visit_array(
                self,
                values: impl Iterator<Item = Option<impl DeserializableValue>>,
                _range: TextRange,
                _name: &str,
                diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                Some(
                    values
                        .filter_map(|value| T::deserialize(&value?, "", diagnostics))
                        .collect(),
                )
            }
        }
        value.deserialize(Visitor(PhantomData), name, diagnostics)
    }
}

trait DeserializableMarker: Deserializable {}
impl<T: Deserializable> DeserializableMarker for T {}

impl<K: Ord + Deserializable, V: Deserializable> Deserializable for BTreeMap<K, V> {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        struct Visitor<K, V>(PhantomData<(K, V)>);
        impl<K: Ord + Deserializable, V: Deserializable> DeserializationVisitor for Visitor<K, V> {
            type Output = BTreeMap<K, V>;
            const EXPECTED_TYPE: VisitableType = VisitableType::MAP;
            fn visit_map(
                self,
                members: impl Iterator<
                    Item = Option<(impl DeserializableValue, impl DeserializableValue)>,
                >,
                _range: TextRange,
                _name: &str,
                diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                let mut result = Self::Output::default();
                for (key, value) in members.flatten() {
                    let key = K::deserialize(&key, "", diagnostics);
                    let value = V::deserialize(&value, "", diagnostics);
                    if let (Some(key), Some(value)) = (key, value) {
                        result.insert(key, value);
                    }
                }
                Some(result)
            }
        }
        value.deserialize(Visitor(PhantomData), name, diagnostics)
    }
}

impl<K: Hash + Eq + Deserializable, V: Deserializable, S: Default + BuildHasher> Deserializable
    for HashMap<K, V, S>
{
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        struct Visitor<K, V, S>(PhantomData<(K, V, S)>);
        impl<K: Hash + Eq + Deserializable, V: Deserializable, S: Default + BuildHasher>
            DeserializationVisitor for Visitor<K, V, S>
        {
            type Output = HashMap<K, V, S>;
            const EXPECTED_TYPE: VisitableType = VisitableType::MAP;
            fn visit_map(
                self,
                members: impl Iterator<
                    Item = Option<(impl DeserializableValue, impl DeserializableValue)>,
                >,
                _range: TextRange,
                _name: &str,
                diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                let mut result = Self::Output::default();
                for (key, value) in members.flatten() {
                    let key = K::deserialize(&key, "", diagnostics);
                    let value = V::deserialize(&value, "", diagnostics);
                    if let (Some(key), Some(value)) = (key, value) {
                        result.insert(key, value);
                    }
                }
                Some(result)
            }
        }
        value.deserialize(Visitor(PhantomData), name, diagnostics)
    }
}

impl Deserializable for serde_json::Value {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        struct Visitor;
        impl DeserializationVisitor for Visitor {
            type Output = serde_json::Value;
            const EXPECTED_TYPE: VisitableType = VisitableType::all();
            fn visit_null(
                self,
                _range: TextRange,
                _name: &str,
                _diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                Some(serde_json::Value::Null)
            }
            fn visit_bool(
                self,
                value: bool,
                _range: TextRange,
                _name: &str,
                _diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                Some(serde_json::Value::Bool(value))
            }
            fn visit_number(
                self,
                value: &str,
                _range: TextRange,
                _name: &str,
                diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                match serde_json::from_str(value) {
                    Ok(number) => Some(serde_json::Value::Number(number)),
                    Err(error) => {
                        diagnostics.push(DeserializationDiagnostic::new(error));
                        None
                    }
                }
            }
            fn visit_str(
                self,
                value: &str,
                _range: TextRange,
                _name: &str,
                _diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                Some(serde_json::Value::String(value.to_owned()))
            }
            fn visit_array(
                self,
                values: impl Iterator<Item = Option<impl DeserializableValue>>,
                _range: TextRange,
                _name: &str,
                diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                Some(serde_json::Value::Array(
                    values
                        .filter_map(|value| {
                            <serde_json::Value as Deserializable>::deserialize(
                                &value?,
                                "",
                                diagnostics,
                            )
                        })
                        .collect(),
                ))
            }
            fn visit_map(
                self,
                members: impl Iterator<
                    Item = Option<(impl DeserializableValue, impl DeserializableValue)>,
                >,
                _range: TextRange,
                _name: &str,
                diagnostics: &mut Vec<DeserializationDiagnostic>,
            ) -> Option<Self::Output> {
                let mut map = serde_json::Map::new();
                for (key, value) in members.flatten() {
                    let key = String::deserialize(&key, "", diagnostics)?;
                    let value = <serde_json::Value as Deserializable>::deserialize(&value, &key, diagnostics)?;
                    map.insert(key, value);
                }
                Some(serde_json::Value::Object(map))
            }
        }
        value.deserialize(Visitor, name, diagnostics)
    }
}
