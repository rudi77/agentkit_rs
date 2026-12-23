# agentkit-gateway

Talk to agentkit from a chat client. Telegram is the first one. The verb is
`agentkit gateway`; setup and use are described in the
[user manual](../agent_framework_rs/docs/USER_MANUAL.md#agentkit-from-a-chat-telegram).

```text
Telegram ── Channel ── router ── one thread per chat ──ACP/stdio── agentkit acp
```

| Module | Topic |
|---|---|
| `channel` | the `Channel` trait: all a new chat client has to implement |
| `gateway` | access check, one thread per chat |
| `chat` | the session of one chat: prompts, corrections, approvals, progress |
| `agent` | the `agentkit acp` child process |
| `files` | received and sent files |
| `telegram` | the Bot API (feature `telegram`) |

## Adding a chat client

Implement `Channel` in a module of its own, behind its own feature, and add its
settings to `Config`. Message length, markup, rate limits and the format of the
buttons belong in the adapter. Sessions, permissions, commands and files are
already there.

## Design decisions

- **ACP instead of linking the agent core.** Approvals, corrections during a
  run and plan mode exist in `agentkit acp` already. A crash of one agent does
  not touch the other chats.
- **One process per chat.** `/new` replaces the process, and the working
  directory of the chat is its current directory, so its `.env` and `.mcp.json`
  apply.
- **One queue per chat, no shared state.** Messages, clicks and agent output
  are handled in the order of their arrival. The tests play both sides without
  threads.
- **The IDs of clicks are message IDs.** A button from before a restart cannot
  hit a new question.
- **Approvals are plain text and always complete.** Markup could hide a part of
  a command.
- **Files leave by a line `[[file:PATH]]` in the answer** instead of a tool. The
  gateway needs no access to the tool registry, and nothing has to be copied.
- **Strangers get no answer,** only a log line for the owner.

## Limits

- A session ends with the gateway ([#565](https://github.com/rudi77/agentkit_rs/issues/565)).
- An approval expires after five minutes ([#564](https://github.com/rudi77/agentkit_rs/issues/564)).
- Audio and video are stored as files; nothing transcribes them.
