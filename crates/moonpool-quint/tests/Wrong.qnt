/// Quint refuses this model: a sum of a string and an integer.
module Wrong {
  var x: int
  action init = x' = "a" + 1
}
