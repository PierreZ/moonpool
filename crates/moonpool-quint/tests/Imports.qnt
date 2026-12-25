/// The main module imports its variables: the follower would not see them.
module Clock {
  var time: int
}
module Imports {
  import Clock.*
  var x: int
  action init = all { x' = 0, time' = 0 }
  action Put(n: int): bool = all { x' = n, time' = time }
}
