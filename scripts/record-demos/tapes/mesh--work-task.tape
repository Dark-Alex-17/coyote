Output work-task.gif
Output work-task.txt

Hide
Type "coyote-demo --session planner"
Enter
Wait+Screen /Joined the mesh as/
Sleep 500ms
# Typed in one go, so the TUI never draws the user completion.
Type@0ms '.mesh work grant you --profiles notes --yes'
Enter
Wait+Screen /Granted/
# The hidden worker starts on Granted; this waits for its announce.
Sleep 10s
# The worker runs no named session, so the TAB menu offers it by hash after
# this session. The label lets the shown part name it as worker.
Type@0ms '.mesh session name '
Tab
Sleep 1s
Tab
Sleep 1s
Enter
Sleep 500ms
Type@0ms ' "worker"'
Enter
Wait+Screen /you \/ \w{8} is now you \/ worker/
# The worker started after this session announced, so it has not heard it
# and would not trust its replies to it; joining again announces it.
Type@0ms '.mesh off --yes'
Enter
Wait+Screen /Mesh is off/
Type@0ms '.mesh on --yes'
Enter
Sleep 4s
Type@0ms '.mesh people status worker'
Enter
Wait+Screen /caps: fetch, work/
Sleep 500ms
Show

Sleep 1s
Type '.mesh task send worker "Draft the release notes" --profile notes --yes'
Sleep 500ms
Enter
Wait+Screen /follows it/
Sleep 2s
Type ".mesh task list"
Sleep 500ms
Enter
Wait+Screen /you \/ worker \S \S+\s+\S accepted/
# The worker creates a box for the task's session before its run starts, so
# this waits for the toast of the answer rather than a fixed time.
Wait+Screen@4m /Answered task/
Sleep 1s
Type ".mesh task list"
Sleep 500ms
Enter
Wait+Screen /you \/ worker \S \S+\s+\S answered/
Sleep 2s
Type ".mesh messaging inbox"
Sleep 500ms
Enter
Wait+Screen /file: notes\.md/
Sleep 5s

Hide
Ctrl+D
