Output actions-menu.gif
Output actions-menu.txt

Hide
Type "seed-runs && clear && coyote-demo --repl"
Enter
Wait+Screen /Welcome to coyote/
Sleep 500ms
Show

Sleep 500ms
Type ".runs show 1"
Enter
Wait+Screen /last lines of log/
Sleep 3s
Type ".runs rerun 1"
Enter
Wait+Screen /rerun of 1/
Sleep 1500ms
Type ".runs wait 6"
Enter
Wait+Screen /ended: success/
Sleep 2500ms

Hide
Ctrl+D
