# Native subagent messaging

The native Subagents popup adds a clickable Messaging toggle and, when enabled, Send message
for the selected child. The toggle writes `"agent_messaging": true` in the user's `reallyopencode.json`.
It defaults to false. A remote server must independently opt in. The native client posts a note to
`/api/experimental/agent-message`; it never falls back to sending a prompt.

The `agent_message` tool accepts `{}` to list siblings or `sessionID` and `text` to send one note.
The server checks the immediate parent of both agents. User notes can target any descendant of the
displayed root. Notes are held in memory until the next normal model step, for at most ten minutes.
They never wake a session. Each ten-minute window allows one note per sibling pair in either direction,
four per sending agent, eight per recipient and 512 in total. Each note is limited to 2048 UTF-8 bytes.
