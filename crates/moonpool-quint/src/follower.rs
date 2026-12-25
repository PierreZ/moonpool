//! The model beside the code: [`Follower`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use crate::compile::{LoadError, compile};
use crate::engine::{Engine, Outcome, Raw, entry, raw, read};
use crate::{Label, Place, Value, View};
use moonpool_machine::{Follow, State};

/// A Quint model that takes, step by step, the steps that the code took.
///
/// ```rust
/// use moonpool_quint::{Follower, Value, label, view};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
/// let mut model = Follower::load(dir.join("tests/Counter.qnt"))?.invariant("bounded")?;
///
/// // The model starts: `Counter.qnt` has an action `start(names)`.
/// model.start(&label!("start", names = Value::set(["a", "b"])))?;
///
/// // The code took a step, and so does the model.
/// model.follow(&label!("Add", name = "a", n = 2))?;
/// // The state of the code equals the state of the model.
/// model.compare(&view! { count["a"] = 2 })?;
///
/// // A step that the model does not have.
/// let refusal = model.follow(&label!("Add", name = "a", n = -1)).unwrap_err();
/// assert!(refusal.to_string().contains("the model has no step Add"));
/// # Ok(())
/// # }
/// ```
///
/// A refused step leaves the model in the state before it. The one exception is
/// [`Refusal::Invariant`]: the model took that step, and it is in the state
/// that breaks the invariant.
pub struct Follower {
    engine: Engine,
    invariants: Vec<String>,
    started: bool,
    taken: BTreeMap<String, u64>,
    compared: BTreeSet<String>,
}

impl Follower {
    /// Compile the model in the file `path` and load it. The module has the
    /// name of the file.
    ///
    /// This runs the program `quint`, which the nix dev shell has. Set
    /// `MOONPOOL_QUINT` to use another one. It takes about a second, so load
    /// a model once for a campaign, and [`start`](Self::start) it for each
    /// seed.
    ///
    /// # Errors
    ///
    /// When `quint` is missing, or when it refuses the model.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, LoadError> {
        Self::from_compiled(&compile(path.as_ref())?)
    }

    /// Load a model from the output of `quint compile --flatten false`.
    ///
    /// # Errors
    ///
    /// When `json` is not a compiled model.
    pub fn from_compiled(json: &str) -> Result<Self, LoadError> {
        Ok(Self {
            engine: Engine::load(json).map_err(LoadError::Model)?,
            invariants: Vec::new(),
            started: false,
            taken: BTreeMap::new(),
            compared: BTreeSet::new(),
        })
    }

    /// Judge the invariant `name`, a `val` of the model, in each state that
    /// the model enters.
    ///
    /// # Errors
    ///
    /// When the model has no such definition.
    pub fn invariant(mut self, name: &str) -> Result<Self, LoadError> {
        match self.engine.signature(name) {
            Some(signature) if !signature.action && signature.params.is_empty() => {
                self.invariants.push(name.to_owned());
                Ok(self)
            }
            _ => Err(LoadError::Model(format!(
                "the model has no invariant {name}: it must be a `val` of the module"
            ))),
        }
    }

    /// Enter the initial state that the action of `label` describes. An
    /// action `start` with parameters gives each seed its own topology.
    ///
    /// # Errors
    ///
    /// As [`follow`](Self::follow). The model has no state then.
    pub fn start(&mut self, label: &Label) -> Result<(), Refusal> {
        self.engine.clear();
        self.started = false;
        let result = self.take(label);
        self.started = result.is_ok();
        if result.is_err() {
            self.engine.clear();
        }
        result
    }

    /// Enter the initial state that the action `init` describes.
    ///
    /// # Errors
    ///
    /// As [`start`](Self::start).
    pub fn reset(&mut self) -> Result<(), Refusal> {
        self.start(&Label::new("init"))
    }

    /// Take the step that the code took.
    ///
    /// # Errors
    ///
    /// When the model has no such step in its state, when the label does not
    /// fit an action of the model, or when the step breaks an invariant.
    pub fn follow(&mut self, label: &Label) -> Result<(), Refusal> {
        if !self.started {
            return Err(Refusal::NotStarted);
        }
        self.take(label)?;
        *self.taken.entry(label.action.clone()).or_default() += 1;
        Ok(())
    }

    fn take(&mut self, label: &Label) -> Result<(), Refusal> {
        let args = self.arguments(label)?;
        let result = self.engine.run(&label.action, args);
        let unassigned = self.engine.unassigned();
        let refusal = match result {
            Err(why) => Refusal::Broken {
                what: label.to_string(),
                why,
            },
            Ok(Outcome::Choice) => Refusal::Choice {
                what: label.to_string(),
            },
            Ok(Outcome::Value(value)) if value != raw(&Value::Bool(true)) => Refusal::NoStep {
                label: label.clone(),
                state: self.state(),
            },
            Ok(Outcome::Value(_)) if !unassigned.is_empty() => Refusal::Broken {
                what: label.to_string(),
                why: format!("the action gives no value to {}", unassigned.join(", ")),
            },
            Ok(Outcome::Value(_)) => {
                self.engine.commit();
                self.started = true;
                return self.judge(label);
            }
        };
        self.engine.abandon();
        Err(refusal)
    }

    /// The arguments of `label`, in the order of the parameters.
    fn arguments(&self, label: &Label) -> Result<Vec<Raw>, Refusal> {
        let Some(signature) = self
            .engine
            .signature(&label.action)
            .filter(|signature| signature.action)
        else {
            return Err(Refusal::NoAction {
                action: label.action.clone(),
                known: self.engine.actions(),
            });
        };
        let names: BTreeSet<&String> = signature.params.iter().collect();
        if names != label.args.keys().collect() {
            return Err(Refusal::Arguments {
                label: label.clone(),
                params: signature.params.clone(),
            });
        }
        for (name, expected) in signature.params.iter().zip(&signature.types) {
            if !label.args.get(name).is_some_and(|v| expected.fits(v)) {
                return Err(Refusal::Type {
                    label: label.clone(),
                    param: name.clone(),
                    expected: expected.to_string(),
                });
            }
        }
        Ok(signature
            .params
            .iter()
            .filter_map(|name| label.args.get(name).map(raw))
            .collect())
    }

    fn judge(&mut self, label: &Label) -> Result<(), Refusal> {
        for name in self.invariants.clone() {
            if !self.holds(&name)? {
                return Err(Refusal::Invariant {
                    name,
                    label: label.clone(),
                    state: self.state(),
                });
            }
        }
        Ok(())
    }

    /// Compare the state of the code with the state of the model.
    ///
    /// # Errors
    ///
    /// The first place where they differ, with both values.
    pub fn compare(&mut self, view: &View) -> Result<(), Refusal> {
        for (place, code) in &view.entries {
            let model = self.at(place)?;
            if model.as_ref() != Some(&raw(code)) {
                return Err(Refusal::Differs {
                    place: place.clone(),
                    code: code.clone(),
                    model: match model {
                        Some(value) => Some(read(&value).map_err(|why| Refusal::Broken {
                            what: place.to_string(),
                            why,
                        })?),
                        None => None,
                    },
                });
            }
            if !self.compared.contains(&place.name) {
                self.compared.insert(place.name.clone());
            }
        }
        Ok(())
    }

    /// The value at `place`, or `None` when the variable has no such entry.
    fn at(&mut self, place: &Place) -> Result<Option<Raw>, Refusal> {
        let mut value = self.lookup(&place.name)?;
        for key in &place.keys {
            match entry(&value, key) {
                Some(next) => value = next,
                None => return Ok(None),
            }
        }
        Ok(Some(value))
    }

    /// The value of a variable or of a `val`.
    fn lookup(&mut self, name: &str) -> Result<Raw, Refusal> {
        if !self.started {
            return Err(Refusal::NotStarted);
        }
        if let Some(value) = self.engine.variable(name) {
            return Ok(value);
        }
        let known = self
            .engine
            .signature(name)
            .is_some_and(|signature| !signature.action && signature.params.is_empty());
        if !known {
            return Err(Refusal::Broken {
                what: name.to_owned(),
                why: "the model has no variable and no `val` of this name".into(),
            });
        }
        match self.engine.run(name, Vec::new()) {
            Ok(Outcome::Value(value)) => Ok(value),
            Ok(Outcome::Choice) => Err(Refusal::Choice {
                what: name.to_owned(),
            }),
            Err(why) => Err(Refusal::Broken {
                what: name.to_owned(),
                why,
            }),
        }
    }

    /// The value of the variable `name`, or of the `val` `name`, in the
    /// state of the model.
    ///
    /// # Errors
    ///
    /// When the model has neither, or when Quint fails to evaluate it.
    pub fn get(&mut self, name: &str) -> Result<Value, Refusal> {
        let value = self.lookup(name)?;
        read(&value).map_err(|why| Refusal::Broken {
            what: name.to_owned(),
            why,
        })
    }

    /// Whether the `val` `name` is true in the state of the model: an
    /// invariant, or a state that some seed must reach.
    ///
    /// Give the second kind to a `sometimes!` site of the walk, so that a
    /// campaign that never reaches the state fails:
    /// `sometimes!(model.holds("adopted")?, "the model reached adopted")`.
    ///
    /// # Errors
    ///
    /// When the model has no such `val`, or when it is not a boolean.
    pub fn holds(&mut self, name: &str) -> Result<bool, Refusal> {
        match self.get(name)? {
            Value::Bool(value) => Ok(value),
            other => Err(Refusal::Broken {
                what: name.to_owned(),
                why: format!("it is {other}, not a boolean"),
            }),
        }
    }

    /// The variables of the model with their values. Empty before the start.
    #[must_use]
    pub fn state(&self) -> BTreeMap<String, Value> {
        self.engine
            .variables
            .iter()
            .filter_map(|name| {
                let value = read(&self.engine.variable(name)?).ok()?;
                Some((name.clone(), value))
            })
            .collect()
    }

    /// How many times the model followed each action, over every start. An
    /// action that is missing here was judged by no seed.
    #[must_use]
    pub fn taken(&self) -> &BTreeMap<String, u64> {
        &self.taken
    }

    /// The variables that no view showed, over every start. The follower is
    /// blind to a fault in one of them until a later step depends on it.
    ///
    /// A view of one entry (`prom["a1"]`) counts for the whole variable: show
    /// the entries of every node.
    #[must_use]
    pub fn never_compared(&self) -> Vec<&str> {
        self.engine
            .variables
            .iter()
            .filter(|name| !self.compared.contains(*name))
            .map(String::as_str)
            .collect()
    }
}

/// What `moonpool-walk` calls.
impl Follow for Follower {
    fn start(&mut self, label: &Label) -> Result<(), String> {
        Self::start(self, label).map_err(|refusal| refusal.to_string())
    }

    fn follow(&mut self, label: &Label) -> Result<(), String> {
        Self::follow(self, label).map_err(|refusal| refusal.to_string())
    }

    fn compare(&mut self, view: &View) -> Result<(), String> {
        Self::compare(self, view).map_err(|refusal| refusal.to_string())
    }

    fn holds(&mut self, name: &str) -> Result<bool, String> {
        Self::holds(self, name).map_err(|refusal| refusal.to_string())
    }

    fn state(&self) -> State {
        Self::state(self)
    }

    fn restore(&mut self, state: &State) -> Result<(), String> {
        self.engine.set(state)?;
        self.started = true;
        Ok(())
    }
}

/// Why the model did not follow the code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The model has the action, but not from its state with these
    /// arguments. The code did something that the model forbids.
    NoStep {
        /// The step of the code.
        label: Label,
        /// The state of the model before the step.
        state: BTreeMap<String, Value>,
    },
    /// The state of the code is not the state of the model.
    Differs {
        /// Where.
        place: Place,
        /// What the code has.
        code: Value,
        /// What the model has, or `None` when it has no such entry.
        model: Option<Value>,
    },
    /// The step led the model to a state that breaks its own invariant.
    Invariant {
        /// The invariant.
        name: String,
        /// The step.
        label: Label,
        /// The state after the step.
        state: BTreeMap<String, Value>,
    },
    /// The model has no action of this name.
    NoAction {
        /// The name in the label.
        action: String,
        /// The actions of the model.
        known: Vec<String>,
    },
    /// The label does not name the parameters of the action.
    Arguments {
        /// The label.
        label: Label,
        /// The parameters of the action.
        params: Vec<String>,
    },
    /// An argument has another type than the parameter.
    Type {
        /// The label.
        label: Label,
        /// The parameter.
        param: String,
        /// Its type in the model.
        expected: String,
    },
    /// The model chose at random (`nondet`, `any`), so its answer is one of
    /// several. An action that the follower takes gets each choice as a
    /// parameter.
    Choice {
        /// The action or the definition.
        what: String,
    },
    /// Quint could not evaluate the action or the definition.
    Broken {
        /// The action or the definition.
        what: String,
        /// The error.
        why: String,
    },
    /// The model has no state: call [`Follower::start`] first.
    NotStarted,
}

/// The variables, one for each line.
fn write_state(f: &mut fmt::Formatter<'_>, state: &BTreeMap<String, Value>) -> fmt::Result {
    for (name, value) in state {
        write!(f, "\n  {name} = {value}")?;
    }
    Ok(())
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoStep { label, state } => {
                write!(f, "the model has no step {label} in its state:")?;
                write_state(f, state)
            }
            Self::Differs {
                place,
                code,
                model: Some(model),
            } => write!(f, "{place} is {code} in the code and {model} in the model"),
            Self::Differs {
                place,
                code,
                model: None,
            } => write!(
                f,
                "{place} is {code} in the code, and the model has no such entry"
            ),
            Self::Invariant { name, label, state } => {
                write!(f, "the step {label} breaks {name} in the model:")?;
                write_state(f, state)
            }
            Self::NoAction { action, known } => write!(
                f,
                "the model has no action {action}; it has {}",
                known.join(", ")
            ),
            Self::Arguments { label, params } => write!(
                f,
                "{label} does not fit the action {}({})",
                label.action,
                params.join(", ")
            ),
            Self::Type {
                label,
                param,
                expected,
            } => write!(f, "{label}: the model has {param}: {expected}"),
            Self::Choice { what } => write!(
                f,
                "{what} makes a choice (`nondet` or `any`) in the model: make the choice a parameter"
            ),
            Self::Broken { what, why } => write!(f, "Quint cannot evaluate {what}: {why}"),
            Self::NotStarted => write!(f, "the model has no state: start it first"),
        }
    }
}

impl std::error::Error for Refusal {}
