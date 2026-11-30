Output sql.gif
Output sql.txt

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 500ms
Type ".agent sql"
Sleep 500ms
Enter
Wait+Screen /sql \. demo:demo-model/
Sleep 1s
Type "What tables are in the database?"
Enter
Wait+Screen /and orders\./
Sleep 1500ms
Type "Who are the top 3 customers by total spend?"
Enter
Wait+Screen /spent the most/
Sleep 3s

Hide
Ctrl+D
