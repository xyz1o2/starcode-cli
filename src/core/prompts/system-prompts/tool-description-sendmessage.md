<!--
name: 'Tool Description: SendMessage'
description: Send message to another agent
-->
Send a message to another agent.

**Use for**: steering a running agent, multi-agent coordination, inter-agent communication.
A completed or stopped local agent is no longer addressable. SendMessage does not resume its transcript. To continue the same saved conversation, call Agent with `resume` set to the ended agent ID and supply a new prompt; the continuation receives a new execution task ID. Do not start a fresh investigation and discard its history.
**NOT for**: single-agent environments, regular user-facing replies (use normal text output).

**Key usage**:
- Use the target-agent parameter with an agent's name, or with its returned agent ID if it has no name. Use `*` only when a broadcast is intended.
- Supply `message` and a required short `summary` (3–10 words). The tool schema defines the accepted message types; do not invent a response type that is absent from the schema.
- Successful delivery means queued, not read or answered. A running recipient consumes mail at its next turn. Stopping recipients and full mailboxes reject delivery; inspect the result instead of claiming the message was handled. A fresh Agent call without `resume` starts a separate conversation.
- Do not originate a shutdown request unless asked.
