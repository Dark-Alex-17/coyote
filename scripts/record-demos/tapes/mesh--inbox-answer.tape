Output inbox-answer.gif
Output inbox-answer.txt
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
Shift+Tab
Wait+Screen /Received/
Wait+Screen /Inbox ●/
Sleep 500ms
Show

Sleep 1s
# ben's question reached ada's envoy, which passed it on to her.
Sleep 2s
Down
Sleep 700ms
Down
Sleep 700ms
Down
Sleep 700ms
Down
Sleep 2500ms
Type "a"
Wait+Screen /Enter select/
Sleep 2s
Enter
Wait+Screen /Your answer/
Sleep 1s
Type "Wait for my merge, I'll push it within the hour."
Sleep 1500ms
Ctrl+S
Sleep 6s
Escape
Sleep 1s

Hide
Ctrl+D
