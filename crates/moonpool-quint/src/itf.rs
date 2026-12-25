//! A reader of traces in ITF, the format that `quint run --out-itf` and the
//! model checkers write.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value as Json;

use crate::Value;
use moonpool_machine::State;

/// A trace: the states of one run of a model, in order.
///
/// Keep the file of a trace, not the seed of `quint run`: the seed gives
/// another run on another version or backend of Quint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItfTrace {
    /// The states, the initial one first.
    pub states: Vec<ItfState>,
}

/// One state of a trace.
///
/// ITF writes a variant as a record with the fields `tag` and `value`, so a
/// record of the model with these two fields reads as a [`Value::Variant`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItfState {
    /// The variables of the model.
    pub variables: BTreeMap<String, Value>,
    /// The action that led to this state. Only `quint run --mbt` writes it:
    /// a counterexample of TLC or of Apalache has states alone.
    pub action: Option<String>,
    /// The values that the `nondet` definitions of the step took, by name.
    /// Also from `--mbt` alone.
    pub picks: BTreeMap<String, Value>,
}

const ACTION: &str = "mbt::actionTaken";
const PICKS: &str = "mbt::nondetPicks";

impl ItfTrace {
    /// Read the text of an ITF file.
    ///
    /// ```rust
    /// use moonpool_quint::{ItfTrace, Value};
    ///
    /// let trace = ItfTrace::parse(r##"{
    ///     "vars": ["prom"],
    ///     "states": [{ "prom": { "#map": [["a1", { "#bigint": "3" }]] } }]
    /// }"##)?;
    /// assert_eq!(trace.states[0].variables["prom"], Value::map([("a1", 3)]));
    /// # Ok::<(), String>(())
    /// ```
    ///
    /// # Errors
    ///
    /// What the text has in place of a trace, and in which state.
    pub fn parse(text: &str) -> Result<Self, String> {
        let json: Json =
            serde_json::from_str(text).map_err(|error| format!("this is not JSON: {error}"))?;
        let states = json
            .get("states")
            .and_then(Json::as_array)
            .ok_or("an ITF trace has a list `states`")?;
        let states = states
            .iter()
            .enumerate()
            .map(|(index, json)| state(json).map_err(|why| format!("state {index}: {why}")))
            .collect::<Result<_, _>>()?;
        Ok(Self { states })
    }

    /// Read an ITF file.
    ///
    /// # Errors
    ///
    /// When there is no such file, or as [`parse`](Self::parse).
    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Self::parse(&text).map_err(|why| format!("{}: {why}", path.display()))
    }

    /// The variables of each state, in order: what `System::replay` and
    /// `System::steer` of `moonpool-walk` take.
    #[must_use]
    pub fn variables(&self) -> Vec<State> {
        self.states
            .iter()
            .map(|state| state.variables.clone())
            .collect()
    }
}

fn state(json: &Json) -> Result<ItfState, String> {
    let fields = json.as_object().ok_or("it is not an object")?;
    let mut state = ItfState {
        variables: BTreeMap::new(),
        action: None,
        picks: BTreeMap::new(),
    };
    for (name, json) in fields {
        let read = value(json).map_err(|why| format!("{name}: {why}"));
        match name.as_str() {
            "#meta" => {}
            ACTION => match read? {
                Value::Str(action) if action.is_empty() => {}
                Value::Str(action) => state.action = Some(action),
                other => return Err(format!("{name} is {other}, not a string")),
            },
            PICKS => {
                let Value::Record(picks) = read? else {
                    return Err(format!("{name} is not a record"));
                };
                for (pick, value) in picks {
                    // `Some(value)`, or `None` for a name that another
                    // action has.
                    if let Value::Variant(tag, value) = value
                        && tag == "Some"
                    {
                        state.picks.insert(pick, *value);
                    }
                }
            }
            _ => {
                state.variables.insert(name.clone(), read?);
            }
        }
    }
    Ok(state)
}

fn all<C: FromIterator<Value>>(json: &Json) -> Result<C, String> {
    let items = json.as_array().ok_or_else(|| not_a_list(json))?;
    items.iter().map(value).collect()
}

fn not_a_list(json: &Json) -> String {
    format!("{json} is not a list")
}

fn value(json: &Json) -> Result<Value, String> {
    match json {
        Json::Bool(v) => Ok(Value::Bool(*v)),
        Json::String(v) => Ok(Value::Str(v.clone())),
        Json::Number(v) => v
            .as_i64()
            .map(Value::from)
            .ok_or_else(|| format!("{v} is not an integer of 64 bits")),
        Json::Array(_) => Ok(Value::List(all(json)?)),
        Json::Null => Err("null is not a value".into()),
        Json::Object(fields) => object(fields),
    }
}

fn object(fields: &serde_json::Map<String, Json>) -> Result<Value, String> {
    if fields.len() == 1
        && let Some((key, json)) = fields.iter().next()
    {
        match key.as_str() {
            "#bigint" => {
                return json
                    .as_str()
                    .and_then(|text| text.parse().ok())
                    .map(Value::Int)
                    .ok_or_else(|| format!("{json} is not an integer of 128 bits"));
            }
            "#set" => return Ok(Value::Set(all(json)?)),
            "#tup" => return Ok(Value::Tuple(all(json)?)),
            "#map" => return map(json),
            // Apalache writes the empty tuple this way.
            "tag" if json == "UNIT" => return Ok(Value::Tuple(Vec::new())),
            _ if key.starts_with('#') => return Err(format!("{key} is not a value that ITF has")),
            _ => {}
        }
    }
    if fields.len() == 2
        && let (Some(Json::String(tag)), Some(json)) = (fields.get("tag"), fields.get("value"))
    {
        return Ok(Value::Variant(tag.clone(), Box::new(value(json)?)));
    }
    let fields = fields
        .iter()
        .map(|(name, json)| Ok((name.clone(), value(json)?)))
        .collect::<Result<_, String>>()?;
    Ok(Value::Record(fields))
}

fn map(json: &Json) -> Result<Value, String> {
    let pairs = json.as_array().ok_or_else(|| not_a_list(json))?;
    let pairs = pairs
        .iter()
        .map(|pair| match pair.as_array().map(Vec::as_slice) {
            Some([k, v]) => Ok((value(k)?, value(v)?)),
            _ => Err(format!("{pair} is not a pair of a map")),
        })
        .collect::<Result<_, String>>()?;
    Ok(Value::Map(pairs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record;

    fn one(json: &str) -> Result<Value, String> {
        value(&serde_json::from_str(json).expect("json"))
    }

    #[test]
    fn each_kind_of_value_is_read() {
        let some = |v: i32| Value::variant("Some", v);
        for (json, expected) in [
            ("true", Value::Bool(true)),
            ("3", Value::Int(3)),
            (r##"{"#bigint":"-3"}"##, Value::Int(-3)),
            (r#"["a"]"#, Value::list(["a"])),
            (r##"{"#set":[2,1,2]}"##, Value::set([1, 2])),
            (
                r##"{"#tup":[1,"a"]}"##,
                Value::tuple([1.into(), "a".into()]),
            ),
            (r##"{"#map":[[1,"a"]]}"##, Value::map([(1, "a")])),
            (r##"{"#map":[]}"##, Value::Map(BTreeMap::new())),
            (r#"{"bal":1,"ok":false}"#, record! { bal: 1, ok: false }),
            (r#"{"tag":"Some","value":1}"#, some(1)),
            (r#"{"tag":"UNIT"}"#, Value::tuple([])),
        ] {
            assert_eq!(one(json), Ok(expected), "{json}");
        }
    }

    #[test]
    fn a_value_that_is_not_itf_is_refused() {
        for (json, why) in [
            ("null", "null is not a value"),
            ("1.5", "not an integer"),
            (r##"{"#bigint":"x"}"##, "not an integer"),
            (r##"{"#set":1}"##, "not a list"),
            (r##"{"#map":[[1]]}"##, "not a pair"),
            (r##"{"#unserializable":"Int"}"##, "#unserializable"),
        ] {
            let error = one(json).expect_err(json);
            assert!(error.contains(why), "{json}: {error}");
        }
        assert!(ItfTrace::parse("{}").is_err_and(|why| why.contains("states")));
        let nested = ItfTrace::parse(r#"{"states":[{"x":1},{"x":null}]}"#);
        assert!(nested.is_err_and(|why| why.starts_with("state 1: x:")));
    }
}
