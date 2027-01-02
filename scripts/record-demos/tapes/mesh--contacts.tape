Output contacts.gif
Output contacts.txt
Set Width 1272
Set Height 744
Set WaitTimeout 120s

# ada joins the mesh off camera and waits until she hears ben.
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
Tab
Tab
Wait+Screen /UNTRUSTED \(1\)/
Sleep 500ms
Show

Sleep 1500ms
# ben is heard but not trusted yet.
Down
Sleep 600ms
Down
Sleep 600ms
Down
Sleep 600ms
Down
Sleep 2s
Type "t"
Wait+Screen /Run this\?/
Sleep 2s
Up
Sleep 700ms
Enter
Wait+Screen /Trusted /
Sleep 2s
# r names him, so every tab shows Ben instead of a hash.
Type "r"
Wait+Screen /Your name for/
Sleep 1s
Type "Ben"
Sleep 800ms
Enter
Wait+Screen /is now Ben/
Sleep 2s
# Back down to his session: Enter fetches its status card; p pins it.
Down
Sleep 400ms
Down
Sleep 400ms
Down
Sleep 400ms
Down
Sleep 1s
Enter
Wait+Screen /Ship the release notes/
Sleep 3s
Type "p"
Sleep 2500ms
# Space lists everything that can be done with him.
Space
Sleep 4s
Escape
Sleep 1s
Escape
Sleep 1s

Hide
Ctrl+D
