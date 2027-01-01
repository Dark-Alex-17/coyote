Output steering.gif
Output steering.txt

Hide
Type "coyote-demo --session planner"
Enter
Wait+Screen /your turn/
Type ".mesh on --yes"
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
Wait+Screen /Granted you steering/
Sleep 2s
Type ".mesh steering autonomous on"
Sleep 500ms
Enter
Wait+Screen /Autonomous turns are on/
Wait+Screen /Steer from/
Wait+Screen /go ahead with the shared fixtures\./
Sleep 2s
# Alt+A: the notifications, where the steer and the model's answer are told.
Ctrl+]
Type "a"
Wait+Screen /your model answered/
Sleep 4s
Escape
Sleep 1s
Type ".mesh steering log"
Sleep 500ms
Enter
Wait+Screen /answered by your model/
Sleep 4s

Hide
Ctrl+D
