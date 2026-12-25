//! The values of a model, and what a user writes to make them: [`Value`], [`Label`]
//! and [`View`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// A value of a model. The kinds are the ones of [Quint](https://quint-lang.org).
///
/// Most values come from a Rust value with [`Value::from`]: integers,
/// booleans, strings, a `BTreeSet`, a `BTreeMap`, a `Vec` (a Quint list).
/// [`Value::set`], [`Value::map`], [`Value::record`], [`Value::tuple`] and
/// [`Value::variant`] build the others.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Value {
    /// `true` or `false`.
    Bool(bool),
    /// An integer. Quint has integers of any size; one that does not fit
    /// here is an error, never a rounded number.
    Int(i128),
    /// A string.
    Str(String),
    /// A tuple, written `(a, b)`.
    Tuple(Vec<Value>),
    /// A list, written `[a, b]`.
    List(Vec<Value>),
    /// A set, written `Set(a, b)`.
    Set(BTreeSet<Value>),
    /// A map, written `Map(k -> v)`.
    Map(BTreeMap<Value, Value>),
    /// A record, written `{ a: 1, b: 2 }`.
    Record(BTreeMap<String, Value>),
    /// A value of a sum type, written `Tag(value)`. A variant without a
    /// payload holds the empty tuple.
    Variant(String, Box<Value>),
}

impl Value {
    /// A set.
    pub fn set<V: Into<Value>>(items: impl IntoIterator<Item = V>) -> Self {
        Self::Set(items.into_iter().map(Into::into).collect())
    }

    /// A map.
    pub fn map<K: Into<Value>, V: Into<Value>>(items: impl IntoIterator<Item = (K, V)>) -> Self {
        Self::Map(
            items
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        )
    }

    /// A list.
    pub fn list<V: Into<Value>>(items: impl IntoIterator<Item = V>) -> Self {
        Self::List(items.into_iter().map(Into::into).collect())
    }

    /// A tuple. Its elements have different types, so write each as a
    /// [`Value`].
    pub fn tuple(items: impl IntoIterator<Item = Value>) -> Self {
        Self::Tuple(items.into_iter().collect())
    }

    /// A record. Its fields have different types, so write each as a
    /// [`Value`], or use the [`record!`](crate::record) macro.
    pub fn record<K: Into<String>>(fields: impl IntoIterator<Item = (K, Value)>) -> Self {
        Self::Record(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    /// A value of a sum type.
    pub fn variant(tag: impl Into<String>, value: impl Into<Value>) -> Self {
        Self::Variant(tag.into(), Box::new(value.into()))
    }
}

fn join<T>(
    f: &mut fmt::Formatter<'_>,
    items: impl IntoIterator<Item = T>,
    mut one: impl FnMut(&mut fmt::Formatter<'_>, T) -> fmt::Result,
) -> fmt::Result {
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            f.write_str(", ")?;
        }
        one(f, item)?;
    }
    Ok(())
}

/// The value as Quint text.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let plain = |f: &mut fmt::Formatter<'_>, item: &Value| write!(f, "{item}");
        match self {
            Self::Bool(v) => write!(f, "{v}"),
            Self::Int(v) => write!(f, "{v}"),
            Self::Str(v) => write!(f, "{v:?}"),
            Self::Tuple(items) => {
                f.write_str("(")?;
                join(f, items, plain)?;
                f.write_str(")")
            }
            Self::List(items) => {
                f.write_str("[")?;
                join(f, items, plain)?;
                f.write_str("]")
            }
            Self::Set(items) => {
                f.write_str("Set(")?;
                join(f, items, plain)?;
                f.write_str(")")
            }
            Self::Map(items) => {
                f.write_str("Map(")?;
                join(f, items, |f, (k, v)| write!(f, "{k} -> {v}"))?;
                f.write_str(")")
            }
            Self::Record(fields) => {
                f.write_str("{ ")?;
                join(f, fields, |f, (k, v)| write!(f, "{k}: {v}"))?;
                f.write_str(" }")
            }
            Self::Variant(tag, value) => match value.as_ref() {
                Self::Tuple(items) if items.is_empty() => f.write_str(tag),
                value => write!(f, "{tag}({value})"),
            },
        }
    }
}

macro_rules! from_small_int {
    ($($int:ty),*) => {$(
        impl From<$int> for Value {
            fn from(v: $int) -> Self {
                Self::Int(i128::from(v))
            }
        }
    )*};
}
from_small_int!(i8, i16, i32, i64, i128, u8, u16, u32, u64);

impl From<usize> for Value {
    fn from(v: usize) -> Self {
        // `usize` has at most 64 bits on every platform of Rust.
        Self::Int(i128::try_from(v).unwrap_or(i128::MAX))
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::Str(v.to_owned())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::Str(v)
    }
}

impl<V: Into<Value>> From<BTreeSet<V>> for Value {
    fn from(v: BTreeSet<V>) -> Self {
        Self::set(v)
    }
}

impl<K: Into<Value>, V: Into<Value>> From<BTreeMap<K, V>> for Value {
    fn from(v: BTreeMap<K, V>) -> Self {
        Self::map(v)
    }
}

impl<V: Into<Value>> From<Vec<V>> for Value {
    fn from(v: Vec<V>) -> Self {
        Self::list(v)
    }
}

/// A step of the code, as the model names it: an action, and every argument
/// of it by name. Write one with [`label!`](crate::label).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// The action of the model.
    pub action: String,
    /// The arguments, by the names that the model gives its parameters.
    pub args: BTreeMap<String, Value>,
}

impl Label {
    /// The action `action`, with no argument yet.
    #[must_use]
    pub fn new(action: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            args: BTreeMap::new(),
        }
    }

    /// Add one argument.
    #[must_use]
    pub fn arg(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.args.insert(name.into(), value.into());
        self
    }
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}(", self.action)?;
        join(f, &self.args, |f, (name, value)| {
            write!(f, "{name} = {value}")
        })?;
        f.write_str(")")
    }
}

/// Where a value of a [`View`] stands in the model: a variable or a
/// definition, or one entry of it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    /// The name of a variable, or of a `val` definition.
    pub name: String,
    /// The way down from it: a key of a map, the name of a field of a
    /// record, the index in a list or in a tuple.
    pub keys: Vec<Value>,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)?;
        for key in &self.keys {
            write!(f, "[{key}]")?;
        }
        Ok(())
    }
}

/// The part of the state of the code that the model has too. Write one with
/// [`view!`](crate::view).
///
/// One role shows its own part: the acceptor `a1` shows `prom["a1"]`, not
/// the whole map. The views of all the roles together are the state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    /// The values, each with its place in the model.
    pub entries: Vec<(Place, Value)>,
}

impl View {
    /// A view that shows nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Show the value of a whole variable or definition.
    #[must_use]
    pub fn with(self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.at(name, [], value)
    }

    /// Show the value of one entry of a variable or of a definition.
    #[must_use]
    pub fn at(
        mut self,
        name: impl Into<String>,
        keys: impl IntoIterator<Item = Value>,
        value: impl Into<Value>,
    ) -> Self {
        let place = Place {
            name: name.into(),
            keys: keys.into_iter().collect(),
        };
        self.entries.push((place, value.into()));
        self
    }

    /// The values of this view and then the ones of `other`.
    #[must_use]
    pub fn and(mut self, other: Self) -> Self {
        self.entries.extend(other.entries);
        self
    }
}

/// Write a [`Label`]: the action of the model that the code just took, with
/// its arguments by name.
///
/// ```rust
/// use moonpool_machine::label;
///
/// let acceptor = "a1";
/// let step = label!("Promise", a = acceptor, b = 3);
/// assert_eq!(step.to_string(), r#"Promise(a = "a1", b = 3)"#);
/// ```
#[macro_export]
macro_rules! label {
    ($action:expr $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::Label::new($action)$(.arg(stringify!($name), $value))*
    };
}

/// Write a [`View`]: the places of the model that the code knows, with the
/// value that the code has.
///
/// ```rust
/// use moonpool_machine::{Value, view};
///
/// let me = "a1";
/// let shown = view! {
///     prom[me] = 3,
///     opened = Value::set([1, 3]),
/// };
/// assert_eq!(shown.entries[0].0.to_string(), r#"prom["a1"]"#);
/// ```
#[macro_export]
macro_rules! view {
    ($($name:ident $([$key:expr])* = $value:expr),* $(,)?) => {
        $crate::View::new()
            $(.at(stringify!($name), [$($crate::Value::from($key)),*], $value))*
    };
}

/// Write a Quint record as a [`Value`].
///
/// ```rust
/// use moonpool_machine::record;
///
/// let vote = record! { bal: 3, value: "x" };
/// assert_eq!(vote.to_string(), r#"{ bal: 3, value: "x" }"#);
/// ```
#[macro_export]
macro_rules! record {
    ($($name:ident : $value:expr),* $(,)?) => {
        $crate::Value::record([$((stringify!($name), $crate::Value::from($value))),*])
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_read_as_quint_text() {
        let value = Value::tuple([
            Value::map([("a1", Value::set([2, 1, 2]))]),
            record! { ok: true, votes: vec![1_u64, 1] },
            Value::variant("Some", 7),
            Value::variant("None", Value::tuple([])),
        ]);
        assert_eq!(
            value.to_string(),
            r#"(Map("a1" -> Set(1, 2)), { ok: true, votes: [1, 1] }, Some(7), None)"#
        );
    }

    #[test]
    fn the_largest_ballot_of_the_code_is_an_integer() {
        assert_eq!(Value::from(u64::MAX).to_string(), u64::MAX.to_string());
    }

    #[test]
    fn a_view_names_its_places() {
        let shown = view! { log["n1"][2] = "x", done = true };
        let places: Vec<String> = shown.entries.iter().map(|(p, _)| p.to_string()).collect();
        assert_eq!(places, [r#"log["n1"][2]"#, "done"]);
    }
}
