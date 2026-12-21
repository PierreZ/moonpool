#!/bin/bash
# .claude/hooks/on-stop.sh
# Only do this in a cloud session
[ "$CLAUDE_CODE_REMOTE" = "true" ] || exit 0
cd "$CLAUDE_PROJECT_DIR" || exit 2
# One log and one count of tries for each checkout
state=/tmp/check-$(printf %s "$PWD" | cksum | cut -d" " -f1)
# Your checks pass, so Claude can stop
if bash scripts/check.sh > "$state.log" 2>&1 < /dev/null; then
  rm -f "$state.tries"; exit 0
fi
# Still failing after three tries, so let Claude stop
echo try >> "$state.tries"
if [ "$(wc -l < "$state.tries")" -gt 3 ]; then
  rm -f "$state.tries"
  echo '{"systemMessage": "scripts/check.sh is still failing after three tries"}'
  exit 0
fi
# Show Claude what failed, and send it back
echo "scripts/check.sh failed:" >&2
tail -n 80 "$state.log" | tail -c 8000 >&2
echo "If a check is wrong or you can't reach something, don't work around it. Say what's blocking you." >&2
echo "Checks failed"
exit 2
