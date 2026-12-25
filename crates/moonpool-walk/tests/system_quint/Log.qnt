// -*- mode: Bluespec; -*-
/// Logs that append first and sync later. A crash may lose the entries that no
/// sync covered, the last ones first. The model of `tests/system.rs`.
module Log {
  /// log: how many entries it shows
  var log: int -> int
  /// log: how many entries a crash keeps for sure
  var synced: int -> int

  action start(names: Set[int]): bool = all {
    log' = names.mapBy(_ => 0),
    synced' = names.mapBy(_ => 0),
  }
  action init = start(Set(1, 2))

  action Append(n: int): bool = all {
    log' = log.setBy(n, l => l + 1),
    synced' = synced,
  }

  action Sync(n: int): bool = all {
    log' = log,
    synced' = synced.set(n, log.get(n)),
  }

  /// What a crash keeps is synced from then on: it was read from the disk.
  action Crash(n: int, kept: int): bool = all {
    synced.get(n) <= kept,
    kept <= log.get(n),
    log' = log.set(n, kept),
    synced' = synced.set(n, kept),
  }

  action step = {
    nondet n = log.keys().oneOf()
    nondet kept = 0.to(10).oneOf()
    any { Append(n), Sync(n), Crash(n, kept) }
  }

  /// Reachability: a crash may lose four entries of one log.
  val deep = log.keys().exists(n => log.get(n) >= synced.get(n) + 4)

  val syncedIsShown = log.keys().forall(n => synced.get(n) <= log.get(n))
}
