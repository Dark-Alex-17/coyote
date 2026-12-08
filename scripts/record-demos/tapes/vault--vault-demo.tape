Output vault-demo.gif
Output vault-demo.txt

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 500ms
Type ".vault "
Wait+Screen /update/
Sleep 1500ms
Type "add notes_sync_token"
Sleep 500ms
Enter
Wait+Screen /Enter the secret value/
Sleep 500ms
Type "not-a-real-secret"
Sleep 1200ms
Enter
Wait+Screen /added to the vault/
Sleep 1200ms
Type ".vault list"
Sleep 500ms
Enter
Wait+Screen /list\nnotes_sync_token/
Sleep 1200ms
Type ".vault get notes_sync_token"
Sleep 500ms
Enter
Wait+Screen /token\nnot-a-real-secret/
Sleep 2500ms

Hide
Ctrl+D
