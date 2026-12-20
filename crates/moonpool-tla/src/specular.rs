//! A trace as the NDJSON file of a Specular trace harness.
//!
//! [Specular](https://github.com/specular-org/Specular) checks code against
//! TLA+ with coding agents. Its trace specs read one NDJSON file per run with
//! `ndJsonDeserialize` and keep only the lines tagged `trace`. A moonpool run
//! already records its events in one total order, so a [`Trace`] written in
//! this format is a ready trace harness: Specular needs no instrumentation of
//! its own, and a seed replays the same file.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::trace::{EVENT_FIELD, Trace};
use crate::value::{Value, ValueError, check_identifier};

/// Which fields of an event go to the envelope of a Specular trace line.
///
/// Each event becomes one line:
///
/// ```text
/// {"tag":"trace","ts":<position>,"event":{"name":..,"nid":..,"state":{..},"msg":{..}}}
/// ```
///
/// - `name` is the event's name.
/// - `nid` is the value of the node field (default `node`), when the event
///   has one.
/// - `msg` is the value of the message field (default `msg`), when the event
///   has one.
/// - `state` holds every other field. It is always present, `{}` when empty.
/// - `ts` is the position of the event in the run, from 1. A simulation has
///   one clock and one order of events, so the position is the run's real
///   order, and it replays with the seed.
///
/// The first line is tagged `config` and holds the trace's definitions
/// (the set of nodes, a bound), so a Specular trace spec can set its
/// constants from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecularFormat {
    node_field: String,
    message_field: String,
}

impl Default for SpecularFormat {
    fn default() -> Self {
        Self {
            node_field: "node".to_owned(),
            message_field: "msg".to_owned(),
        }
    }
}

impl SpecularFormat {
    /// The default layout: node field `node`, message field `msg`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The event field whose value becomes `nid`.
    #[must_use]
    pub fn node_field(mut self, name: &str) -> Self {
        name.clone_into(&mut self.node_field);
        self
    }

    /// The event field whose value becomes `msg`.
    #[must_use]
    pub fn message_field(mut self, name: &str) -> Self {
        name.clone_into(&mut self.message_field);
        self
    }

    /// Write `trace` as NDJSON: the `config` line, then one `trace` line per
    /// event. Every line ends with a newline.
    ///
    /// The values follow the rules of [`Value::write_tla`]: an integer must
    /// fit TLC's 32 bits and a record field must be a TLA+ identifier, so the
    /// file reads in TLC as it would as a TLA+ module. A set is written as a
    /// JSON array, sorted and with no duplicate; TLC reads every JSON array
    /// as a sequence, so the trace spec takes `ToSet` of it where it needs a
    /// set.
    ///
    /// # Errors
    ///
    /// Returns the first value that cannot be written (see [`ValueError`]).
    pub fn write(&self, trace: &Trace) -> Result<String, ValueError> {
        let mut out = String::from("{\"tag\":\"config\",\"ts\":0,\"config\":{");
        for (i, (name, value)) in trace.definitions().iter().enumerate() {
            check_identifier(name)?;
            if i > 0 {
                out.push(',');
            }
            write_string(name, &mut out);
            out.push(':');
            write_json(value, &mut out)?;
        }
        out.push_str("}}\n");
        for (i, event) in trace.events().iter().enumerate() {
            let _ = write!(out, "{{\"tag\":\"trace\",\"ts\":{},\"event\":", i + 1);
            self.write_event(event, &mut out)?;
            out.push_str("}\n");
        }
        Ok(out)
    }

    fn write_event(&self, event: &Value, out: &mut String) -> Result<(), ValueError> {
        let empty = BTreeMap::new();
        let fields = match event {
            Value::Record(fields) => fields,
            _ => &empty,
        };
        out.push('{');
        out.push_str("\"name\":");
        match fields.get(EVENT_FIELD) {
            Some(name) => write_json(name, out)?,
            None => out.push_str("\"\""),
        }
        if let Some(node) = fields.get(&self.node_field) {
            out.push_str(",\"nid\":");
            write_json(node, out)?;
        }
        out.push_str(",\"state\":{");
        let state = fields.iter().filter(|(name, _)| {
            name.as_str() != EVENT_FIELD
                && **name != self.node_field
                && **name != self.message_field
        });
        for (i, (name, value)) in state.enumerate() {
            check_identifier(name)?;
            if i > 0 {
                out.push(',');
            }
            write_string(name, out);
            out.push(':');
            write_json(value, out)?;
        }
        out.push('}');
        if let Some(msg) = fields.get(&self.message_field) {
            out.push_str(",\"msg\":");
            write_json(msg, out)?;
        }
        out.push('}');
        Ok(())
    }
}

impl Trace {
    /// Write the trace as the NDJSON file of a Specular trace harness, with
    /// the default [`SpecularFormat`].
    ///
    /// # Errors
    ///
    /// Returns the first value that cannot be written (see [`ValueError`]).
    pub fn to_specular_ndjson(&self) -> Result<String, ValueError> {
        SpecularFormat::default().write(self)
    }
}

fn write_json(value: &Value, out: &mut String) -> Result<(), ValueError> {
    match value {
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(v) => {
            // The same bound as a TLA+ module: TLC reads JSON numbers into
            // its 32-bit integers.
            if i32::try_from(*v).is_err() || *v == i64::from(i32::MIN) {
                return Err(ValueError::IntOutOfRange(*v));
            }
            let _ = write!(out, "{v}");
        }
        Value::Str(s) => write_string(s, out),
        Value::Seq(items) => write_array(items.iter(), out)?,
        Value::Set(items) => {
            let mut sorted: Vec<&Value> = items.iter().collect();
            sorted.sort();
            sorted.dedup();
            write_array(sorted.into_iter(), out)?;
        }
        Value::Record(fields) => {
            out.push('{');
            for (i, (name, value)) in fields.iter().enumerate() {
                check_identifier(name)?;
                if i > 0 {
                    out.push(',');
                }
                write_string(name, out);
                out.push(':');
                write_json(value, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_array<'a>(
    items: impl Iterator<Item = &'a Value>,
    out: &mut String,
) -> Result<(), ValueError> {
    out.push('[');
    for (i, item) in items.enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_json(item, out)?;
    }
    out.push(']');
    Ok(())
}

/// A JSON string. A control character becomes a space, as in a TLA+ string,
/// so a value reads the same through either format.
fn write_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> Trace {
        let mut trace = Trace::new();
        trace.define("TraceNodes", Value::str_set(["n2", "n1"]));
        trace.event(
            "send_prepare",
            [
                ("node", Value::from("n1")),
                ("ballot", Value::Int(3)),
                (
                    "msg",
                    Value::record([("to", Value::from("n2")), ("ballot", Value::Int(3))]),
                ),
            ],
        );
        trace.event("tick", Vec::<(String, Value)>::new());
        trace
    }

    #[test]
    fn each_event_is_one_trace_line_after_the_config_line() {
        assert_eq!(
            run().to_specular_ndjson().expect("writable"),
            "{\"tag\":\"config\",\"ts\":0,\"config\":{\"TraceNodes\":[\"n1\",\"n2\"]}}\n\
             {\"tag\":\"trace\",\"ts\":1,\"event\":{\"name\":\"send_prepare\",\"nid\":\"n1\",\
             \"state\":{\"ballot\":3},\"msg\":{\"ballot\":3,\"to\":\"n2\"}}}\n\
             {\"tag\":\"trace\",\"ts\":2,\"event\":{\"name\":\"tick\",\"state\":{}}}\n"
        );
    }

    #[test]
    fn the_envelope_fields_can_be_renamed() {
        let mut trace = Trace::new();
        trace.event(
            "accept",
            [("acceptor", Value::from("a1")), ("payload", Value::Int(1))],
        );
        let out = SpecularFormat::new()
            .node_field("acceptor")
            .message_field("payload")
            .write(&trace)
            .expect("writable");
        assert!(
            out.ends_with("{\"name\":\"accept\",\"nid\":\"a1\",\"state\":{},\"msg\":1}}\n"),
            "{out}"
        );
    }

    #[test]
    fn strings_escape_and_values_nest() {
        let mut trace = Trace::new();
        trace.event(
            "odd",
            [
                ("text", Value::from("a\"b\\c\nd")),
                ("flag", Value::Bool(false)),
                ("path", Value::Seq(vec![Value::Int(2), Value::Int(1)])),
                (
                    "ids",
                    Value::Set(vec![Value::Int(2), Value::Int(1), Value::Int(2)]),
                ),
            ],
        );
        let out = trace.to_specular_ndjson().expect("writable");
        assert!(
            out.contains(
                "\"state\":{\"flag\":false,\"ids\":[1,2],\"path\":[2,1],\"text\":\"a\\\"b\\\\c d\"}"
            ),
            "{out}"
        );
    }

    #[test]
    fn what_tlc_cannot_read_is_refused() {
        let mut trace = Trace::new();
        trace.event("big", [("n", Value::Int(i64::from(i32::MAX) + 1))]);
        assert_eq!(
            trace.to_specular_ndjson(),
            Err(ValueError::IntOutOfRange(i64::from(i32::MAX) + 1))
        );
        let mut trace = Trace::new();
        trace.event("bad", [("a-b", Value::Int(1))]);
        assert!(trace.to_specular_ndjson().is_err());
        let mut trace = Trace::new();
        trace.define("not ok", Value::Int(1));
        assert!(trace.to_specular_ndjson().is_err());
    }
}
