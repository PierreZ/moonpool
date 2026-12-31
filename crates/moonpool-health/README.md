# moonpool-health

A shared object where each part of a system says if it is settled.

Each part holds one `Health` handle and sets its own state from its own facts:

| State | Meaning |
|-------|---------|
| `Settled` | Nothing to repair, nothing in flight, nothing planned |
| `Working` | Open work that this part does alone, now or later |
| `Stuck` | Open work that this part cannot close alone |

The parts form a tree. `report()` gives the worst state and each open item with
its path, and `changed(version)` waits for the next change. The same report
serves an operator in production and a test that waits for a healthy system.

```rust
use moonpool_health::{Health, State};

let machine = Health::new("machine-3");
machine.settled();

let replica = machine.child("replica");
replica.working("replica behind", "1200 of 1500");
assert_eq!(machine.report().state, State::Working);

// A drop closes the part and all its children.
drop(replica);
assert_eq!(machine.report().state, State::Settled);
```

The crate has no dependency, needs no runtime, and compiles on
`wasm32-unknown-unknown`: the pure core of a production system can hold a
`Health`. The facade has it as `moonpool::health`.

The guide is the chapter
[Health: Is the System Settled?](https://pierrez.github.io/moonpool/part3-building/38-health.html).
