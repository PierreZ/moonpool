//! The follower on a small model: what it accepts, and each way it refuses.

use std::path::PathBuf;

use moonpool_quint::{Follower, Label, LoadError, Refusal, Value, label, record, view};

fn model(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name)
}

fn counter() -> Follower {
    let mut model = Follower::load(model("Counter.qnt"))
        .and_then(|model| model.invariant("bounded"))
        .expect("the model loads");
    model
        .start(&label!("start", names = Value::set(["a", "b"])))
        .expect("the model starts");
    model
}

#[test]
fn the_model_takes_the_steps_of_the_code() {
    let mut model = counter();
    model
        .follow(&label!("Add", name = "a", n = 2))
        .expect("a step");
    model
        .follow(&label!("Add", n = 3, name = "b"))
        .expect("a step");
    model
        .compare(&view! {
            count = Value::map([("a", 2), ("b", 3)]),
            count["a"] = 2,
            log[1] = record! { name: "b", n: 3 },
            log[0]["n"] = 2,
            total = 5,
        })
        .expect("the same state");
    assert_eq!(model.get("total"), Ok(Value::Int(5)));
    assert_eq!(model.holds("busy"), Ok(true));
    assert_eq!(model.taken().get("Add"), Some(&2));
    assert_eq!(model.never_compared(), [] as [&str; 0]);

    // A new seed starts from nothing, with its own topology.
    model
        .start(&label!("start", names = Value::set(["c"])))
        .expect("a start");
    assert_eq!(model.state()["count"], Value::map([("c", 0)]));
    assert_eq!(
        model.get("total"),
        Ok(Value::Int(0)),
        "no value of the old state"
    );
    model.reset().expect("`init` is a start too");
    assert_eq!(model.state()["count"], Value::map([("a", 0), ("b", 0)]));
}

#[test]
fn a_step_that_the_model_does_not_have_is_refused() {
    let mut model = counter();
    model
        .follow(&label!("Add", name = "a", n = 2))
        .expect("a step");
    let before = model.state();
    let refusal = model
        .follow(&label!("Add", name = "a", n = 0))
        .expect_err("n must be positive");
    assert!(matches!(refusal, Refusal::NoStep { .. }), "{refusal}");
    let text = refusal.to_string();
    assert!(
        text.contains(r#"no step Add(n = 0, name = "a")"#)
            && text.contains(r#"count = Map("a" -> 2, "b" -> 0)"#),
        "{text}"
    );
    // A refusal changes nothing: the model goes on from the state before.
    assert_eq!(model.state(), before);
    model
        .follow(&label!("Add", name = "a", n = 1))
        .expect("a step");
    assert_eq!(model.get("total"), Ok(Value::Int(3)));
}

#[test]
fn a_view_that_differs_names_the_place_and_both_values() {
    let mut model = counter();
    model
        .follow(&label!("Add", name = "a", n = 2))
        .expect("a step");
    let text = |view| model.compare(&view).expect_err("they differ").to_string();
    let mut text = text;
    assert_eq!(
        text(view! { total = 2, count["a"] = 3 }),
        r#"count["a"] is 3 in the code and 2 in the model"#
    );
    assert_eq!(
        text(view! { count["z"] = 0 }),
        r#"count["z"] is 0 in the code, and the model has no such entry"#
    );
    // A value of another type is a difference, not a crash.
    assert_eq!(
        text(view! { count["a"] = "2" }),
        r#"count["a"] is "2" in the code and 2 in the model"#
    );
    assert!(text(view! { cuont = 0 }).contains("no variable and no `val`"));
}

#[test]
fn a_step_that_breaks_an_invariant_is_refused() {
    let mut model = counter();
    model
        .follow(&label!("Add", name = "a", n = 10))
        .expect("a step");
    let refusal = model
        .follow(&label!("Add", name = "b", n = 1))
        .expect_err("the total is 11");
    assert!(
        matches!(&refusal, Refusal::Invariant { name, .. } if name == "bounded"),
        "{refusal}"
    );
    // The model took the step: its state shows what is broken.
    assert_eq!(model.get("total"), Ok(Value::Int(11)));
}

#[test]
fn a_label_that_does_not_fit_the_model_is_refused() {
    let mut model = counter();
    let mut text = |label: Label| model.follow(&label).expect_err("refused").to_string();
    assert!(text(label!("Sub", name = "a")).contains("no action Sub; it has Add, AddSome"));
    assert!(text(label!("Add", name = "a")).contains("does not fit the action Add(name, n)"));
    assert!(text(label!("Add", name = "a", k = 1)).contains("does not fit"));
    assert!(
        text(label!("total")).contains("no action total"),
        "a `val` is no step"
    );
    // A name that the model does not know, and an argument of another type.
    // A negated guard and an assignment would both accept the second one.
    assert!(text(label!("Add", name = "z", n = 1)).contains("cannot evaluate"));
    assert!(text(label!("Add", name = "a", n = "1")).contains("the model has n: int"));
    // The model is still sound after each of them.
    model
        .follow(&label!("Add", name = "a", n = 1))
        .expect("a step");
    assert_eq!(model.get("total"), Ok(Value::Int(1)));
}

#[test]
fn an_action_that_leaves_something_open_is_refused() {
    let mut model = counter();
    let choice = model
        .follow(&label!("AddSome", name = "a"))
        .expect_err("a `nondet`");
    assert!(matches!(choice, Refusal::Choice { .. }), "{choice}");
    let choice = model.follow(&label!("step")).expect_err("a `nondet`");
    assert!(matches!(choice, Refusal::Choice { .. }), "{choice}");
    let open = model
        .follow(&label!("Forget", name = "a"))
        .expect_err("no log");
    assert!(open.to_string().contains("no value to log"), "{open}");
}

#[test]
fn a_model_that_did_not_start_follows_nothing() {
    let mut model = Follower::load(model("Counter.qnt")).expect("the model loads");
    let step = label!("Add", name = "a", n = 1);
    assert_eq!(model.follow(&step), Err(Refusal::NotStarted));
    assert_eq!(
        model.compare(&view! { total = 0 }),
        Err(Refusal::NotStarted)
    );
    // A start that fails leaves no state of the run before.
    model.reset().expect("a start");
    assert!(model.start(&label!("start", names = 3)).is_err());
    assert_eq!(model.follow(&step), Err(Refusal::NotStarted));
    assert!(model.state().is_empty());
}

#[test]
fn a_file_that_is_no_model_does_not_load() {
    let error = |result: Result<Follower, LoadError>| match result {
        Ok(_) => panic!("it loads"),
        Err(error) => error,
    };
    let refused = |file: &str| match error(Follower::load(model(file))) {
        LoadError::Refused(why) => why,
        other => panic!("quint refuses it: {other}"),
    };
    assert!(refused("Missing.qnt").contains("Missing.qnt"));
    let why = refused("Wrong.qnt");
    assert!(
        why.contains("Wrong.qnt:4: ") && why.contains("unify"),
        "{why}"
    );
    assert!(matches!(
        error(Follower::from_compiled("{}")),
        LoadError::Model(_)
    ));
    // Two shapes that the follower would judge only in part.
    for (file, why) in [
        ("Imports.qnt", "the module Imports has an import"),
        ("Sequence.qnt", "the action Twice uses `then`"),
    ] {
        let error = error(Follower::load(model(file)));
        assert!(matches!(error, LoadError::Model(_)), "{error}");
        assert!(error.to_string().contains(why), "{error}");
    }
    let unknown = Follower::load(model("Counter.qnt")).and_then(|model| model.invariant("bonded"));
    assert!(error(unknown).to_string().contains("no invariant bonded"));
}
