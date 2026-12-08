Output pager-copy.gif
Output pager-copy.txt

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 500ms
Type "Which file needs tests first?"
Enter
Wait+Screen /only spaces/
Sleep 1500ms

Ctrl+T
Wait+Screen /Thread: root thread/
Wait+Screen /q close/
Sleep 1s
Type "/"
Sleep 500ms
Type "parse"
# At the start of a line: the reply's src/parse.rs matches anywhere else.
Wait+Screen /\n\/parse/
Sleep 700ms
Enter
Sleep 1500ms
Type "n"
Sleep 1500ms
Type "q"
Wait+Screen /Type a prompt or a \.command/
Sleep 500ms

Type ".copy"
Sleep 500ms
Enter
Wait+Screen /from the last reply/
Sleep 2500ms

Hide
Ctrl+D
