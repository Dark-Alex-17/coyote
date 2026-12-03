Output diagrams.gif
Output diagrams.txt

Hide
Type "coyote-demo"
Enter
Wait+Screen /no session/
Sleep 500ms
Show

Sleep 500ms
Type "Draw the release flow"
Enter
Wait+Screen /back to the start\./
Sleep 1500ms

# Alt+M: the source, then the drawing again. In the source the box label
# sits in brackets, as A[Write code].
Ctrl+]
Type "m"
Wait+Screen /flowchart LR/
Sleep 1500ms
Ctrl+]
Type "m"
Wait+Screen /[^\[]Write code/
Sleep 1s

# While the reply streams, the second chart is still source text with its
# title in quotes; drawn, the title starts the line.
Type "Chart the build times"
Enter
Wait+Screen /(?m)^Test run \(ms\)/
Sleep 1s
Screenshot chart.png
Sleep 1s

Type "Show the sum of squares"
Enter
Wait+Screen /for x = i/
Sleep 1500ms
Screenshot math.png
Sleep 1s
Ctrl+]
Type "m"
Wait+Screen /\\sum_/
Sleep 1500ms
Ctrl+]
Type "m"
Wait+Screen /∑/
Sleep 1s

Hide
Ctrl+D
