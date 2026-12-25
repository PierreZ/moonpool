# moonpool-quint

A [Quint](https://quint-lang.org) model that follows a test in the same
process: the code takes a step, the model takes the same step, and both must
have the same state. A wrong step is red where it happens, on every seed.

```rust
use moonpool_quint::{Follower, Value, label, view};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/Counter.qnt");
let mut model = Follower::load(path)?.invariant("bounded")?;
model.start(&label!("start", names = Value::set(["a", "b"])))?;

model.follow(&label!("Add", name = "a", n = 2))?; // the step of the code
model.compare(&view! { count["a"] = 2 })?; // the state of the code
# Ok(())
# }
```

`Follower::load` runs the program `quint` (in the nix dev shell, or the one
that `MOONPOOL_QUINT` names) and fails when it is missing.

This crate is not on crates.io, because the evaluator of Quint is not. It is
a dev-dependency of a test, never a part of a production build.
`moonpool-walk` and the other crates do not depend on it, except in tests.

The first user is `crates/moonpool-walk/tests/paxos.rs`. The guide is the
chapter [A Quint Model Beside the Code](../../book/src/part3-building/37-quint-follower.md).
