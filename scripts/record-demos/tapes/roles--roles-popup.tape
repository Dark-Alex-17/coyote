Output roles-popup.gif
Output roles-popup.txt

Hide
Type@2ms "mkdir -p /tmp/demo/.config/coyote/roles"
Enter
Type@2ms `printf '%s\n' '---' 'model: demo:demo-large' 'temperature: 0.2' '---' 'You review diffs for correctness first, then readability. Quote the line you mean.' > /tmp/demo/.config/coyote/roles/reviewer.md`
Enter
Type@2ms `printf '%s\n' '---' 'model: demo:demo-mini' '---' 'You write clear user docs in short, plain sentences.' > /tmp/demo/.config/coyote/roles/writer.md`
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
Type "r"
Wait+Screen /Alt\+O r/
Sleep 2500ms
Down
Sleep 1500ms
Up
Sleep 1s
Enter
Wait+Screen /reviewer \./
Sleep 3s
Escape
Sleep 1s

Hide
Ctrl+D
