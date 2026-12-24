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
- **The gateway stores only session IDs,** one small file per chat in
  `gateway.sessions/` next to `gateway.json`. The history is in the session
  files of agentkit, and `session/load` continues it. An ID is replaced only
  when a new session has started, so a wrong setup does not lose the session.
- **An answer is not lost with one failed call.** The adapter repeats a call for
  some minutes. What still does not get through follows with the next message of
  the user.
- **Strangers get no answer,** only a log line for the owner.

## Limits

- A run ends with the gateway; the session itself goes on after a restart. If the next
  message comes while that run is still ending, the run no longer changes the stored session.
- The mode (`/plan`) is not kept over a restart.
- An approval expires after 24 hours.
- Audio and video are stored as files; nothing transcribes them.
