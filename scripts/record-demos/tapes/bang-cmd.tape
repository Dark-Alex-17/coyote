Output bang-cmd.gif
Output bang-cmd.txt

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 500ms
Type "!wc -l src/*.rs"
Enter
Wait+Screen /total/
Sleep 1500ms

Ctrl+Up
Sleep 1s
Enter
Sleep 1500ms
Enter
Sleep 1500ms
Escape
Sleep 500ms

Type "!sh -c 'exit 3'"
Enter
Wait+Screen /\[exit 3\]/
Sleep 2s

Hide
Ctrl+D
