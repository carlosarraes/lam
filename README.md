# lam (Look At Me)

Agents queue a question or blocker, you answer it from your phone or terminal, and the agent reads the answer back.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/carlosarraes/lam/main/install.sh | sh
```

macOS (Apple Silicon and Intel) and Linux x86_64, into `~/.local/bin`.

## Setup

lam talks to its own Cloudflare Worker (`worker/`). After deploying it:

```sh
lam init --server https://lam-api.<account>.workers.dev --token <LAM_TOKEN> --topic <NTFY_TOPIC>
```

This writes `~/.config/lam/config.toml`. On your phone, subscribe the ntfy app to `<NTFY_TOPIC>` on the same server.

## Use

```sh
# agent: ask a decision, with a recommendation, and block until answered
ID=$(lam push "Ship the fix?" -c yes -c no --recommendation "Yes: tests pass." --recommended-choice yes)
lam wait "$ID"                   # JSON; read response_choice / response_text

# agent: informational update, no answer needed
lam push "Deploy finished" --kind fyi

lam list                         # open items
lam show "$ID"                   # one item as JSON
lam                              # terminal queue to answer items (1-3 choose, r reply, d dismiss)
```

Every decision request needs `--recommendation`; with `-c` choices it also needs `--recommended-choice`. `lam --llm` prints the full agent guide, and `lam push --help` lists every flag.
