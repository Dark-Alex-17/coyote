Output mcp-popup.gif
Output mcp-popup.txt
Set Width 1264

Hide
Type@2ms `cp "$(dirname "$(grep -o '/[^ ]*/alt_keys.py' /tmp/demo/bin/coyote-demo)")/notes_mcp.py" /tmp/demo/notes_mcp.py`
Enter
Type@2ms `printf '%s\n' '{"mcpServers": {' '"notes": {"type": "stdio", "command": "python3", "args": ["/tmp/demo/notes_mcp.py"]},' '"sqlite": {"type": "stdio", "command": "mcp-sqlite", "args": ["--db", "{{SQLITE_DB_PATH}}"]},' '"docs": {"type": "http", "url": "http://127.0.0.1:9/mcp"}' '}}' > /tmp/demo/.config/coyote/mcp.json`
Enter
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 1s
Ctrl+]
Type "o"
Sleep 800ms
Type "m"
Wait+Screen /Alt\+O m/
Sleep 2500ms
Down
Sleep 1500ms
Down
Sleep 1500ms
Up
Sleep 700ms
Up
Sleep 1s
Enter
Sleep 1s
Enter
Wait+Screen /search_notes/
Sleep 3s
Escape
Sleep 700ms
Escape
Sleep 1s

Hide
Ctrl+D
