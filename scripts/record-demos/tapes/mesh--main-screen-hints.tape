Output main-screen-hints.txt
Set Width 1272
Set Height 744
Set WaitTimeout 120s

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Type ".session parser-fix"
Enter
Wait+Screen /parser-fix \./
Sleep 500ms
Show

# After a mesh command the main screen points at Alt+M.
Type ".mesh on --yes"
Sleep 500ms
Enter
Wait+Screen /Joined the mesh/
Sleep 1s
Type '.mesh status "Fix the flaky parser CI"'
Sleep 500ms
Enter
Wait+Screen /Objective set/
Sleep 1500ms
Screenshot main-screen-hints.png
Sleep 500ms

Hide
Ctrl+D
