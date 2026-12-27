Output work-grants.txt

Hide
Type "coyote-demo --session planner"
Enter
Wait+Screen /Joined the mesh as/
Sleep 500ms
# Typed in one go, so the TUI never draws the user completion, which shows
# the whole user hash the leak scan refuses.
Type@0ms '.mesh work grant you --profiles review,summarize --concurrency 2 --max-queued 5 --run-timeout-secs 900 --label "my laptop" --yes'
Enter
Wait+Screen /Granted/
Sleep 500ms
Show

Type ".mesh work grants"
Enter
Wait+Screen /work grant\./
Sleep 1s
Screenshot work-grants.png
Sleep 500ms

Hide
Ctrl+D
