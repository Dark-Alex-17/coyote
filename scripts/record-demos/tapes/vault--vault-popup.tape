Output vault-popup.gif
Output vault-popup.txt

Hide
Type@2ms `printf '%s\n' '{"mcpServers": {' '"docs": {"type": "http", "url": "http://127.0.0.1:9/mcp", "headers": {"Authorization": "Bearer {{DOCS_TOKEN}}"}}' '}}' > /tmp/demo/.config/coyote/mcp.json`
Enter
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Type ".vault add GITHUB_TOKEN"
Enter
Wait+Screen /Enter the secret value/
Sleep 500ms
Type "placeholder"
Sleep 500ms
Enter
Wait+Screen /'GITHUB_TOKEN' added to the vault/
Type ".vault add DOCS_TOKEN"
Enter
Wait+Screen /Enter the secret value/
Sleep 500ms
Type "placeholder"
Sleep 500ms
Enter
Wait+Screen /'DOCS_TOKEN' added to the vault/
Ctrl+D
Sleep 1s
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 1s
Ctrl+]
Type "o"
Sleep 800ms
Type "v"
Wait+Screen /Alt\+O v/
Sleep 2500ms
Down
Sleep 2s
Type "n"
Wait+Screen /Add a secret/
Sleep 1s
Type "NOTES_TOKEN"
Sleep 800ms
Tab
Sleep 500ms
Type "placeholder"
Sleep 1s
Ctrl+S
Wait+Screen /3 secrets/
Sleep 3s
Escape
Sleep 1s

Hide
Ctrl+D
