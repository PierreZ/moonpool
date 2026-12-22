#!/usr/bin/env bash
# The gate that a change passes before its author says it is done: cargo fmt, clippy
# and the unit tests of every crate. The Stop hook (.claude/hooks/on-stop.sh) runs it in
# a cloud session, and the `checks` job of rust.yml runs it on every pull request that
# changes Rust.
#
# It runs from a fresh clone on Ubuntu. It runs every check, prints the list of the
# checks that failed, and exits 1 if one failed. It leaves to CI what takes minutes: the
# integration tests, the doctests, the portability builds, the simulations and the site.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

# Claude Code on the web has no Nix at first.
if ! command -v nix >/dev/null 2>&1; then
  if [ "${CLAUDE_CODE_REMOTE:-}" = "true" ]; then
    sudo apt-get install -y nix-bin >/dev/null 2>&1 \
      || { sudo apt-get update >/dev/null 2>&1; sudo apt-get install -y nix-bin >/dev/null 2>&1; }
  fi
  if ! command -v nix >/dev/null 2>&1; then
    echo "check.sh: nix is missing. See AGENTS.md (Environment)" >&2
    exit 1
  fi
fi
case "${NIX_CONFIG:-}" in
  *flakes*) ;;
  *) export NIX_CONFIG="${NIX_CONFIG:+$NIX_CONFIG
}experimental-features = nix-command flakes" ;;
esac
if [ -z "${NIX_SSL_CERT_FILE:-}" ] && [ -f /root/.ccr/ca-bundle.crt ]; then
  export NIX_SSL_CERT_FILE=/root/.ccr/ca-bundle.crt
fi

failed=()
run() {
  local name=$1
  shift
  echo "== $name"
  if ! "$@"; then
    failed+=("$name")
  fi
}
dev() { nix develop --command "$@"; }

run "cargo fmt" dev cargo fmt --all -- --check
run "cargo clippy" dev cargo clippy -- --deny warnings
run "cargo clippy, the tests of moonpool-sim" dev cargo clippy -p moonpool-sim --no-default-features --all-targets -- --deny warnings
run "unit tests" dev cargo nextest run --lib --bins

echo
if [ ${#failed[@]} -eq 0 ]; then
  echo "check.sh: every check passed"
  exit 0
fi
echo "check.sh: ${#failed[@]} check(s) failed:"
printf '  - %s\n' "${failed[@]}"
exit 1
