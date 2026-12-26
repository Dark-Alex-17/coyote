Output compose.gif
Output compose.txt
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
# ben rejoins once more about ten seconds after his first rejoin.
Sleep 15s
Show

Sleep 1500ms
# n opens the compose dialog: what to send, then whom and what.
Type "n"
Wait+Screen /What do you want to send/
Sleep 2s
Enter
Wait+Screen /type to search/
Sleep 1500ms
Enter
Sleep 1500ms
Type "When do you plan to cut the release? I'd like the parser fix in it."
Sleep 1500ms
Ctrl+S
Wait+Screen /Run this\?/
Sleep 2s
Up
Sleep 700ms
Enter
Sleep 3s
# ben's envoy answers from his brief.
Wait+Screen /Inbox ●/
Sleep 1500ms
Down
Sleep 500ms
Down
Sleep 500ms
Down
Sleep 500ms
Down
Sleep 4s
Escape
Sleep 1s

Hide
Ctrl+D
