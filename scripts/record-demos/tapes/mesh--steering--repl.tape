Output steering.gif
Output steering.txt

Hide
Type "coyote-demo --repl --session planner"
Enter
Wait+Screen /Joined the mesh as/
Sleep 500ms
Show

Sleep 500ms
Type ".mesh steering grant user you"
Sleep 500ms
Enter
Wait+Screen /steer your working model\?/
Sleep 4s
Type "y"
Sleep 500ms
Enter
Wait+Screen /Granted you steering/
Sleep 3s

Hide
Ctrl+L
Sleep 1s
Show

Sleep 500ms
Type ".mesh steering autonomous on"
Sleep 500ms
Enter
Wait+Screen /Autonomous turns are on/
Wait+Screen /Steer from/
Wait+Screen /go ahead with the shared fixtures\./
Wait+Screen /your model answered/
Wait+Screen /steered this session/
Sleep 4s

Hide
Ctrl+L
Sleep 1s
Show

Sleep 500ms
Type ".mesh steering log"
Sleep 500ms
Enter
Wait+Screen /answered by your model/
Sleep 4s

Hide
Ctrl+D
