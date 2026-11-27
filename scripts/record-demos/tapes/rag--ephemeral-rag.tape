Output ephemeral-rag.gif
Output ephemeral-rag.txt
Set TypingSpeed 35ms

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 500ms
Type ".file docs/sync.md -- what happens when two machines edit the same note?"
Sleep 500ms
Enter
Wait+Screen /nothing is lost\./
Sleep 1500ms
Type ".file %% -- translate the last reply to French"
Sleep 500ms
Enter
Wait+Screen /rien n'est perdu\./
Sleep 3s

Hide
Ctrl+D
