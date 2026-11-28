Output global-settings-overrides-repl.txt

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Type ".set function_calling_support true"
Enter
Wait+Screen /> \.set function_calling_support true/
Sleep 500ms
Type ".set enabled_tools run_tests"
Enter
Wait+Screen /> \.set enabled_tools run_tests/
Sleep 500ms
Type "Run the tests"
Enter
Wait+Screen /tests pass/
Wait+Screen /> \.set enabled_tools run_tests/
Sleep 1s
Screenshot global-settings-overrides-repl.png
Sleep 500ms

Hide
Ctrl+D
