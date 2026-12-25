//! The link between a role and its model: [`Modeled`], and what a model
//! answers: [`Follow`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use crate::{Label, Machine, Value, View, WriteOf};

/// What a step of a role did, once it is durable.
pub struct Done<'a, M: Machine> {
    /// The input that caused the step, when the host kept a copy. The walk
    /// keeps one, and a production loop does not. `None` also for the work of
    /// [`Machine::more`].
    pub input: Option<&'a M::Input>,
    /// What the step wrote.
    pub writes: &'a [WriteOf<M>],
    /// What the step sends now.
    pub outputs: &'a [M::Output],
}

/// A role that shows what a model needs to follow it.
///
/// The three methods look at the real role and at what it did. They compute
/// nothing: a label that says what the role should do hides its bugs.
pub trait Modeled: Machine {
    /// The actions of the model that the step took, in order, each with every
    /// argument. `self` is the role after the step.
    ///
    /// No label means that the model has nothing to do: a repeated message, a
    /// refusal. The [`view`](Self::view) is compared after such a step too.
    fn labels(&self, done: &Done<'_, Self>) -> Vec<Label> {
        let _ = done;
        Vec::new()
    }

    /// The part of the state of the role that the model has too: its own
    /// entries, `prom[me]`. It is compared after each step and after each boot.
    fn view(&self) -> View {
        View::new()
    }

    /// The actions of the model when the role crashes. `disk` is what the
    /// crash left.
    ///
    /// No label (the default) is a claim: the model loses nothing in this
    /// crash. The view after the next boot checks it. A role that shows a part
    /// of its memory must give a label here, and the action of the model then
    /// says what a crash keeps.
    fn crash(config: &Self::Config, disk: &Self::Disk) -> Vec<Label> {
        let _ = (config, disk);
        Vec::new()
    }
}

/// The variables of a model, by name.
pub type State = BTreeMap<String, Value>;

/// A model that takes the steps that the code took. `moonpool-quint` has the
/// one for Quint, and `moonpool-walk` calls it.
///
/// Each error is the text for the reader of the test: what the code did, and
/// what the model has.
pub trait Follow {
    /// Enter the initial state that the action `label` gives.
    ///
    /// # Errors
    ///
    /// When the model has no such initial state.
    fn start(&mut self, label: &Label) -> Result<(), String>;

    /// Take the step `label`.
    ///
    /// # Errors
    ///
    /// When the model has no such step in its state, or when the step breaks
    /// an invariant of the model.
    fn follow(&mut self, label: &Label) -> Result<(), String>;

    /// Compare what the code shows with the state of the model.
    ///
    /// # Errors
    ///
    /// Where they differ.
    fn compare(&mut self, view: &View) -> Result<(), String>;

    /// Whether the definition `name` is true in the state of the model.
    ///
    /// # Errors
    ///
    /// When the model has no such definition, or when it is not a boolean.
    fn holds(&mut self, name: &str) -> Result<bool, String>;

    /// The state of the model.
    fn state(&self) -> State;

    /// Enter `state`, with a value for each variable: for a trace that starts
    /// in the middle.
    ///
    /// # Errors
    ///
    /// When `state` does not have the variables of the model.
    fn restore(&mut self, state: &State) -> Result<(), String>;
}

/// One model that several walks share: each walk starts it again. The test
/// keeps a clone, and reads the model once the walks are done.
impl<F: Follow + ?Sized> Follow for Rc<RefCell<F>> {
    fn start(&mut self, label: &Label) -> Result<(), String> {
        self.borrow_mut().start(label)
    }

    fn follow(&mut self, label: &Label) -> Result<(), String> {
        self.borrow_mut().follow(label)
    }

    fn compare(&mut self, view: &View) -> Result<(), String> {
        self.borrow_mut().compare(view)
    }

    fn holds(&mut self, name: &str) -> Result<bool, String> {
        self.borrow_mut().holds(name)
    }

    fn state(&self) -> State {
        self.borrow().state()
    }

    fn restore(&mut self, state: &State) -> Result<(), String> {
        self.borrow_mut().restore(state)
    }
}
