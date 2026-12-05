Output vault-repl-commands.txt

# The secrets are added in a first run that stays hidden, and the shots come
# from a second run, so its screen starts clean.
Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Type ".vault add notes_sync_token"
Enter
Wait+Screen /Enter the secret value/
Type "not-a-real-secret"
Sleep 1200ms
Enter
Wait+Screen /'notes_sync_token' added/
Type ".vault add demo_db_password"
Enter
Wait+Screen /Enter the secret value/
Type "not-a-real-password"
Sleep 1200ms
Enter
Wait+Screen /'demo_db_password' added/
Ctrl+D
Wait
Type "echo 'back in the' shell"
Enter
Wait+Screen /back in the shell/
Type "clear"
Enter
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Type ".vault "
Wait+Screen /update/
Sleep 1s
Screenshot vault-repl-commands.png
Sleep 500ms
Ctrl+U
Wait+Screen /Type a prompt or a \.command/
Sleep 500ms

Type ".vault list"
Enter
Wait+Screen /list\ndemo_db_password/
Sleep 500ms
Type ".vault delete demo_db_password"
Enter
Wait+Screen /deleted from the vault/
Sleep 500ms
Type ".vault list"
Enter
Wait+Screen /list\nnotes_sync_token/
Sleep 1s
Screenshot vault-list.png
Sleep 500ms

Hide
Ctrl+D
