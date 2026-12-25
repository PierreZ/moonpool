/// Named counters: the smallest model of the tests of moonpool-quint.
module Counter {
  type Entry = { name: str, n: int }

  /// name: its count
  var count: str -> int
  /// every addition, in order
  var log: List[Entry]

  action start(names: Set[str]): bool = all {
    count' = names.mapBy(_ => 0),
    log' = [],
  }
  action init = start(Set("a", "b"))

  action Add(name: str, n: int): bool = all {
    n > 0,
    count' = count.set(name, count.get(name) + n),
    log' = log.append({ name: name, n: n }),
  }

  action step = {
    nondet name = count.keys().oneOf()
    nondet n = 1.to(3).oneOf()
    Add(name, n)
  }

  /// A step with a choice that its label does not name.
  action AddSome(name: str): bool = {
    nondet n = 1.to(3).oneOf()
    Add(name, n)
  }

  /// A step that gives `log` no value.
  action Forget(name: str): bool = count' = count.set(name, 0)

  val total = count.keys().fold(0, (sum, name) => sum + count.get(name))
  val bounded = total <= 10
  val busy = count.keys().forall(name => count.get(name) > 0)
}
