//! The Quint evaluator, behind the few operations that a [`Follower`]
//! needs. This is the only file that names `quint_evaluator`: its API has no
//! promise of stability, so a new version changes this file alone.
//!
//! [`Follower`]: crate::Follower

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use num_bigint::BigInt;
use quint_evaluator::Verbosity;
use quint_evaluator::evaluator::{CompiledExpr, Env, Interpreter};
use quint_evaluator::ir::{
    LookupDefinition, OpDef, OpQualifier, QuintDeclaration, QuintEx, QuintOutput,
};
use quint_evaluator::storage::{Storage, VariableRegister};
use quint_evaluator::value::{Str, ValueRef};

/// A value of the evaluator.
pub(crate) use quint_evaluator::value::Value as Raw;

use crate::Value;
use crate::types::{Compiled as Json, Type};

/// A definition of the model, compiled.
struct Compiled {
    body: CompiledExpr,
    /// It takes arguments: `body` gives a function.
    function: bool,
}

/// What a definition of the model is.
pub(crate) struct Signature {
    pub(crate) action: bool,
    pub(crate) params: Vec<String>,
    /// The type of each parameter.
    pub(crate) types: Vec<Type>,
}

/// One compiled model and its state.
pub(crate) struct Engine {
    interpreter: Interpreter,
    env: Env,
    storage: Rc<RefCell<Storage>>,
    definitions: BTreeMap<String, OpDef>,
    signatures: BTreeMap<String, Signature>,
    compiled: BTreeMap<String, Compiled>,
    /// The variables that the model declares.
    pub(crate) variables: Vec<String>,
    registers: BTreeMap<String, Rc<RefCell<VariableRegister>>>,
}

/// How a definition ended.
pub(crate) enum Outcome {
    /// Its value.
    Value(Raw),
    /// The evaluator drew at random: the definition has a `nondet` or an
    /// `any`, so its value is one of several.
    Choice,
}

impl Engine {
    /// Read what `quint compile --flatten false` wrote.
    pub(crate) fn load(json: &str) -> Result<Self, String> {
        let unreadable = |error| format!("this is not the output of `quint compile`: {error}");
        let output: QuintOutput = serde_json::from_str(json).map_err(unreadable)?;
        let main = output.main.clone();
        let json = serde_json::from_str(json).map_err(unreadable)?;
        let json = Json::new(&json, &main)?;
        let module = output
            .modules
            .into_iter()
            .find(|module| module.name == main)
            .ok_or_else(|| format!("the compiled model has no module {main}"))?;
        let mut definitions = BTreeMap::new();
        let mut signatures = BTreeMap::new();
        let mut variables = Vec::new();
        for declaration in module.declarations {
            match declaration {
                QuintDeclaration::QuintOpDef(def) => {
                    let (params, types) = match &def.expr {
                        QuintEx::QuintLambda { params, .. } => (
                            params.iter().map(|p| p.name.to_string()).collect(),
                            json.parameters(def.id),
                        ),
                        _ => (Vec::new(), Vec::new()),
                    };
                    let signature = Signature {
                        action: matches!(def.qualifier, OpQualifier::Action),
                        params,
                        types,
                    };
                    signatures.insert(def.name.to_string(), signature);
                    definitions.insert(def.name.to_string(), def);
                }
                QuintDeclaration::QuintVar(var) => variables.push(var.name.to_string()),
                _ => {}
            }
        }
        if variables.is_empty() {
            return Err(format!("the module {main} declares no variable"));
        }
        let storage = Rc::new(RefCell::new(Storage::default()));
        // A fixed state: a definition that draws is refused, so no verdict
        // depends on it.
        let env = Env::with_rand_state(storage.clone(), 0, Verbosity::default());
        let interpreter = Interpreter::with_var_storage(output.table, storage.clone());
        Ok(Self {
            interpreter,
            env,
            storage,
            definitions,
            signatures,
            compiled: BTreeMap::new(),
            variables,
            registers: BTreeMap::new(),
        })
    }

    /// What the definition `name` is, if the model has it.
    pub(crate) fn signature(&self, name: &str) -> Option<&Signature> {
        self.signatures.get(name)
    }

    /// The names of the actions of the model.
    pub(crate) fn actions(&self) -> Vec<String> {
        self.signatures
            .iter()
            .filter(|(_, signature)| signature.action)
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn compile(&mut self, name: &str) -> Result<(), String> {
        if self.compiled.contains_key(name) {
            return Ok(());
        }
        let def = self
            .definitions
            .get(name)
            .ok_or_else(|| format!("the model has no definition {name}"))?;
        let function = matches!(def.expr, QuintEx::QuintLambda { .. });
        let def = LookupDefinition::Definition(QuintDeclaration::QuintOpDef(def.clone()));
        let body = self.interpreter.compile_def(&def);
        self.compiled
            .insert(name.to_owned(), Compiled { body, function });
        for register in self.storage.borrow().vars.values() {
            let variable = register.borrow().name.to_string();
            self.registers.insert(variable, register.clone());
        }
        Ok(())
    }

    /// Evaluate the definition `name` with `args` in the state of the model.
    pub(crate) fn run(&mut self, name: &str, args: Vec<Raw>) -> Result<Outcome, String> {
        self.compile(name)?;
        let Some(compiled) = self.compiled.get(name) else {
            return Err(format!("the model has no definition {name}"));
        };
        let drawn = self.env.rand.get_state();
        let env = &mut self.env;
        // `quint compile` checked the types of the model, and the follower those
        // of our arguments. A type with parameters is not checked, and the
        // evaluator panics on a wrong value.
        let result = catch_unwind(AssertUnwindSafe(|| {
            let value = compiled.body.execute(env)?;
            if compiled.function {
                value.as_closure()(env, args)
            } else {
                Ok(value)
            }
        }));
        match result {
            Err(_) => Err("the evaluator of Quint panicked: does a value have another type than the model expects?".into()),
            Ok(Err(error)) => Err(error.to_string()),
            Ok(Ok(_)) if self.env.rand.get_state() != drawn => Ok(Outcome::Choice),
            Ok(Ok(value)) => Ok(Outcome::Value(value)),
        }
    }

    /// Forget the state of the model.
    pub(crate) fn clear(&mut self) {
        let mut storage = self.storage.borrow_mut();
        storage.reset();
        // An empty shift: it clears the values cached for the old state.
        storage.shift_vars();
    }

    /// Forget the next state that an action wrote.
    pub(crate) fn abandon(&mut self) {
        for register in self.storage.borrow().next_vars.values() {
            register.borrow_mut().value = None;
        }
    }

    /// The variables that the last action gave no value.
    pub(crate) fn unassigned(&self) -> Vec<String> {
        let storage = self.storage.borrow();
        self.variables
            .iter()
            .filter(|name| {
                !storage.next_vars.values().any(|register| {
                    let register = register.borrow();
                    register.name.as_str() == name.as_str() && register.value.is_some()
                })
            })
            .cloned()
            .collect()
    }

    /// Make the next state the state.
    pub(crate) fn commit(&mut self) {
        self.interpreter.shift();
    }

    /// Set each variable: the state of the model is `state`.
    pub(crate) fn set(&mut self, state: &BTreeMap<String, Value>) -> Result<(), String> {
        if !state
            .keys()
            .eq(self.variables.iter().collect::<BTreeSet<_>>())
        {
            let names = |names: Vec<&String>| {
                let names: Vec<&str> = names.into_iter().map(String::as_str).collect();
                names.join(", ")
            };
            return Err(format!(
                "the state has the variables {}, and the model has {}",
                names(state.keys().collect()),
                names(self.variables.iter().collect())
            ));
        }
        // A variable has a register once a definition that reads it is
        // compiled.
        for name in self.definitions.keys().cloned().collect::<Vec<_>>() {
            self.compile(&name)?;
        }
        self.clear();
        for (name, value) in state {
            let register = self
                .registers
                .get(name)
                .ok_or_else(|| format!("no definition of the model reads {name}"))?;
            register.borrow_mut().value = Some(raw(value));
        }
        Ok(())
    }

    /// The value of a variable, or `None` when the model has no such
    /// variable or no state yet.
    pub(crate) fn variable(&self, name: &str) -> Option<Raw> {
        self.registers.get(name)?.borrow().value.clone()
    }
}

/// One step down into a value: the entry of a map, of a record, of a list or
/// of a tuple.
pub(crate) fn entry(value: &Raw, key: &Value) -> Option<Raw> {
    let at = |index: &i128| usize::try_from(*index).ok();
    match (value.view(), key) {
        (ValueRef::Map(map), key) => map.get(&raw(key)).cloned(),
        (ValueRef::Record(fields), Value::Str(name)) => {
            fields.get(&Str::from(name.clone())).cloned()
        }
        (ValueRef::List(items) | ValueRef::Tuple(items), Value::Int(index)) => {
            items.get(at(index)?).cloned()
        }
        _ => None,
    }
}

/// A value of ours as a value of the evaluator.
pub(crate) fn raw(value: &Value) -> Raw {
    match value {
        Value::Bool(v) => Raw::bool(*v),
        Value::Int(v) => Raw::bigint(BigInt::from(*v)),
        Value::Str(v) => Raw::str(Str::from(v.clone())),
        Value::Tuple(items) => Raw::tuple(items.iter().map(raw).collect()),
        Value::List(items) => Raw::list(items.iter().map(raw).collect()),
        Value::Set(items) => Raw::set(items.iter().map(raw).collect()),
        Value::Map(items) => Raw::map(items.iter().map(|(k, v)| (raw(k), raw(v))).collect()),
        Value::Record(fields) => Raw::record(
            fields
                .iter()
                .map(|(k, v)| (Str::from(k.clone()), raw(v)))
                .collect(),
        ),
        Value::Variant(tag, value) => Raw::variant(Str::from(tag.clone()), raw(value)),
    }
}

/// A value of the evaluator as a value of ours.
pub(crate) fn read(value: &Raw) -> Result<Value, String> {
    let all = |items: &mut dyn Iterator<Item = &Raw>| items.map(read).collect::<Result<_, _>>();
    Ok(match value.view() {
        ValueRef::Bool(v) => Value::Bool(v),
        ValueRef::Int(v) => Value::Int(i128::from(v)),
        ValueRef::BigInt(v) => Value::Int(
            i128::try_from(v).map_err(|_| format!("the integer {v} does not fit 128 bits"))?,
        ),
        ValueRef::Str(v) => Value::Str(v.to_string()),
        ValueRef::Tuple(items) => Value::Tuple(all(&mut items.iter())?),
        ValueRef::List(items) => Value::List(all(&mut items.iter())?),
        ValueRef::Map(items) => Value::Map(
            items
                .iter()
                .map(|(k, v)| Ok((read(k)?, read(v)?)))
                .collect::<Result<_, String>>()?,
        ),
        ValueRef::Record(fields) => Value::Record(
            fields
                .iter()
                .map(|(k, v)| Ok((k.to_string(), read(v)?)))
                .collect::<Result<_, String>>()?,
        ),
        ValueRef::Variant(tag, value) => Value::Variant(tag.to_string(), Box::new(read(value)?)),
        ValueRef::Lambda(..) => return Err("a function is not a value to compare".into()),
        ValueRef::InfiniteInt | ValueRef::InfiniteNat => {
            return Err("an infinite set is not a value to compare".into());
        }
        ValueRef::Set(_)
        | ValueRef::Interval(..)
        | ValueRef::CrossProduct(_)
        | ValueRef::PowerSet(_)
        | ValueRef::MapSet(..) => Value::Set(
            value
                .as_set_iter()
                .map_err(|error| error.to_string())?
                .map(|item| read(&item))
                .collect::<Result<_, _>>()?,
        ),
    })
}
