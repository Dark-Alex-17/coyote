Output requests.gif
Output requests.txt
Set Width 1272
Set Height 744
Set WaitTimeout 120s

# ada joins the mesh, then trusts ben and names him from the Contacts tab,
# off camera.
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
Down
Down
Down
Down
Type "t"
Wait+Screen /Run this\?/
Up
Enter
Wait+Screen /Trusted /
Type "r"
Wait+Screen /Your name for/
Type "Ben"
Enter
Wait+Screen /is now Ben/
Shift+Tab
Wait+Screen /All 0/
Wait+Screen /Files 1/
Sleep 500ms
Show

Sleep 1s
# ben's request for two files has arrived.
Sleep 2s
# The Files filter, then all requests again.
Type "3"
Sleep 1500ms
Type "1"
Sleep 1500ms
Down
Sleep 700ms
Down
Sleep 700ms
Down
Sleep 2500ms
# Enter opens the grant dialog; Down picks two hours.
Enter
Wait+Screen /Enter select/
Sleep 2s
Down
Sleep 1500ms
Enter
Sleep 5s
Escape
Sleep 1s

Hide
Ctrl+D
