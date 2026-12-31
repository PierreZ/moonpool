# Summary

[Welcome](./welcome.md)
[Index](./index.md)
[Guide for AI Agents](./llms.md)

# Foreword

- [State of Moonpool](./foreword/01-state.md)

---

# Part I: Why Simulation Testing

- [The Case for Simulation](./part1-why/01-case-for-simulation.md)
- [Prevention vs Discovery](./part1-why/02-prevention-vs-discovery.md)
- [From Mocks to Simulation](./part1-why/03-mocks-to-simulation.md)
- [A Brief History](./part1-why/04-history.md)
- [Why Moonpool Exists](./part1-why/05-why-moonpool.md)

---

# Part II: Foundations

- [Determinism as a Foundation](./part2-foundations/01-determinism.md)
  - [The Single-Core Constraint](./part2-foundations/02-single-core.md)
  - [Seed-Driven Reproducibility](./part2-foundations/03-seeds.md)
  - [The Deterministic Executor](./part2-foundations/11-executor.md)
- [The Provider Pattern](./part2-foundations/04-provider-pattern.md)
  - [Quick Start: Swapping Implementations](./part2-foundations/05-providers-quickstart.md)
  - [Deep Dive: Why Providers Exist](./part2-foundations/06-providers-deepdive.md)
  - [The Six Providers](./part2-foundations/07-provider-traits.md)
- [Same Code in Production and Simulation](./part2-foundations/12-same-code.md)
- [System Under Test vs Test Driver](./part2-foundations/08-process-workload.md)
  - [Process: Your Server](./part2-foundations/09-process.md)
  - [Workload: Your Test Driver](./part2-foundations/10-workload.md)

---

# Part III: Building Simulations

- [Your First Simulation](./part3-building/01-first-simulation.md)
  - [Defining a Process](./part3-building/02-defining-process.md)
  - [Writing a Workload](./part3-building/03-writing-workload.md)
  - [Configuring the SimulationBuilder](./part3-building/04-simulation-builder.md)
  - [Running and Observing](./part3-building/05-running.md)
  - [Process Groups, Tags and Topology](./part3-building/27-process-groups.md)
  - [Changing the Deployment Mid-Run](./part3-building/34-deployment.md)
- [Chaos Testing vs Simulation](./part3-building/06-chaos-vs-simulation.md)
- [Chaos in Moonpool](./part3-building/07-chaos.md)
  - [Buggify: Fault Injection](./part3-building/08-buggify.md)
  - [hint!: Naming Fault Sites](./part3-building/29-hints.md)
  - [Swarm Testing: Masks and Budgets](./part3-building/28-swarm-testing.md)
  - [Attrition: Process Reboots](./part3-building/09-attrition.md)
  - [Correlated Outages and Self-Crashes](./part3-building/30-outages.md)
  - [Network Faults](./part3-building/10-network-faults.md)
  - [Storage Faults](./part3-building/11-storage-faults.md)
  - [Shards and the Fault Engine](./part3-building/33-aimed-faults.md)
  - [Testing the Fault Engine](./part3-building/36-testing-the-engine.md)
  - [CPU Time and Gray Failures](./part3-building/26-cpu-and-gray-failure.md)
  - [Custom Fault Injectors](./part3-building/31-custom-faults.md)
- [Assertions: Finding Bugs](./part3-building/12-assertions.md)
  - [Invariants vs Discovery vs Guidance](./part3-building/13-assertion-concepts.md)
  - [Always and Sometimes](./part3-building/14-always-sometimes.md)
  - [Numeric Assertions](./part3-building/15-numeric-assertions.md)
  - [Compound Assertions](./part3-building/16-compound-assertions.md)
- [Events and Invariants](./part3-building/17-events-and-invariants.md)
  - [Checking Runs Against a TLA+ Spec](./part3-building/35-trace-checking.md)
  - [A Quint Model Beside the Code](./part3-building/37-quint-follower.md)
- [Application Metrics](./part3-building/25-metrics.md)
- [Health: Is the System Settled?](./part3-building/38-health.md)
- [Designing Workloads That Find Bugs](./part3-building/19-designing-workloads.md)
- [Debugging a Failing Seed](./part3-building/20-debugging.md)
  - [Reproducing with FixedCount](./part3-building/21-reproducing.md)
  - [Reading the Event Trace](./part3-building/22-event-trace.md)
  - [Common Pitfalls](./part3-building/23-pitfalls.md)
- [Discovering Properties](./part3-building/24-discovering-properties.md)

---

# Part IV: Simulating Existing Applications

- [Using moonpool-sim Standalone](./part4-integration/01-standalone-sim.md)
  - [Where to Draw the Line](./part4-integration/02-mock-boundaries.md)
  - [Wiring a Web Service](./part4-integration/03-wiring-a-web-service.md)
  - [What You're Testing (and What You're Not)](./part4-integration/04-scope-and-tradeoffs.md)
- [Using Providers in Production](./part4-integration/05-production.md)
- [Migrating Existing Code to Providers](./part4-integration/06-migrating-existing-code.md)
- [Simulation in the Browser](./part4-integration/07-wasm.md)

---

# Part V: Raw Network Simulation

- [Simulating the Network](./part4-networking/01-simulating-network.md)
  - [Typed RPC with moonpool-rpc](./part4-networking/02-rpc.md)
  - [What moonpool-rpc Promises](./part4-networking/03-rpc-guarantees.md)
  - [Admission, Security and Derive](./part4-networking/04-rpc-operations.md)

---

# Part VI: Building on Top

- [Multiverse Exploration](./part5-building-on-top/01-exploration.md)
  - [The Exploration Problem](./part5-building-on-top/02-exploration-problem.md)
  - [The Frontier Controller](./part5-building-on-top/03-frontier-controller.md)
  - [Bounded Workers](./part5-building-on-top/04-bounded-workers.md)
  - [Exemplars and Continuations](./part5-building-on-top/05-exemplars-continuations.md)
  - [Multi-Seed Exploration](./part5-building-on-top/06-multi-seed.md)
  - [Exploring a Consensus Protocol](./part5-building-on-top/07-exploring-consensus.md)
- [A Crash-Aware Journal](./part5-building-on-top/08-journal.md)
- [A Random Walk over Pure State Machines](./part5-building-on-top/09-walk.md)
- [Write a Role as a State Machine](./part5-building-on-top/10-machines.md)

---

# Appendix

- [Assertion Reference](./appendix/01-assertion-reference.md)
- [Crate Map](./appendix/02-crate-map.md)
- [Configuration Reference](./appendix/03-configuration.md)
- [Fault Reference](./appendix/04-fault-reference.md)
- [Glossary](./appendix/05-glossary.md)
- [Sim Compatibility Checklist](./appendix/06-sim-compatibility.md)
- [Running Simulation Binaries with xtask](./appendix/08-xtask.md)
