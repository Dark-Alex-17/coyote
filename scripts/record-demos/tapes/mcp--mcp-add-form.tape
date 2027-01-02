Output mcp-add-form.gif
Output mcp-add-form.txt

Hide
Type@2ms `cp "$(dirname "$(grep -o '/[^ ]*/alt_keys.py' /tmp/demo/bin/coyote-demo)")/notes_mcp.py" /tmp/demo/notes_mcp.py`
Enter
Type@2ms `printf '%s\n' '{"mcpServers": {' '"notes": {"type": "stdio", "command": "python3", "args": ["/tmp/demo/notes_mcp.py"]}' '}}' > /tmp/demo/.config/coyote/mcp.json`
Enter
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 1s
Type ".mcp"
Sleep 500ms
Enter
Wait+Screen /Alt\+O m/
Sleep 2s
Type "n"
Wait+Screen /Add an MCP server/
Sleep 1500ms
Type "weather"
Sleep 800ms
Tab
Sleep 800ms
Right
Wait+Screen /URL \*/
Sleep 1500ms
Left
Wait+Screen /Command \*/
Sleep 1s
Tab
Sleep 500ms
Tab
Sleep 500ms
Type "weather-mcp"
Sleep 800ms
Tab
Sleep 500ms
Enter
Sleep 500ms
Type "--token"
Sleep 500ms
Enter
Sleep 500ms
Type "{{WEATHER_TOKEN}}"
Wait+Screen /not in vault/
Sleep 3s
Escape
Sleep 1s
Escape
Sleep 1s

Hide
Ctrl+D
