Output agent-variables-form.gif
Output agent-variables-form.txt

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
Type ".agent"
Sleep 500ms
Enter
Wait+Screen /Alt\+O a/
Sleep 1500ms
Type "/"
Sleep 500ms
Type "blogger"
Wait+Screen /audience/
Sleep 1500ms
Enter
Sleep 700ms
Enter
Wait+Screen /Ctrl\+S start/
Sleep 2s
Type "launch-post"
Sleep 1s
Tab
Sleep 700ms
Type "developers"
Sleep 1500ms
Tab
Sleep 1s
Ctrl+U
Sleep 500ms
Type "plain"
Sleep 2500ms
Escape
Sleep 1s
Escape
Sleep 1s

Hide
Ctrl+D
