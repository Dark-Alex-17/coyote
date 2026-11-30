Output coyote-rag.gif
Output coyote-rag.txt
Set TypingSpeed 35ms

Hide
Type "unset PROMPT_COMMAND"
Enter
Type "PS1='> '"
Enter
Type "clear"
Enter
Wait+Line /^>$/
Show

Sleep 500ms
Type "coyote --rag coyote-wiki"
Enter
Wait+Screen /Select embedding model/
Sleep 1300ms
Enter
Wait+Screen /Set chunk size/
Sleep 1300ms
Enter
Wait+Screen /Set chunk overl/
Sleep 1300ms
Enter
Wait+Screen /RAG storage driver/
Sleep 1300ms
Enter
Wait+Screen /Extractor model/
Sleep 1300ms
Enter
Wait+Screen /Add documents/
Sleep 800ms
Type "coyote-wiki/"
Sleep 1200ms
Enter
Wait+Screen /@coyote-wiki/
Sleep 1s
Type "How do I save a session in Coyote?"
Enter
Wait+Screen /conversation up again\./
Sleep 3s

Hide
Ctrl+D
