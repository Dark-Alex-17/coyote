Output me.gif
Output me.txt
Set Width 1272
Set Height 744
Set WaitTimeout 120s

# ada joins the mesh off camera.
Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Type ".session parser-fix"
Enter
Wait+Screen /parser-fix \./
Type ".mesh on --yes"
Enter
Wait+Screen /Joined the mesh/
Type '.mesh status "Fix the flaky parser CI"'
Enter
Wait+Screen /Objective set/
Wait+Screen /mesh 1 online/
Ctrl+]
Type "m"
Wait+Screen /Received/
Shift+Tab
Wait+Screen /User ID/
Sleep 500ms
Show

Sleep 2500ms
# The status card trusted sessions can ask for; o changes its objective.
Down
Sleep 2500ms
Type "o"
Wait+Screen /Enter answer/
Sleep 1500ms
Type "Fix the flaky parser CI, then review the release notes"
Sleep 1s
Enter
Sleep 3500ms
# What the envoy answers from, steering, the settings it runs with, and the
# user ID.
Down
Sleep 3500ms
Down
Sleep 3500ms
Down
Sleep 3500ms
Down
Sleep 3500ms
Escape
Sleep 1s

Hide
Ctrl+D
