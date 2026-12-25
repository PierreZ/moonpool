# moonpool-machine

The shape of a role with no I/O: a state machine that deterministic tests can
crash at each point, and that a model can follow.

A role is a function of its state and of one input. It returns writes and
messages, and it shows its state.

| You write | For |
|-----------|-----|
| `Machine` | `boot` from the disk, one `step` for each input |
| `Durable` | what is on the disk, and which writes a crash may lose |
| `Networked` | which inputs are messages, and who gets each output |
| `Modeled` | the label of a step and the view of the state, for a model |
| `Host` | your store and your network |

`Driver` runs the role: it persists the writes of a step, then it sends the
messages. The messages of a `Step` are private, and `persisted()` gives them:
a loop of your own that calls it makes the promise that the writes are durable.
Production and the walk of `moonpool-walk` use the same
driver.

The crate has no dependency, and it compiles on `wasm32-unknown-unknown`: a
production crate depends on it. The tests use `moonpool-walk`, and
`moonpool-quint` for a model beside the walk.

The guide is the chapter
[Write a Role as a State Machine](https://pierrez.github.io/moonpool/part5-building-on-top/10-machines.html).
