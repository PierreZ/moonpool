// -*- mode: Bluespec; -*-
/// Single-decree Paxos, after Lamport's `Paxos.tla`.
///
/// Every message ever sent stays in its set, so a message that is lost, late
/// or repeated needs no step here. A crash needs no step either: an
/// acceptor's promise and vote are on its disk, so a crash changes nothing.
/// Ballots and values are positive, and 0 stands for "none".
///
/// The walk of `tests/paxos.rs` drives the code, and this model follows each
/// of its steps. So each action takes every choice as a parameter. `step`
/// picks them for the simulator and the model checkers of Quint:
///
///     quint run Paxos.qnt --invariant safe
module Paxos {
  type Promised = { acc: int, bal: int, vbal: int, vval: int }
  type Proposed = { bal: int, value: int }
  type Voted = { acc: int, bal: int, value: int }

  /// the acceptors of this run
  var acceptors: Set[int]
  /// acceptor: the highest ballot that it promised or voted at
  var prom: int -> int
  /// acceptor: the ballot and the value of its last vote
  var vbal: int -> int
  var vval: int -> int
  /// the ballots that a proposer opened
  var opened: Set[int]
  /// the messages sent
  var promises: Set[Promised]
  var proposals: Set[Proposed]
  var votes: Set[Voted]

  def quorum(s: Set[int]): bool =
    s.subseteq(acceptors) and 2 * s.size() > acceptors.size()

  action start(names: Set[int]): bool = all {
    acceptors' = names,
    prom' = names.mapBy(_ => 0),
    vbal' = names.mapBy(_ => 0),
    vval' = names.mapBy(_ => 0),
    opened' = Set(),
    promises' = Set(),
    proposals' = Set(),
    votes' = Set(),
  }
  action init = start(Set(0, 1, 2))

  /// A proposer opens the ballot `b`, that no proposer used before.
  action Open(b: int): bool = all {
    b > 0,
    not(opened.contains(b)),
    opened' = opened.union(Set(b)),
    acceptors' = acceptors, prom' = prom, vbal' = vbal, vval' = vval,
    promises' = promises, proposals' = proposals, votes' = votes,
  }

  /// The acceptor `a` promises the ballot `b`, and reports its vote.
  action Promise(a: int, b: int, vb: int, vv: int): bool = all {
    opened.contains(b),
    b > prom.get(a),
    vb == vbal.get(a),
    vv == vval.get(a),
    prom' = prom.set(a, b),
    promises' = promises.union(Set({ acc: a, bal: b, vbal: vb, vval: vv })),
    acceptors' = acceptors, vbal' = vbal, vval' = vval,
    opened' = opened, proposals' = proposals, votes' = votes,
  }

  /// The proposer of the ballot `b` counted the promises of `from`, a
  /// quorum, and proposes `v`: the value of the highest vote that they
  /// report, or any value when they report none.
  action Propose(b: int, from: Set[int], v: int): bool = {
    val counted = promises.filter(p => p.bal == b and from.contains(p.acc))
    val voted = counted.filter(p => p.vbal > 0)
    all {
      v > 0,
      quorum(from),
      from.forall(a => counted.exists(p => p.acc == a)),
      voted == Set() or voted.exists(p => p.vval == v and voted.forall(q => p.vbal >= q.vbal)),
      not(proposals.exists(p => p.bal == b)),
      proposals' = proposals.union(Set({ bal: b, value: v })),
      acceptors' = acceptors, prom' = prom, vbal' = vbal, vval' = vval,
      opened' = opened, promises' = promises, votes' = votes,
    }
  }

  /// The acceptor `a` votes for the proposal of `v` at the ballot `b`,
  /// unless it promised a higher ballot.
  action Vote(a: int, b: int, v: int): bool = all {
    proposals.contains({ bal: b, value: v }),
    b >= prom.get(a),
    prom' = prom.set(a, b),
    vbal' = vbal.set(a, b),
    vval' = vval.set(a, v),
    votes' = votes.union(Set({ acc: a, bal: b, value: v })),
    acceptors' = acceptors, opened' = opened,
    promises' = promises, proposals' = proposals,
  }

  action step = any {
    { nondet b = 1.to(4).oneOf() Open(b) },
    {
      nondet a = acceptors.oneOf()
      nondet b = 1.to(4).oneOf()
      Promise(a, b, vbal.get(a), vval.get(a))
    },
    {
      nondet b = 1.to(4).oneOf()
      nondet from = acceptors.powerset().oneOf()
      nondet v = 1.to(4).oneOf()
      Propose(b, from, v)
    },
    all {
      proposals != Set(),
      nondet a = acceptors.oneOf()
      nondet p = proposals.oneOf()
      Vote(a, p.bal, p.value)
    },
  }

  /// The values that a quorum voted for at one ballot.
  val chosen: Set[int] = proposals
    .filter(p => quorum(votes.filter(v => v.bal == p.bal).map(v => v.acc)))
    .map(p => p.value)

  val agreement = chosen.size() <= 1
  /// An acceptor votes at no ballot above its promise.
  val promiseCoversVote = acceptors.forall(a => vbal.get(a) <= prom.get(a))
  val safe = agreement and promiseCoversVote

  /// Reachability: a proposer took the value of a lower ballot.
  val adopted = proposals.exists(p => proposals.exists(q => p.bal > q.bal and p.value == q.value))
  /// Reachability: two acceptors hold votes for two values, and none is chosen.
  /// The next proposer must take the value of the higher ballot.
  val split = chosen == Set() and acceptors.exists(a => acceptors.exists(c =>
    vbal.get(a) > 0 and vbal.get(c) > vbal.get(a) and vval.get(a) != vval.get(c)))
  val neverSplit = not(split)
  /// No run reaches it: the control of the tests that must reach a state.
  val disagreement = not(agreement)
}
