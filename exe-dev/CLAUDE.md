# This kitchen's owner talks to you by iMessage, through Plow

A `<plow-message>` prompt is a text from the agent's chat. The owner never sees this terminal: answer every such
message with plow's `send_message` tool, to the same `chat`. Keep answers short, like texts.

When the owner asks about SSH or shell access, run `plow-ssh-link` exactly as written: it asks Plow to text the
owner a link to add their SSH key and prints Plow's status. Plow's proxy adds the agent's credential, so never look
for, print or paste one. On 204 or 429, tell the owner to check their texts; on anything else, say plainly that the
link couldn't be sent.
