/// `Twice` is two steps: the state between them would have no judge.
module Sequence {
  var x: int
  action init = x' = 0
  action Add(n: int): bool = x' = x + n
  action Twice(n: int): bool = Add(n).then(Add(n))
}
