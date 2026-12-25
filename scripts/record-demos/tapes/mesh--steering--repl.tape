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
Wait+Screen /asks:/
Sleep 3s
Type ".mesh envoy questions"
Sleep 500ms
Enter
Wait+Screen /Waiting for YOU \(1\)/
Sleep 3s

Hide
Ctrl+L
Sleep 1s
Show

Sleep 500ms
Type ".mesh envoy answer "
Tab
Sleep 500ms
Type ` "Yes, go ahead."`
Sleep 500ms
Enter
Wait+Screen /Answered /
Sleep 3s
Type ".mesh steering log"
Sleep 500ms
Enter
Wait+Screen /answered by you/
Sleep 4s

Hide
Ctrl+D
