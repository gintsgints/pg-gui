# AI completion

Optional: fixes or changes SQL using the Claude API. `cmd-i` or
`ctrl-space`, or Edit ▸ AI Complete.

What it does depends on what is under the cursor:

- **A statement with errors** — the language server's errors in scope are sent
  with it, and the model proposes a corrected statement.
- **Otherwise** — an **Ask AI** dialog asks what to change. The statement
  holding the cursor is rewritten to match, or a new statement is written
  when the cursor sits between statements.

A non-blank **selection** narrows both: only the selected text (and the errors
inside it) is sent, and only that range is replaced.

Nothing is written to the buffer straight away. Every answer opens in a dialog
showing the errors (if any) over a line diff of the change: **Apply** makes it
one undoable edit, **Dismiss** leaves the script as it was. A script edited
while the request was out is never patched.

## Enabling it

Set an API key, either as `ai_api_key` in `config.json` or in the environment:

```sh
export ANTHROPIC_API_KEY=sk-ant-...
cargo run
```

Without a key the menu item stays disabled; nothing is sent anywhere and no
other feature depends on it.

## Configuration

| Setting | Default | Notes |
| --- | --- | --- |
| `ai_api_key` (`config.json`) or `ANTHROPIC_API_KEY` | — | Required to enable the feature |
| `ai_model` (`config.json`) or `PG_GUI_AI_MODEL` | `claude-opus-4-8` | The config wins over the environment; e.g. `claude-haiku-4-5` for lower latency |
| `ai_prompt` (`config.json`) | — | Appended to the system prompt |

`ai_prompt` is where schema hints or style preferences go — for example
`"Prefer explicit JOINs and snake_case aliases."`.

## Busy or rate-limited API

When the API answers that it is rate limiting (429), overloaded (529) or
briefly failing (500/502/503/504), the request is retried up to twice, waiting
as long as its `retry-after` header asks, or 1 s and then 2 s when it gives
none. The status bar keeps showing "AI completing…" meanwhile. A wait longer
than 8 s is not sat out: the request fails straight away with
`rate limited — try again in N s`, since a completion that arrives that late is
no longer one you are waiting for at the cursor. Other errors (a bad key, an
unknown model) are reported at once.

## What leaves the machine

The statement or selection in question, with its errors or your request, goes
to the Claude API when you invoke the command, and only then. The completions in the editor's own menu come from the
[embedded language server](language-server.md) and the
[snippets](snippets.md), which are entirely local.
