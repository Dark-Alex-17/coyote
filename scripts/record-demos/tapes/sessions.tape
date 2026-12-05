Output sessions.gif
Output sessions.txt
Set TypingSpeed 35ms

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 500ms
Type ".session demo"
Enter
Wait+Screen /demo \. agents/
Sleep 700ms
Type "What is a lexer?"
Enter
Wait+Screen /and symbols\./
Sleep 1s
Type ".undo"
Enter
# The prefill lands in the composer, the line under "your turn"; the
# transcript's copy of the prompt follows "> " instead.
Wait+Screen /your turn\s+What is a lexer\?/
Sleep 1s
Ctrl+U
Wait+Screen /Type a prompt or a \.command/
Sleep 500ms

Type "What does a parser do?"
Enter
Wait+Screen /tree from them\./
Sleep 700ms
Type "Show a tiny example"
Enter
Wait+Screen /Add\(1, 2\)/
Sleep 1s

# Esc twice on the empty composer: the rewind picker.
Escape
Escape
Wait+Screen /Rewind to/
Sleep 1500ms
Down
Sleep 700ms
Enter
Wait+Screen /your turn\s+What does a parser do\?/
Sleep 1s
Ctrl+U
Wait+Screen /Type a prompt or a \.command/
Sleep 500ms

Type ".exit session"
Enter
Wait+Screen /Save session/
Sleep 2s

Hide
Type "n"
Sleep 500ms
Ctrl+D
