#!/usr/bin/env bash
# No direct write of a killed process lands after its lock is free.
#
#   check-late-write.sh PROGRAM   the example `direct_writer` of moonpool-core
#
# A program that takes a lock on its directory relies on this: the next process
# that has the lock is alone on the files. The kernel does not wait for a direct
# write of io_uring when it ends a process, so the compio backend writes a direct
# file on a thread. This check freezes the disk below the file, kills the writer
# in the middle of its write, and asks for the lock.
#
# It needs root, for the mounts, and Linux.
set -euo pipefail

writer=$(realpath "$1")
work=$(mktemp -d)
pid=
frozen=

finish() {
  local code=$?
  trap - EXIT
  [ -z "$frozen" ] || fsfreeze --unfreeze "$work/outer" 2>/dev/null || true
  [ -z "$pid" ] || kill -KILL "$pid" 2>/dev/null || true
  [ -z "$pid" ] || wait "$pid" 2>/dev/null || true
  for at in "$work/outer/inner" "$work/outer"; do
    # A write that the freeze held can still end, and it uses the mount.
    for _ in $(seq 50); do
      mountpoint -q "$at" || break
      umount "$at" 2>/dev/null || sleep 0.1
    done
  done
  rm -rf --one-file-system "${work:?}"
  exit "$code"
}
trap finish EXIT
trap 'exit 130' INT TERM

fail() {
  echo "check-late-write: $*" >&2
  exit 1
}

# disk IMAGE MEBIBYTES AT: a new file system in a file.
disk() {
  truncate --size "$2M" "$1"
  mkfs.ext4 -q "$1"
  mkdir "$3"
  mount -o loop "$1" "$3"
}
disk "$work/outer.img" 128 "$work/outer"
# The disk of the writer is a file of the outer one, so a freeze of the outer one
# holds each write of the writer.
disk "$work/outer/inner.img" 32 "$work/outer/inner"
dir=$work/outer/inner

"$writer" "$dir" >"$work/log" 2>&1 &
pid=$!
for _ in $(seq 100); do
  ! grep -q '^writing' "$work/log" || break
  sleep 0.1
done
grep '^writing on IoUring' "$work/log" || fail "the writer is not on io_uring: $(cat "$work/log")"

# First the mark: a signal can come during the freeze.
frozen=1
fsfreeze --freeze "$work/outer"
sleep 1
kill -KILL "$pid"
sleep 1
! flock --nonblock "$dir/LOCK" true ||
  fail "the lock of the killed writer is free, and its write is not over"

fsfreeze --unfreeze "$work/outer"
frozen=
flock --timeout 20 "$dir/LOCK" true || fail "the write is over, and the lock is not free"
echo "check-late-write: the lock of a killed writer is free after its last write only"
