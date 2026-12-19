Output agents-popup.gif
Output agents-popup.txt
Set Width 1264

Hide
Type@2ms "mkdir -p /tmp/demo/.config/coyote/agents/blogger"
Enter
Type@2ms `printf '%s\n' 'name: blogger' 'description: Drafts posts and docs in your voice.' 'model: demo:demo-model' 'instructions: You write for {{audience}} in a {{tone}} tone.' 'variables:' '  - name: audience' '    description: Who the piece is for.' '  - name: tone' '    description: The voice to write in.' '    default: friendly' 'conversation_starters:' '  - Draft a post from my notes' > /tmp/demo/.config/coyote/agents/blogger/config.yaml`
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
Type "a"
Wait+Screen /Alt\+O a/
Sleep 2500ms
Down
Sleep 1500ms
Down
Sleep 1500ms
Type "/"
Sleep 500ms
Type "blogger"
Wait+Screen /audience/
Sleep 3s
Escape
Sleep 700ms
Escape
Sleep 1s

Hide
Ctrl+D
