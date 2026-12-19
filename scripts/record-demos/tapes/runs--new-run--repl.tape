Output new-run.gif
Output new-run.txt

Hide
Type "seed-runs && clear && coyote-demo --repl"
Enter
Wait+Screen /Welcome to coyote/
Sleep 500ms
Show

Sleep 500ms
Type `.runs submit --run-group reviews --run-label summary "Summarise the open pull requests"`
Enter
Wait+Screen /Queued run/
Sleep 3s
Type ".list runs"
Enter
Wait+Screen /summary/
Sleep 3s

Hide
Ctrl+D
