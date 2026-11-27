Output global-settings-overrides-repl.txt

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Type ".set function_calling_support true"
Enter
Sleep 1s
Type ".set enabled_tools run_tests"
Enter
Sleep 1s
Type "Run the tests"
Enter
Wait+Screen /tests pass/
Sleep 1s
Screenshot global-settings-overrides-repl.png
Sleep 500ms

Hide
Ctrl+D
