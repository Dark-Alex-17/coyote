Output files.gif
Output files.txt
Set Width 1272
Set Height 744
Set WaitTimeout 120s

# ada joins the mesh, then trusts ben and names him from the Contacts tab,
# fetches one of his docs and writes a share list for her notes, off camera.
Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Type `!mkdir -p "$COYOTE_CONFIG_DIR/mesh" && printf 'version: 1\nallow:\n- pattern: notes/**\ndeny: []\noverride: []\n' > "$COYOTE_CONFIG_DIR/mesh/shares.yaml"`
Enter
Sleep 2s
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
# ben trusts ada and rejoins twice, then leaves a mark beside his working dir.
# A link ada opens to him before his last rejoin dies with that rejoin, so she
# waits for the mark before she trusts him.
Type `!until [ -e ../.demo/peer/rejoined ]; do sleep 1; done; printf 'ben %s\n' back`
Enter
Wait+Screen /ben back/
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
Ctrl+]
Type "m"
Type ".mesh files fetch Ben docs/plan.md"
Enter
Wait+Screen /Staged `docs\/plan\.md`/
Ctrl+]
Type "m"
Wait+Screen /Received/
Tab
Tab
Tab
Wait+Screen /Their files/
Sleep 500ms
Show

Sleep 1500ms
# Their files: the sessions that trust you. Enter lists what Ben shares in the
# Result dialog; Esc closes it, and Esc again clears the status line.
Down
Sleep 600ms
Down
Sleep 600ms
Down
Sleep 1500ms
Enter
Wait+Screen /rollout\.md/
Sleep 3s
Escape
Sleep 1s
Escape
Sleep 1s
# v steps to what you downloaded, then to what you share.
Type "v"
Wait+Screen /plan\.md/
Sleep 1s
Down
Sleep 600ms
Down
Sleep 3s
Type "v"
Sleep 1500ms
Down
Sleep 600ms
Down
Sleep 3s
Escape
Sleep 1s

Hide
Ctrl+D
