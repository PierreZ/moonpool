//! What `quint compile` says of a model and the evaluator does not read: the
//! types of the parameters, and the shapes of model that cannot be followed.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value as Json;

use crate::Value;

/// The type of a parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Type {
    Bool,
    Int,
    Str,
    List(Box<Type>),
    Set(Box<Type>),
    Map(Box<Type>, Box<Type>),
    Tuple(Vec<Type>),
    Record(BTreeMap<String, Type>),
    Variant(BTreeMap<String, Type>),
    /// A type variable, or a type that takes parameters: each value fits.
    Any,
}

impl Type {
    pub(crate) fn fits(&self, value: &Value) -> bool {
        match (self, value) {
            (Self::Any, _)
            | (Self::Bool, Value::Bool(_))
            | (Self::Int, Value::Int(_))
            | (Self::Str, Value::Str(_)) => true,
            (Self::List(item), Value::List(values)) => values.iter().all(|v| item.fits(v)),
            (Self::Set(item), Value::Set(values)) => values.iter().all(|v| item.fits(v)),
            (Self::Map(key, item), Value::Map(values)) => {
                values.iter().all(|(k, v)| key.fits(k) && item.fits(v))
            }
            (Self::Tuple(items), Value::Tuple(values)) => {
                items.len() == values.len() && items.iter().zip(values).all(|(t, v)| t.fits(v))
            }
            (Self::Record(fields), Value::Record(values)) => {
                fields.len() == values.len()
                    && fields
                        .iter()
                        .all(|(name, t)| values.get(name).is_some_and(|v| t.fits(v)))
            }
            (Self::Variant(cases), Value::Variant(tag, value)) => {
                cases.get(tag).is_some_and(|t| t.fits(value))
            }
            _ => false,
        }
    }
}

/// `a, b, c`, each item written by `item`.
fn commas<T>(
    f: &mut fmt::Formatter<'_>,
    items: impl IntoIterator<Item = T>,
    mut item: impl FnMut(&mut fmt::Formatter<'_>, T) -> fmt::Result,
) -> fmt::Result {
    for (index, value) in items.into_iter().enumerate() {
        if index > 0 {
            f.write_str(", ")?;
        }
        item(f, value)?;
    }
    Ok(())
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool => f.write_str("bool"),
            Self::Int => f.write_str("int"),
            Self::Str => f.write_str("str"),
            Self::Any => f.write_str("any type"),
            Self::List(item) => write!(f, "List[{item}]"),
            Self::Set(item) => write!(f, "Set[{item}]"),
            Self::Map(key, item) => write!(f, "{key} -> {item}"),
            Self::Tuple(items) => {
                f.write_str("(")?;
                commas(f, items, |f, item| write!(f, "{item}"))?;
                f.write_str(")")
            }
            Self::Record(fields) => {
                f.write_str("{ ")?;
                commas(f, fields, |f, (name, item)| write!(f, "{name}: {item}"))?;
                f.write_str(" }")
            }
            Self::Variant(cases) => {
                f.write_str("one of ")?;
                commas(f, cases, |f, (tag, item)| write!(f, "{tag}({item})"))
            }
        }
    }
}

/// The compiled model, as JSON.
pub(crate) struct Compiled<'a> {
    json: &'a Json,
    declarations: &'a [Json],
}

impl<'a> Compiled<'a> {
    /// Look at the module `main`, and refuse a model that the follower would
    /// judge only in part.
    pub(crate) fn new(json: &'a Json, main: &str) -> Result<Self, String> {
        let declarations = json["modules"]
            .as_array()
            .and_then(|modules| modules.iter().find(|module| module["name"] == main))
            .and_then(|module| module["declarations"].as_array())
            .ok_or_else(|| format!("the compiled model has no module {main}"))?;
        for declaration in declarations {
            let kind = declaration["kind"].as_str().unwrap_or_default();
            if matches!(kind, "import" | "instance" | "export") {
                return Err(format!(
                    "the module {main} has an {kind}: put the whole model in one module, because the follower reads the variables of this module only"
                ));
            }
            // The steps of a `run` are for `quint test`. An action is one step.
            if declaration["qualifier"] == "action"
                && let Some(operator) = sequence(&declaration["expr"])
            {
                return Err(format!(
                    "the action {} uses `{operator}`: an action that the follower takes is one step",
                    declaration["name"].as_str().unwrap_or_default()
                ));
            }
        }
        Ok(Self { json, declarations })
    }

    /// The types of the parameters of the definition `id`.
    pub(crate) fn parameters(&self, id: u64) -> Vec<Type> {
        let operator = &self.json["types"][id.to_string()]["type"];
        let args = operator["args"].as_array();
        args.map_or_else(Vec::new, |args| {
            args.iter().map(|arg| self.read(arg)).collect()
        })
    }

    fn read(&self, json: &Json) -> Type {
        let inner = |name: &str| Box::new(self.read(&json[name]));
        match json["kind"].as_str().unwrap_or_default() {
            "bool" => Type::Bool,
            "int" => Type::Int,
            "str" => Type::Str,
            "list" => Type::List(inner("elem")),
            "set" => Type::Set(inner("elem")),
            "fun" => Type::Map(inner("arg"), inner("res")),
            "tup" => self.row(&json["fields"]).map_or(Type::Any, |fields| {
                Type::Tuple(fields.into_iter().map(|(_, item)| item).collect())
            }),
            "rec" => self.row(&json["fields"]).map_or(Type::Any, |fields| {
                Type::Record(fields.into_iter().collect())
            }),
            "sum" => self.row(&json["fields"]).map_or(Type::Any, |fields| {
                Type::Variant(fields.into_iter().collect())
            }),
            // A name that a `type` of the module defines.
            "const" => self
                .declarations
                .iter()
                .find(|d| d["kind"] == "typedef" && d["name"] == json["name"])
                .and_then(|d| d.get("type"))
                .map_or(Type::Any, |definition| self.read(definition)),
            _ => Type::Any,
        }
    }

    /// The fields of a row, or `None` when the row is open.
    fn row(&self, json: &Json) -> Option<Vec<(String, Type)>> {
        match json["kind"].as_str()? {
            "empty" => Some(Vec::new()),
            "row" => {
                let mut fields: Vec<_> = json["fields"]
                    .as_array()?
                    .iter()
                    .map(|field| {
                        let name = field["fieldName"].as_str()?.to_owned();
                        Some((name, self.read(&field["fieldType"])))
                    })
                    .collect::<Option<_>>()?;
                fields.extend(self.row(&json["other"])?);
                Some(fields)
            }
            _ => None,
        }
    }
}

/// The operator of `json` that takes several steps, or that looks at the
/// state after one.
fn sequence(json: &Json) -> Option<&str> {
    match json {
        Json::Object(fields) => match fields.get("opcode").and_then(Json::as_str) {
            Some(name @ ("then" | "reps" | "expect" | "fail")) => Some(name),
            _ => fields.values().find_map(sequence),
        },
        Json::Array(items) => items.iter().find_map(sequence),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record;

    #[test]
    fn a_value_fits_its_type_alone() {
        let entry = Type::Record([("n".to_owned(), Type::Int)].into());
        let option = Type::Variant(
            [
                ("Some".to_owned(), Type::Int),
                ("None".to_owned(), Type::Tuple(vec![])),
            ]
            .into(),
        );
        let map = Type::Map(Box::new(Type::Str), Box::new(entry.clone()));
        let none = Value::variant("None", Value::tuple([]));
        let good = [
            (Type::Any, Value::Int(1)),
            (Type::List(Box::new(Type::Int)), Value::list([1, 2])),
            (Type::Set(Box::new(Type::Str)), Value::set(["a"])),
            (
                Type::Tuple(vec![Type::Int, Type::Bool]),
                Value::tuple([1.into(), true.into()]),
            ),
            (map.clone(), Value::map([("a", record! { n: 1 })])),
            (option.clone(), Value::variant("Some", 1)),
            (option.clone(), none.clone()),
        ];
        for (kind, value) in &good {
            assert!(kind.fits(value), "{value} is {kind}");
        }
        let bad = [
            (Type::Int, Value::from("1")),
            (Type::List(Box::new(Type::Int)), Value::set([1])),
            (Type::Set(Box::new(Type::Str)), Value::set([1])),
            (Type::Tuple(vec![Type::Int]), Value::tuple([])),
            (entry.clone(), record! { n: "a" }),
            (entry.clone(), record! { n: 1, m: 1 }),
            (entry, record! { m: 1 }),
            (map, Value::map([(1, record! { n: 1 })])),
            (option.clone(), Value::variant("Some", "a")),
            (option, Value::variant("Other", 1)),
        ];
        for (kind, value) in &bad {
            assert!(!kind.fits(value), "{value} is not {kind}");
        }
    }
}
