# kiwix-chat

A terminal chat UI where a **local LLM agent** answers questions using a **fully
offline Kiwix (Wikipedia) library**. The model runs an agentic tool-calling loop:
it searches your Kiwix server, reads the relevant articles, and answers with
citations — all without touching the internet.

![Example of the LLM researching a physics question and then using the calculate tool to produce an answer.](example.png "Example")

## Requirements

- Rust 1.85+
- A running [`kiwix-serve`](https://kiwix-tools.readthedocs.io/) with one or more ZIM files.
- A local OpenAI-compatible LLM server that supports tool/function calling:
  - **llama.cpp** (`llama-server`) on port `8080`, or
  - **Ollama** on port `11434`.

## Setup

### 1. Start Kiwix

You first need to install Kiwix (`apt install kiwix`) and download a Wikipedia dump from [one
of the mirror sites](https://dumps.wikimedia.org/kiwix/zim/wikipedia/). You can then add the 
zim file to your library (`kiwix-manage kiwix/library.xml add kiwix/wikipedia_en_all_mini_2026-06.zim`)
and start the daemon.

```sh
# Note: llama.cpp also defaults to 8080, so run Kiwix on a different port.
kiwix-serve -p 8090 --library kiwix/library.xml 
```

### 2. Start a local LLM (tool-calling capable model)

```sh
# llama.cpp
llama-server -m ./model.gguf --port 8080 --jinja

# or Ollama
ollama serve
ollama pull llama3.1   # a tool-calling model
```

### 3. Run kiwix-chat

```sh
cargo run --release -- --kiwix-url http://localhost:8090
```

On startup the app auto-detects the LLM backend (probing `:8080` then `:11434`,
3s timeout each) and uses the first advertised model.

## Usage

Type a question and press **Enter**. The agent will search Wikipedia, read
articles (shown as dim activity lines), and stream back a cited answer.

| Key / command      | Action                                  |
| ------------------ | --------------------------------------- |
| `Enter`            | Send the message                        |
| `PgUp` / `PgDn`    | Scroll the transcript                   |
| `/lang <code>`     | Set the search language (e.g. `/lang fra`) |
| `/clear`           | Clear the conversation                  |
| `/quit`            | Exit (also `Ctrl+C`)                    |

The status bar shows the active model, Kiwix reachability, and search language.

## Configuration

Every flag also reads an environment variable (flag > env > default/autodetect):

| Flag           | Env                   | Default                          | Description                              |
| -------------- | --------------------- | -------------------------------- | ---------------------------------------- |
| `--kiwix-url`  | `KIWIX_URL`           | `http://localhost:8080`          | kiwix-serve base URL (host + port + root)|
| `--llm-url`    | `KIWIX_CHAT_LLM_URL`  | autodetect `:8080` then `:11434` | OpenAI-compatible base URL               |
| `--model`      | `KIWIX_CHAT_MODEL`    | first `/v1/models` entry         | Model id                                 |
| `--lang`       | `KIWIX_CHAT_LANG`     | `eng`                            | 3-letter search language code            |
| `--max-rounds` | `KIWIX_CHAT_MAX_ROUNDS` | `6`                            | Max agent tool-call rounds per turn      |
| `--verbose`    |                       | off                              | Write `kiwix-chat.log` (TUI owns stdout) |

The `--kiwix-url` / `--llm-url` arguments accept a full base URL, so a remote
host, a non-default port, or a `--urlRootLocation` prefix all fit in one value
(e.g. `--kiwix-url http://192.168.1.50:8090/wiki`).

## Agent tools

The model is given six tools. The first four are backed by the public Kiwix HTTP API:

- **`search_wikipedia(query, lang?, limit?)`** → `/search?…&format=xml`
- **`read_article(zim_name, path)`** → `/raw/<zim>/content/<path>` (converted to text)
- **`grep_article(zim_name, path, query, context?)`** → fetches the article and returns only the lines matching `query`, with `context` lines around each match (default 3) — cheaper than `read_article` for finding a specific fact in a long article
- **`list_books()`** → `/catalog/v2/entries` (discover available ZIMs & languages)
- **`calculate(expression)`** → offline arithmetic via [`evalexpr`](https://crates.io/crates/evalexpr) (math functions need a `math::` prefix, e.g. `math::sqrt(2)`; `^`/`**` for power; `pi` and `e` constants available)
- **`research(question, lang?)`** → delegates a focused question to an isolated sub-agent

### Sub-agent research

`research` lets the main agent hand a specific question to a **sub-agent** that runs
its own tool-calling loop (search/read/list/calculate) in a private conversation and
returns a single, cited answer. Because the sub-agent's article reads stay in its own
context, only the distilled answer enters the main conversation — keeping the chat
history and context window uncluttered on multi-topic questions.

The sub-agent reuses `--max-rounds` and cannot spawn further sub-agents. Its activity
shows as nested dim `↳` lines, and its answer is displayed as a **collapsible block**
(collapsed by default; press `Tab` to expand it along with thinking blocks).

## Project layout

```
src/
  main.rs        # CLI, LLM autodetection, startup
  config.rs      # clap CLI + constants
  kiwix/         # kiwix-serve client + XML/OPDS parsing (client.rs, parse.rs)
  llm/           # OpenAI-compatible streaming client + types
  agent/         # tool schemas, dispatch, multi-round loop, system prompt
  tui/           # ratatui app state, event loop, rendering
```

## Notes

- Only offline, local endpoints are used; no external network calls are made.
- Answer quality depends on the local model's tool-calling ability and the ZIM
  content available to Kiwix.
- Tool calls are read from the `tool_calls` field of the response. When a backend
  does not parse them out of the model's output — llama.cpp started without
  `--jinja`, or with a chat template whose tool syntax it does not recognize — the
  call arrives as plain text instead. Such text is detected and executed as a real
  tool call rather than shown as an answer (`src/llm/toolcall.rs`). Recognized
  forms, in decreasing order of evidence:

  | Output | Recovered because |
  | ------ | ----------------- |
  | `{"name": "calculate", "arguments": {…}}` | names an advertised tool (also inside `<tool_call>…</tool_call>`, `[TOOL_CALLS]`, or a ```` ```json ```` fence) |
  | `calculate(expression="1 + 3")`, `!calculate{expr: "1 + 3"}`, `<function=calculate>{…}` | names an advertised tool in a non-JSON syntax; bare keys, single quotes, `key=value` and positional arguments are parsed, and for a single-parameter tool a misnamed argument (`expr` → `expression`) is corrected |
  | `{"expression": "1 + 3"}` | no name at all, but the keys fit exactly one advertised tool's schema |

  Nothing is guessed: a call is only produced when it resolves to an advertised
  tool, so JSON that merely has a `name` field, or arguments that fit several
  tools, stay answer text. Running `llama-server --jinja` is still preferable,
  since the model then sees its native tool-call format and the server reports the
  call itself.
- If a tool call is still missed, run with `--verbose` and look at `kiwix-chat.log`:
  every completion logs the verbatim `raw_content` / `raw_reasoning` the backend
  streamed, the calls it reported, and the calls that were executed.

## License

Licensed under the [GNU Affero General Public License v3.0](LICENSE) (AGPL-3.0-only).
