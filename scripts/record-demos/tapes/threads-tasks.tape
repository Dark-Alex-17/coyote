Output threads-tasks.gif
Output threads-tasks.txt

Hide
Type "coyote-demo --agent lead"
Enter
Wait+Screen /lead \. demo:demo-model/
Sleep 500ms
Show

Sleep 500ms
Type "Get the release ready"
Enter
Wait+Screen /jobs 1/
Sleep 1500ms

# Alt+T: the tasks pop-up.
Ctrl+]
Type "t"
Wait+Screen /Tasks/
Wait+Screen /slow_build/
Sleep 1500ms
Screenshot tasks.png
Sleep 1500ms
Escape
Sleep 500ms

# Alt+S: the thread picker.
Ctrl+]
Type "s"
Wait+Screen /Threads/
Wait+Screen /scout/
Sleep 1500ms
Down
Sleep 700ms
Enter
Wait+Screen /Thread: main/
Sleep 2500ms
Escape
Sleep 1s

Hide
Escape
Ctrl+C
Sleep 500ms
Ctrl+D
