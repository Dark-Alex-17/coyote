Output steering-screens.gif
Output steering-screens.txt
Set Width 1272
Set Height 744
Set WaitTimeout 120s

# ada joins the mesh, then trusts ben and names him from the Contacts tab,
# off camera. The wait lets ben's second rejoin redraw the list, which can
# move the cursor, before it goes from the top to his row.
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
Sleep 12s
Up
Up
Up
Up
Up
Down
Down
Down
Wait+Screen /Sessions +ben/
Sleep 500ms
Show

Sleep 1500ms
# S asks before ben may steer: a blank At most keeps the config's bound.
Type "S"
Wait+Screen /At most/
Sleep 4s
Enter
Wait+Screen /Granted/
Wait+Screen /steers/
Sleep 3s
# Space lists his actions: S changes the grant and s takes it back.
Space
Wait+Screen /Take back/
Sleep 4s
Escape
Sleep 1s
# o on one of his sessions offers to keep it out of steering.
Down
Sleep 1s
Type "o"
Wait+Screen /out of steering/
Sleep 3s
Escape
Sleep 1s
# The Me tab's Steering row: the opt-in, this session's switch and autonomous turns.
Tab
Tab
Wait+Screen /This session/
Sleep 1500ms
Down
Sleep 400ms
Down
Sleep 400ms
Down
Wait+Screen /Opt-in/
Sleep 3s
# ben's proposal reached ada's envoy, which filed it as a steer for her model.
Tab
Hide
Wait+Screen /no turn yet/
Show
Sleep 1s
Down
Sleep 400ms
Down
Sleep 400ms
Down
Wait+Screen /Steering/
Sleep 4s
# a on the Steering row turns autonomous turns on, so the model takes the steer.
Shift+Tab
Wait+Screen /This session/
Sleep 1s
Down
Sleep 300ms
Down
Sleep 300ms
Down
Wait+Screen /Opt-in/
Sleep 1s
Type "a"
Wait+Screen /answered by your model/
Sleep 3s
# v cycles the Inbox views to Steers, the settled ones.
Tab
Wait+Screen /Received/
Type "v"
Sleep 500ms
Type "v"
Wait+Screen /answered by your model/
Sleep 1s
Down
Sleep 400ms
Down
Sleep 400ms
Down
Wait+Screen /Kept until/
Sleep 5s
Escape
Sleep 1s

Hide
Ctrl+D
