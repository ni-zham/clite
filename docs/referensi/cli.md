# Referensi CLI

<!-- Dibuat otomatis dari `clite-rust --help` oleh crates/clite-cli/tests/cli_reference.rs.
     Jangan diedit manual: jalankan scripts/gen-cli-reference.sh. -->

Setiap perintah `clite-rust`, dengan argumen dan opsinya, persis seperti yang didaftarkan di
kode (`crates/clite-cli/src/cli.rs` dan modul subperintahnya). Teks keterangannya diambil apa
adanya dari `--help`. Ringkasan berbahasa Indonesia ada di [README](../../README.md#referensi-perintah).

## Opsi global

C-lite (Rust): a terminal AI agent that reads, writes and runs things for you.

```text
clite-rust [OPTIONS] [COMMAND]
```

Opsi bertanda (global) berlaku juga untuk setiap subperintah; di bagian subperintah di bawah
opsi itu tidak diulang.

| Opsi | Keterangan |
| --- | --- |
| `-p, --profile <NAME>` | Use this profile (a separate home with its own config, sessions and memory) (global) |
| `--provider <NAME>` | Provider for this run (global) |
| `-m, --model <MODEL>` | Model for this run, optionally as provider:model (global) |
| `--dangerously-skip-approvals` | Start in bypass mode: nothing is asked (hard refusals still apply). The only way into bypass; `--yolo` is the old name (global) |
| `--permission-mode <MODE>` | Permission mode to start in: normal, accept-edits, plan or auto (Shift+Tab cycles them) (global) |
| `--cwd <DIR>` | Working directory for tools (global) |
| `-r, --resume <SESSION>` | Resume a session by id, id prefix or title (global) |
| `-c, --continue` | Resume the most recent session (global) |
| `-t, --toolsets <LIST>` | Comma-separated toolsets for this run (global) |
| `--max-turns <N>` | Limit tool-calling iterations per turn (global) |
| `-q, --query <TEXT>` | Run one prompt and exit (the answer goes to stdout). Same as `chat -q` |
| `-h, --help` | Print help |
| `-V, --version` | Print version |

With no command, opens the terminal UI (or a plain prompt when not on a terminal).
Use -p/--profile NAME to run any command in another profile.

## Daftar isi

- [`clite-rust chat`](#clite-rust-chat)
- [`clite-rust sessions`](#clite-rust-sessions)
  - [`clite-rust sessions list`](#clite-rust-sessions-list)
  - [`clite-rust sessions show`](#clite-rust-sessions-show)
  - [`clite-rust sessions rename`](#clite-rust-sessions-rename)
  - [`clite-rust sessions delete`](#clite-rust-sessions-delete)
  - [`clite-rust sessions export`](#clite-rust-sessions-export)
  - [`clite-rust sessions search`](#clite-rust-sessions-search)
- [`clite-rust config`](#clite-rust-config)
  - [`clite-rust config path`](#clite-rust-config-path)
  - [`clite-rust config show`](#clite-rust-config-show)
  - [`clite-rust config get`](#clite-rust-config-get)
  - [`clite-rust config set`](#clite-rust-config-set)
  - [`clite-rust config unset`](#clite-rust-config-unset)
- [`clite-rust model`](#clite-rust-model)
- [`clite-rust providers`](#clite-rust-providers)
- [`clite-rust auth`](#clite-rust-auth)
  - [`clite-rust auth login`](#clite-rust-auth-login)
  - [`clite-rust auth status`](#clite-rust-auth-status)
  - [`clite-rust auth logout`](#clite-rust-auth-logout)
- [`clite-rust doctor`](#clite-rust-doctor)
- [`clite-rust rpc`](#clite-rust-rpc)
- [`clite-rust acp`](#clite-rust-acp)
- [`clite-rust serve`](#clite-rust-serve)
  - [`clite-rust serve token`](#clite-rust-serve-token)
    - [`clite-rust serve token create`](#clite-rust-serve-token-create)
    - [`clite-rust serve token list`](#clite-rust-serve-token-list)
    - [`clite-rust serve token revoke`](#clite-rust-serve-token-revoke)
- [`clite-rust gateway`](#clite-rust-gateway)
  - [`clite-rust gateway run`](#clite-rust-gateway-run)
  - [`clite-rust gateway status`](#clite-rust-gateway-status)
  - [`clite-rust gateway install`](#clite-rust-gateway-install)
  - [`clite-rust gateway uninstall`](#clite-rust-gateway-uninstall)
  - [`clite-rust gateway start`](#clite-rust-gateway-start)
  - [`clite-rust gateway stop`](#clite-rust-gateway-stop)
  - [`clite-rust gateway restart`](#clite-rust-gateway-restart)
  - [`clite-rust gateway logs`](#clite-rust-gateway-logs)
  - [`clite-rust gateway pair`](#clite-rust-gateway-pair)
    - [`clite-rust gateway pair list`](#clite-rust-gateway-pair-list)
    - [`clite-rust gateway pair approve`](#clite-rust-gateway-pair-approve)
    - [`clite-rust gateway pair revoke`](#clite-rust-gateway-pair-revoke)
- [`clite-rust mikrotik`](#clite-rust-mikrotik)
  - [`clite-rust mikrotik list`](#clite-rust-mikrotik-list)
  - [`clite-rust mikrotik test`](#clite-rust-mikrotik-test)
- [`clite-rust hosts`](#clite-rust-hosts)
  - [`clite-rust hosts list`](#clite-rust-hosts-list)
  - [`clite-rust hosts check`](#clite-rust-hosts-check)
- [`clite-rust cron`](#clite-rust-cron)
  - [`clite-rust cron list`](#clite-rust-cron-list)
  - [`clite-rust cron add`](#clite-rust-cron-add)
  - [`clite-rust cron history`](#clite-rust-cron-history)
  - [`clite-rust cron pause`](#clite-rust-cron-pause)
  - [`clite-rust cron resume`](#clite-rust-cron-resume)
  - [`clite-rust cron run`](#clite-rust-cron-run)
  - [`clite-rust cron remove`](#clite-rust-cron-remove)
  - [`clite-rust cron tick`](#clite-rust-cron-tick)
  - [`clite-rust cron daemon`](#clite-rust-cron-daemon)
  - [`clite-rust cron watchdog`](#clite-rust-cron-watchdog)
  - [`clite-rust cron calibration`](#clite-rust-cron-calibration)
  - [`clite-rust cron ideas`](#clite-rust-cron-ideas)
  - [`clite-rust cron lessons`](#clite-rust-cron-lessons)
  - [`clite-rust cron watch`](#clite-rust-cron-watch)
  - [`clite-rust cron initiative`](#clite-rust-cron-initiative)
- [`clite-rust tasks`](#clite-rust-tasks)
  - [`clite-rust tasks status`](#clite-rust-tasks-status)
  - [`clite-rust tasks list`](#clite-rust-tasks-list)
  - [`clite-rust tasks show`](#clite-rust-tasks-show)
  - [`clite-rust tasks add`](#clite-rust-tasks-add)
  - [`clite-rust tasks cancel`](#clite-rust-tasks-cancel)
  - [`clite-rust tasks proposals`](#clite-rust-tasks-proposals)
  - [`clite-rust tasks approve`](#clite-rust-tasks-approve)
  - [`clite-rust tasks reject`](#clite-rust-tasks-reject)
  - [`clite-rust tasks reply`](#clite-rust-tasks-reply)
  - [`clite-rust tasks allow`](#clite-rust-tasks-allow)
  - [`clite-rust tasks deny`](#clite-rust-tasks-deny)
  - [`clite-rust tasks stop`](#clite-rust-tasks-stop)
  - [`clite-rust tasks start`](#clite-rust-tasks-start)
  - [`clite-rust tasks tick`](#clite-rust-tasks-tick)
  - [`clite-rust tasks daemon`](#clite-rust-tasks-daemon)
- [`clite-rust goals`](#clite-rust-goals)
  - [`clite-rust goals list`](#clite-rust-goals-list)
  - [`clite-rust goals add`](#clite-rust-goals-add)
  - [`clite-rust goals show`](#clite-rust-goals-show)
  - [`clite-rust goals pause`](#clite-rust-goals-pause)
  - [`clite-rust goals resume`](#clite-rust-goals-resume)
  - [`clite-rust goals done`](#clite-rust-goals-done)
  - [`clite-rust goals remove`](#clite-rust-goals-remove)
- [`clite-rust dashboard`](#clite-rust-dashboard)
- [`clite-rust mcp`](#clite-rust-mcp)
  - [`clite-rust mcp list`](#clite-rust-mcp-list)
  - [`clite-rust mcp serve`](#clite-rust-mcp-serve)
  - [`clite-rust mcp add`](#clite-rust-mcp-add)
  - [`clite-rust mcp remove`](#clite-rust-mcp-remove)
  - [`clite-rust mcp login`](#clite-rust-mcp-login)
  - [`clite-rust mcp logout`](#clite-rust-mcp-logout)
  - [`clite-rust mcp test`](#clite-rust-mcp-test)
- [`clite-rust agents`](#clite-rust-agents)
  - [`clite-rust agents serve`](#clite-rust-agents-serve)
  - [`clite-rust agents token`](#clite-rust-agents-token)
    - [`clite-rust agents token create`](#clite-rust-agents-token-create)
    - [`clite-rust agents token list`](#clite-rust-agents-token-list)
    - [`clite-rust agents token revoke`](#clite-rust-agents-token-revoke)
  - [`clite-rust agents peers`](#clite-rust-agents-peers)
  - [`clite-rust agents ping`](#clite-rust-agents-ping)
  - [`clite-rust agents card`](#clite-rust-agents-card)
  - [`clite-rust agents discover`](#clite-rust-agents-discover)
  - [`clite-rust agents doctor`](#clite-rust-agents-doctor)
- [`clite-rust plugins`](#clite-rust-plugins)
  - [`clite-rust plugins list`](#clite-rust-plugins-list)
  - [`clite-rust plugins enable`](#clite-rust-plugins-enable)
  - [`clite-rust plugins disable`](#clite-rust-plugins-disable)
  - [`clite-rust plugins install`](#clite-rust-plugins-install)
  - [`clite-rust plugins search`](#clite-rust-plugins-search)
  - [`clite-rust plugins update`](#clite-rust-plugins-update)
  - [`clite-rust plugins remove`](#clite-rust-plugins-remove)
  - [`clite-rust plugins info`](#clite-rust-plugins-info)
  - [`clite-rust plugins new`](#clite-rust-plugins-new)
  - [`clite-rust plugins check`](#clite-rust-plugins-check)
- [`clite-rust hooks`](#clite-rust-hooks)
  - [`clite-rust hooks list`](#clite-rust-hooks-list)
  - [`clite-rust hooks approve`](#clite-rust-hooks-approve)
  - [`clite-rust hooks revoke`](#clite-rust-hooks-revoke)
  - [`clite-rust hooks test`](#clite-rust-hooks-test)
- [`clite-rust skills`](#clite-rust-skills)
  - [`clite-rust skills list`](#clite-rust-skills-list)
  - [`clite-rust skills search`](#clite-rust-skills-search)
  - [`clite-rust skills info`](#clite-rust-skills-info)
  - [`clite-rust skills view`](#clite-rust-skills-view)
  - [`clite-rust skills install`](#clite-rust-skills-install)
  - [`clite-rust skills update`](#clite-rust-skills-update)
  - [`clite-rust skills tap`](#clite-rust-skills-tap)
    - [`clite-rust skills tap list`](#clite-rust-skills-tap-list)
    - [`clite-rust skills tap add`](#clite-rust-skills-tap-add)
    - [`clite-rust skills tap remove`](#clite-rust-skills-tap-remove)
  - [`clite-rust skills remove`](#clite-rust-skills-remove)
  - [`clite-rust skills curate`](#clite-rust-skills-curate)
  - [`clite-rust skills archive`](#clite-rust-skills-archive)
  - [`clite-rust skills restore`](#clite-rust-skills-restore)
- [`clite-rust memory`](#clite-rust-memory)
  - [`clite-rust memory show`](#clite-rust-memory-show)
  - [`clite-rust memory facts`](#clite-rust-memory-facts)
  - [`clite-rust memory search`](#clite-rust-memory-search)
  - [`clite-rust memory forget`](#clite-rust-memory-forget)
  - [`clite-rust memory consolidate`](#clite-rust-memory-consolidate)
  - [`clite-rust memory graph`](#clite-rust-memory-graph)
- [`clite-rust journal`](#clite-rust-journal)
  - [`clite-rust journal list`](#clite-rust-journal-list)
  - [`clite-rust journal show`](#clite-rust-journal-show)
  - [`clite-rust journal verify`](#clite-rust-journal-verify)
  - [`clite-rust journal restore`](#clite-rust-journal-restore)
- [`clite-rust eval`](#clite-rust-eval)
  - [`clite-rust eval list`](#clite-rust-eval-list)
  - [`clite-rust eval run`](#clite-rust-eval-run)
  - [`clite-rust eval history`](#clite-rust-eval-history)
  - [`clite-rust eval compare`](#clite-rust-eval-compare)
  - [`clite-rust eval retrieval`](#clite-rust-eval-retrieval)
  - [`clite-rust eval memory`](#clite-rust-eval-memory)
- [`clite-rust evolve`](#clite-rust-evolve)
  - [`clite-rust evolve run`](#clite-rust-evolve-run)
  - [`clite-rust evolve list`](#clite-rust-evolve-list)
  - [`clite-rust evolve show`](#clite-rust-evolve-show)
  - [`clite-rust evolve promote`](#clite-rust-evolve-promote)
  - [`clite-rust evolve rollback`](#clite-rust-evolve-rollback)
  - [`clite-rust evolve code`](#clite-rust-evolve-code)
  - [`clite-rust evolve export`](#clite-rust-evolve-export)
- [`clite-rust insights`](#clite-rust-insights)
- [`clite-rust integrity`](#clite-rust-integrity)
  - [`clite-rust integrity status`](#clite-rust-integrity-status)
  - [`clite-rust integrity seal`](#clite-rust-integrity-seal)

## `clite-rust chat`

Talk to the agent: a plain prompt, or one query with -q

```text
clite-rust chat [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `-q, --query <TEXT>` | Run one prompt and exit (the answer goes to stdout) |
| `--image <PATH>` | Attach a picture or a PDF to the prompt (repeat for more than one) |
| `--json` | With -q: print the full result as JSON |
| `--quiet` | With -q: print nothing but the answer |
| `--tui` | Open the terminal UI for this chat |
| `--classic` | Use the plain prompt even on a terminal |

## `clite-rust sessions`

List, show, search, export or delete sessions

```text
clite-rust sessions [OPTIONS] <COMMAND>
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-sessions-list) | List recent sessions |
| [`show`](#clite-rust-sessions-show) | Print a session's messages |
| [`rename`](#clite-rust-sessions-rename) | Set a session's title |
| [`delete`](#clite-rust-sessions-delete) | Delete a session |
| [`export`](#clite-rust-sessions-export) | Write a session as Markdown or JSON |
| [`search`](#clite-rust-sessions-search) | Full-text search across all sessions |

## `clite-rust sessions list`

List recent sessions

```text
clite-rust sessions list [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `-n, --limit <LIMIT>` | [default: 20] |
| `--all` | Include archived sessions |

## `clite-rust sessions show`

Print a session's messages

```text
clite-rust sessions show [OPTIONS] <SESSION>
```

| Argumen | Keterangan |
| --- | --- |
| `<SESSION>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--all` | Include the notes the agent wrote to itself |

## `clite-rust sessions rename`

Set a session's title

```text
clite-rust sessions rename [OPTIONS] <SESSION> <TITLE>...
```

| Argumen | Keterangan |
| --- | --- |
| `<SESSION>` |  |
| `<TITLE>...` |  |

## `clite-rust sessions delete`

Delete a session

```text
clite-rust sessions delete [OPTIONS] <SESSION>
```

| Argumen | Keterangan |
| --- | --- |
| `<SESSION>` |  |

## `clite-rust sessions export`

Write a session as Markdown or JSON

```text
clite-rust sessions export [OPTIONS] <SESSION>
```

| Argumen | Keterangan |
| --- | --- |
| `<SESSION>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--format <FORMAT>` | [default: md] [possible values: md, json] |
| `-o, --output <OUTPUT>` | Write to this file instead of stdout |

## `clite-rust sessions search`

Full-text search across all sessions

```text
clite-rust sessions search [OPTIONS] <QUERY>...
```

| Argumen | Keterangan |
| --- | --- |
| `<QUERY>...` |  |

| Opsi | Keterangan |
| --- | --- |
| `-n, --limit <LIMIT>` | [default: 20] |

## `clite-rust config`

Show or change settings

```text
clite-rust config [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`path`](#clite-rust-config-path) | Print the config file path |
| [`show`](#clite-rust-config-show) | Print the settings you changed (--all: with the defaults) |
| [`get`](#clite-rust-config-get) | Print one value |
| [`set`](#clite-rust-config-set) | Set a value (dotted key) |
| [`unset`](#clite-rust-config-unset) | Return a value to its default |

## `clite-rust config path`

Print the config file path

```text
clite-rust config path [OPTIONS]
```

## `clite-rust config show`

Print the settings you changed (--all: with the defaults)

```text
clite-rust config show [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--all` |  |

## `clite-rust config get`

Print one value

```text
clite-rust config get [OPTIONS] <KEY>
```

| Argumen | Keterangan |
| --- | --- |
| `<KEY>` |  |

## `clite-rust config set`

Set a value (dotted key)

```text
clite-rust config set [OPTIONS] <KEY> <VALUE>
```

| Argumen | Keterangan |
| --- | --- |
| `<KEY>` |  |
| `<VALUE>` |  |

## `clite-rust config unset`

Return a value to its default

```text
clite-rust config unset [OPTIONS] <KEY>
```

| Argumen | Keterangan |
| --- | --- |
| `<KEY>` |  |

## `clite-rust model`

Show the current model, or set the default one

```text
clite-rust model [OPTIONS] [NAME]
```

| Argumen | Keterangan |
| --- | --- |
| `[NAME]` | Model id, or provider:model, to save as the default |

## `clite-rust providers`

List providers and whether they are configured

```text
clite-rust providers [OPTIONS]
```

## `clite-rust auth`

Log in to, inspect or log out of OAuth model providers (tokens in &lt;home&gt;/auth.json)

```text
clite-rust auth [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`login`](#clite-rust-auth-login) | Authenticate with an OAuth provider (e.g. openrouter) |
| [`status`](#clite-rust-auth-status) | Show which providers are logged in |
| [`logout`](#clite-rust-auth-logout) | Forget a provider's OAuth tokens |

## `clite-rust auth login`

Authenticate with an OAuth provider (e.g. openrouter)

```text
clite-rust auth login [OPTIONS] <PROVIDER>
```

| Argumen | Keterangan |
| --- | --- |
| `<PROVIDER>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--flow <FLOW>` | OAuth flow: pkce or device_code (default: the provider's) [possible values: pkce, device_code, device-code] |
| `--no-browser` | Do not open a browser; print the address instead |

## `clite-rust auth status`

Show which providers are logged in

```text
clite-rust auth status [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--json` | Print JSON |

## `clite-rust auth logout`

Forget a provider's OAuth tokens

```text
clite-rust auth logout [OPTIONS] <PROVIDER>
```

| Argumen | Keterangan |
| --- | --- |
| `<PROVIDER>` |  |

## `clite-rust doctor`

Check the installation

```text
clite-rust doctor [OPTIONS]
```

## `clite-rust rpc`

Speak JSON-RPC on stdin and stdout, one message per line (the terminal UI and other local front-ends start this)

```text
clite-rust rpc [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--platform <NAME>` | Platform name the sessions report (default: CLITE_RPC_PLATFORM or "tui") |

## `clite-rust acp`

Agent Client Protocol server for editors (Zed and others), on stdio

```text
clite-rust acp [OPTIONS]
```

## `clite-rust serve`

Run the HTTP and WebSocket server (the dashboard, the desktop and Android apps, remote clients). The session token is read from CLITE_SESSION_TOKEN; without it one is made. For a token that outlives this process, see `serve token create`

```text
clite-rust serve [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`token`](#clite-rust-serve-token) | Create, list or revoke named tokens |

| Opsi | Keterangan |
| --- | --- |
| `--host <HOST>` | Address to bind (default: server.host, then 127.0.0.1) |
| `--port <PORT>` | Port to bind (default: server.port); 0 picks a free one and reports it on stdout |
| `--tls-cert <FILE>` | PEM certificate; required to bind beyond loopback |
| `--tls-key <FILE>` | PEM private key for --tls-cert |
| `--insecure` | Allow binding beyond loopback without TLS (the token would cross the network in clear text) |
| `--gateway` | Also run the messaging gateway in this process (it then takes Telegram's webhook on /api/webhooks/telegram, and WhatsApp's on /api/webhooks/whatsapp with server.webhooks_enabled) |

## `clite-rust serve token`

Create, list or revoke named tokens

```text
clite-rust serve token [OPTIONS] <COMMAND>
```

| Subperintah | Keterangan |
| --- | --- |
| [`create`](#clite-rust-serve-token-create) | Make a token and print it once |
| [`list`](#clite-rust-serve-token-list) | Show the tokens and when they were last used |
| [`revoke`](#clite-rust-serve-token-revoke) | Drop a token; a client connected with it is cut off on its next message |

## `clite-rust serve token create`

Make a token and print it once

```text
clite-rust serve token create [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--days <DAYS>` | Expire after this many days |

## `clite-rust serve token list`

Show the tokens and when they were last used

```text
clite-rust serve token list [OPTIONS]
```

## `clite-rust serve token revoke`

Drop a token; a client connected with it is cut off on its next message

```text
clite-rust serve token revoke [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust gateway`

Run the messaging gateway (Telegram now; Discord and Slack later) or manage it as a user service

```text
clite-rust gateway [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`run`](#clite-rust-gateway-run) | Run the gateway in the foreground (the default) |
| [`status`](#clite-rust-gateway-status) | Show the platforms, whether the gateway runs, and the paired users |
| [`install`](#clite-rust-gateway-install) | Write a user service (systemd on Linux, launchd on macOS) that runs `gateway run` |
| [`uninstall`](#clite-rust-gateway-uninstall) | Remove the user service |
| [`start`](#clite-rust-gateway-start) | Start the user service |
| [`stop`](#clite-rust-gateway-stop) | Stop the user service |
| [`restart`](#clite-rust-gateway-restart) | Restart the user service |
| [`logs`](#clite-rust-gateway-logs) | Show the user service's recent log |
| [`pair`](#clite-rust-gateway-pair) | List, approve or revoke the users who may talk to the gateway |

## `clite-rust gateway run`

Run the gateway in the foreground (the default)

```text
clite-rust gateway run [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--drain <DRAIN>` | Seconds to let running turns finish when stopping [default: 60] |

## `clite-rust gateway status`

Show the platforms, whether the gateway runs, and the paired users

```text
clite-rust gateway status [OPTIONS]
```

## `clite-rust gateway install`

Write a user service (systemd on Linux, launchd on macOS) that runs `gateway run`

```text
clite-rust gateway install [OPTIONS]
```

## `clite-rust gateway uninstall`

Remove the user service

```text
clite-rust gateway uninstall [OPTIONS]
```

## `clite-rust gateway start`

Start the user service

```text
clite-rust gateway start [OPTIONS]
```

## `clite-rust gateway stop`

Stop the user service

```text
clite-rust gateway stop [OPTIONS]
```

## `clite-rust gateway restart`

Restart the user service

```text
clite-rust gateway restart [OPTIONS]
```

## `clite-rust gateway logs`

Show the user service's recent log

```text
clite-rust gateway logs [OPTIONS]
```

## `clite-rust gateway pair`

List, approve or revoke the users who may talk to the gateway

```text
clite-rust gateway pair [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-gateway-pair-list) | Show pending codes and approved users |
| [`approve`](#clite-rust-gateway-pair-approve) | Approve the user who was given this code |
| [`revoke`](#clite-rust-gateway-pair-revoke) | Take a user's access away |

## `clite-rust gateway pair list`

Show pending codes and approved users

```text
clite-rust gateway pair list [OPTIONS]
```

## `clite-rust gateway pair approve`

Approve the user who was given this code

```text
clite-rust gateway pair approve [OPTIONS] <PLATFORM> <CODE>
```

| Argumen | Keterangan |
| --- | --- |
| `<PLATFORM>` |  |
| `<CODE>` |  |

## `clite-rust gateway pair revoke`

Take a user's access away

```text
clite-rust gateway pair revoke [OPTIONS] <PLATFORM> <USER_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<PLATFORM>` |  |
| `<USER_ID>` |  |

## `clite-rust mikrotik`

List the configured MikroTik routers, or check that one answers and accepts the login

```text
clite-rust mikrotik [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-mikrotik-list) | Show the routers in mikrotik.routers and whether their passwords are set (the default) |
| [`test`](#clite-rust-mikrotik-test) | Connect, log in and read the identity and version (changes nothing) |

## `clite-rust mikrotik list`

Show the routers in mikrotik.routers and whether their passwords are set (the default)

```text
clite-rust mikrotik list [OPTIONS]
```

## `clite-rust mikrotik test`

Connect, log in and read the identity and version (changes nothing)

```text
clite-rust mikrotik test [OPTIONS] [ROUTER]
```

| Argumen | Keterangan |
| --- | --- |
| `[ROUTER]` | Router name (optional when there is one, or a default_router) |

## `clite-rust hosts`

Machines the agent may run commands on over SSH (the `hosts:` inventory)

```text
clite-rust hosts [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-hosts-list) | Show the hosts inventory (the default) |
| [`check`](#clite-rust-hosts-check) | Connect to each host (or the named ones) and run a harmless command |

## `clite-rust hosts list`

Show the hosts inventory (the default)

```text
clite-rust hosts list [OPTIONS]
```

## `clite-rust hosts check`

Connect to each host (or the named ones) and run a harmless command

```text
clite-rust hosts check [OPTIONS] [NAMES]...
```

| Argumen | Keterangan |
| --- | --- |
| `[NAMES]...` | Only these hosts |

## `clite-rust cron`

Schedule agent tasks: list, add, pause, resume, run, remove, history, tick, daemon; watch the autonomous loop: watchdog, calibration, ideas, lessons, initiative

```text
clite-rust cron [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-cron-list) | List jobs |
| [`add`](#clite-rust-cron-add) | Schedule a prompt |
| [`history`](#clite-rust-cron-history) | List execution history |
| [`pause`](#clite-rust-cron-pause) | Pause a job |
| [`resume`](#clite-rust-cron-resume) | Resume a job |
| [`run`](#clite-rust-cron-run) | Make a job due on the next tick |
| [`remove`](#clite-rust-cron-remove) | Remove a job |
| [`tick`](#clite-rust-cron-tick) | Run every job that is due, once |
| [`daemon`](#clite-rust-cron-daemon) | Keep running and tick every minute |
| [`watchdog`](#clite-rust-cron-watchdog) | Check the schedulers' heartbeats and the operator channel; report problems through `autonomy.fallback_channels` (run it from a system timer) |
| [`calibration`](#clite-rust-cron-calibration) | How well the autonomous loop's self-assessed confidence matched its results |
| [`ideas`](#clite-rust-cron-ideas) | What the last overnight ideas session considered and proposed |
| [`lessons`](#clite-rust-cron-lessons) | Lessons the autonomous loop learned from its runs |
| [`watch`](#clite-rust-cron-watch) | Standing watches: new information that matches one is raised with the user |
| [`initiative`](#clite-rust-cron-initiative) | Conversations C-lite started; silence or resume them |

## `clite-rust cron list`

List jobs

```text
clite-rust cron list [OPTIONS]
```

## `clite-rust cron add`

Schedule a prompt

```text
clite-rust cron add [OPTIONS] <SCHEDULE> <PROMPT>
```

| Argumen | Keterangan |
| --- | --- |
| `<SCHEDULE>` | '30m', 'every 2h', '0 9 * * 1-5' or an ISO timestamp |
| `<PROMPT>` | What the agent should do on each run |

| Opsi | Keterangan |
| --- | --- |
| `--name <NAME>` |  |
| `--deliver <DELIVER>` | 'local' (save to a file), 'origin', or '&lt;platform&gt;:&lt;chat id&gt;' [default: local] |
| `--repeat <REPEAT>` | Stop after this many runs |
| `--skill <SKILL>` | Skill to load into each run (repeatable) |
| `--script <SCRIPT>` | User-owned collector, relative to cron/scripts |

## `clite-rust cron history`

List execution history

```text
clite-rust cron history [OPTIONS] [JOB_ID]
```

| Argumen | Keterangan |
| --- | --- |
| `[JOB_ID]` | Optional job id or unique prefix |

## `clite-rust cron pause`

Pause a job

```text
clite-rust cron pause [OPTIONS] <JOB_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<JOB_ID>` |  |

## `clite-rust cron resume`

Resume a job

```text
clite-rust cron resume [OPTIONS] <JOB_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<JOB_ID>` |  |

## `clite-rust cron run`

Make a job due on the next tick

```text
clite-rust cron run [OPTIONS] <JOB_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<JOB_ID>` |  |

## `clite-rust cron remove`

Remove a job

```text
clite-rust cron remove [OPTIONS] <JOB_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<JOB_ID>` |  |

## `clite-rust cron tick`

Run every job that is due, once

```text
clite-rust cron tick [OPTIONS]
```

## `clite-rust cron daemon`

Keep running and tick every minute

```text
clite-rust cron daemon [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--interval <INTERVAL>` | [default: 60] |

## `clite-rust cron watchdog`

Check the schedulers' heartbeats and the operator channel; report problems through `autonomy.fallback_channels` (run it from a system timer)

```text
clite-rust cron watchdog [OPTIONS]
```

## `clite-rust cron calibration`

How well the autonomous loop's self-assessed confidence matched its results

```text
clite-rust cron calibration [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--bins <BINS>` | Confidence bins [default: 5] |

## `clite-rust cron ideas`

What the last overnight ideas session considered and proposed

```text
clite-rust cron ideas [OPTIONS]
```

## `clite-rust cron lessons`

Lessons the autonomous loop learned from its runs

```text
clite-rust cron lessons [OPTIONS] [QUERY]
```

| Argumen | Keterangan |
| --- | --- |
| `[QUERY]` | Only lessons about this |

## `clite-rust cron watch`

Standing watches: new information that matches one is raised with the user

```text
clite-rust cron watch [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--add <ADD>` | Start watching for this (a few words) |
| `--threshold <THRESHOLD>` | With --add: how close a match must be (0.1-0.95, default 0.45) |
| `--remove <REMOVE>` | Stop the watch with this id |

## `clite-rust cron initiative`

Conversations C-lite started; silence or resume them

```text
clite-rust cron initiative [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--silence <SILENCE>` | Start no conversation for this long ('30m', '3h', '2d'; 'off' for until resumed) |
| `--unsilence` | Allow conversations again |

## `clite-rust tasks`

The autonomous loop: what is queued, what waits for your yes, the stop switch

```text
clite-rust tasks [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`status`](#clite-rust-tasks-status) | Whether the loop works, what it used today, and what waits for you |
| [`list`](#clite-rust-tasks-list) | List the queued work |
| [`show`](#clite-rust-tasks-show) | Everything about one task: its prompt, its result, what happened to it |
| [`add`](#clite-rust-tasks-add) | Queue work for the loop |
| [`cancel`](#clite-rust-tasks-cancel) | Cancel a task; a run of it is stopped |
| [`proposals`](#clite-rust-tasks-proposals) | What C-lite suggests doing |
| [`approve`](#clite-rust-tasks-approve) | Accept a proposal: it is queued |
| [`reject`](#clite-rust-tasks-reject) | Decline a proposal: it is not suggested again |
| [`reply`](#clite-rust-tasks-reply) | Answer a task that asked something, or say how to go on with one that was given up |
| [`allow`](#clite-rust-tasks-allow) | Allow what a run waits to do, this once (`tasks status` shows the ids) |
| [`deny`](#clite-rust-tasks-deny) | Refuse what a run waits to do |
| [`stop`](#clite-rust-tasks-stop) | Stop unattended work: nothing new starts, and running tasks go back to the queue |
| [`start`](#clite-rust-tasks-start) | Let unattended work go on after a stop |
| [`tick`](#clite-rust-tasks-tick) | One round now, even with autonomy.enabled off |
| [`daemon`](#clite-rust-tasks-daemon) | Keep the loop running in this terminal (the gateway does so on its own) |

## `clite-rust tasks status`

Whether the loop works, what it used today, and what waits for you

```text
clite-rust tasks status [OPTIONS]
```

## `clite-rust tasks list`

List the queued work

```text
clite-rust tasks list [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--all` | The finished tasks too |

## `clite-rust tasks show`

Everything about one task: its prompt, its result, what happened to it

```text
clite-rust tasks show [OPTIONS] <TASK_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<TASK_ID>` |  |

## `clite-rust tasks add`

Queue work for the loop

```text
clite-rust tasks add [OPTIONS] <PROMPT>
```

| Argumen | Keterangan |
| --- | --- |
| `<PROMPT>` | Everything the unattended run needs to know |

| Opsi | Keterangan |
| --- | --- |
| `--title <TITLE>` |  |
| `--priority <PRIORITY>` | low, normal, high or urgent [default: normal] |
| `--after <TASK_ID>` | Only once this task is done (repeatable) |
| `--plan` | Break it into steps before doing it |

## `clite-rust tasks cancel`

Cancel a task; a run of it is stopped

```text
clite-rust tasks cancel [OPTIONS] <TASK_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<TASK_ID>` |  |

## `clite-rust tasks proposals`

What C-lite suggests doing

```text
clite-rust tasks proposals [OPTIONS]
```

## `clite-rust tasks approve`

Accept a proposal: it is queued

```text
clite-rust tasks approve [OPTIONS] <TASK_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<TASK_ID>` |  |

## `clite-rust tasks reject`

Decline a proposal: it is not suggested again

```text
clite-rust tasks reject [OPTIONS] <TASK_ID> [REASON]...
```

| Argumen | Keterangan |
| --- | --- |
| `<TASK_ID>` |  |
| `[REASON]...` |  |

## `clite-rust tasks reply`

Answer a task that asked something, or say how to go on with one that was given up

```text
clite-rust tasks reply [OPTIONS] <TASK_ID> <ANSWER>...
```

| Argumen | Keterangan |
| --- | --- |
| `<TASK_ID>` |  |
| `<ANSWER>...` |  |

## `clite-rust tasks allow`

Allow what a run waits to do, this once (`tasks status` shows the ids)

```text
clite-rust tasks allow [OPTIONS] <REQUEST_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<REQUEST_ID>` |  |

## `clite-rust tasks deny`

Refuse what a run waits to do

```text
clite-rust tasks deny [OPTIONS] <REQUEST_ID> [REASON]...
```

| Argumen | Keterangan |
| --- | --- |
| `<REQUEST_ID>` |  |
| `[REASON]...` |  |

## `clite-rust tasks stop`

Stop unattended work: nothing new starts, and running tasks go back to the queue

```text
clite-rust tasks stop [OPTIONS] [REASON]...
```

| Argumen | Keterangan |
| --- | --- |
| `[REASON]...` |  |

## `clite-rust tasks start`

Let unattended work go on after a stop

```text
clite-rust tasks start [OPTIONS]
```

## `clite-rust tasks tick`

One round now, even with autonomy.enabled off

```text
clite-rust tasks tick [OPTIONS]
```

## `clite-rust tasks daemon`

Keep the loop running in this terminal (the gateway does so on its own)

```text
clite-rust tasks daemon [OPTIONS]
```

## `clite-rust goals`

Long-term goals the autonomous loop reviews on its own (with autonomy.enabled)

```text
clite-rust goals [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-goals-list) | List goals and their latest progress |
| [`add`](#clite-rust-goals-add) | Add a goal |
| [`show`](#clite-rust-goals-show) | A goal with every progress note |
| [`pause`](#clite-rust-goals-pause) | Pause a goal |
| [`resume`](#clite-rust-goals-resume) | Resume a goal |
| [`done`](#clite-rust-goals-done) | Mark a goal done |
| [`remove`](#clite-rust-goals-remove) | Remove a goal |

## `clite-rust goals list`

List goals and their latest progress

```text
clite-rust goals list [OPTIONS]
```

## `clite-rust goals add`

Add a goal

```text
clite-rust goals add [OPTIONS] <TITLE> [DESCRIPTION]
```

| Argumen | Keterangan |
| --- | --- |
| `<TITLE>` |  |
| `[DESCRIPTION]` | What it means and how to tell it is met |

| Opsi | Keterangan |
| --- | --- |
| `--every <EVERY>` | Review interval: 6h, 1d, 1w [default: 1d] |

## `clite-rust goals show`

A goal with every progress note

```text
clite-rust goals show [OPTIONS] <GOAL_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<GOAL_ID>` |  |

## `clite-rust goals pause`

Pause a goal

```text
clite-rust goals pause [OPTIONS] <GOAL_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<GOAL_ID>` |  |

## `clite-rust goals resume`

Resume a goal

```text
clite-rust goals resume [OPTIONS] <GOAL_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<GOAL_ID>` |  |

## `clite-rust goals done`

Mark a goal done

```text
clite-rust goals done [OPTIONS] <GOAL_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<GOAL_ID>` |  |

## `clite-rust goals remove`

Remove a goal

```text
clite-rust goals remove [OPTIONS] <GOAL_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<GOAL_ID>` |  |

## `clite-rust dashboard`

Run the server and open the web dashboard

```text
clite-rust dashboard [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--host <HOST>` | Address to bind (default: server.host, then 127.0.0.1) |
| `--port <PORT>` | Port to bind (default: server.port); 0 picks a free one and reports it on stdout |
| `--tls-cert <FILE>` | PEM certificate; required to bind beyond loopback |
| `--tls-key <FILE>` | PEM private key for --tls-cert |
| `--insecure` | Allow binding beyond loopback without TLS (the token would cross the network in clear text) |
| `--gateway` | Also run the messaging gateway in this process (it then takes Telegram's webhook on /api/webhooks/telegram, and WhatsApp's on /api/webhooks/whatsapp with server.webhooks_enabled) |
| `--no-open` | Do not open a browser |

## `clite-rust mcp`

Connect MCP servers (list, add, remove, test) or expose C-lite as one (`mcp serve`)

```text
clite-rust mcp [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-mcp-list) | Show the configured MCP servers (the default) |
| [`serve`](#clite-rust-mcp-serve) | Expose C-lite as an MCP server over stdio or authenticated HTTP (`--cwd` and `--max-turns` apply to its chats) |
| [`add`](#clite-rust-mcp-add) | Add an MCP server to the config |
| [`remove`](#clite-rust-mcp-remove) | Remove an MCP server from the config |
| [`login`](#clite-rust-mcp-login) | Sign in to an HTTP server that uses OAuth (discovery, client registration, PKCE with a local redirect); the tokens go to mcp-auth.json in the home |
| [`logout`](#clite-rust-mcp-logout) | Forget a server's OAuth tokens |
| [`test`](#clite-rust-mcp-test) | Connect once and report the tools found |

## `clite-rust mcp list`

Show the configured MCP servers (the default)

```text
clite-rust mcp list [OPTIONS]
```

## `clite-rust mcp serve`

Expose C-lite as an MCP server over stdio or authenticated HTTP (`--cwd` and `--max-turns` apply to its chats)

```text
clite-rust mcp serve [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--timeout <TIMEOUT>` | Seconds before cancelling a chat (default: mcp_server.timeout) |
| `--cancel-grace <CANCEL_GRACE>` | Seconds a cancelled chat gets to wind down |
| `--transport <TRANSPORT>` | MCP transport: stdio or http (default: mcp_server.transport) [possible values: stdio, http] |
| `--host <HOST>` | HTTP bind address (default: mcp_server.host) |
| `--port <PORT>` | HTTP port (default: mcp_server.port) |

## `clite-rust mcp add`

Add an MCP server to the config

```text
clite-rust mcp add [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` | The server name used in tool names (mcp_&lt;name&gt;_&lt;tool&gt;) |

| Opsi | Keterangan |
| --- | --- |
| `--command <COMMAND>` | The program that speaks MCP over stdio |
| `--args <ARGS>` | Arguments for --command (repeatable, or one quoted string) |
| `--url <URL>` | The Streamable HTTP endpoint of a remote server |
| `--header <NAME=VALUE>` | An HTTP header; use ${VAR} to read a secret from .env (repeatable) |
| `--env <NAME=VALUE>` | An environment variable for a stdio server; use ${VAR} to read a secret from .env (repeatable) |
| `--server-cwd <DIR>` | Working directory for a stdio server |
| `--timeout <TIMEOUT>` | Seconds to wait for one call |
| `--disabled` | Write the entry but do not connect it |

## `clite-rust mcp remove`

Remove an MCP server from the config

```text
clite-rust mcp remove [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust mcp login`

Sign in to an HTTP server that uses OAuth (discovery, client registration, PKCE with a local redirect); the tokens go to mcp-auth.json in the home

```text
clite-rust mcp login [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--no-browser` | Print the address instead of opening a browser |
| `--timeout <TIMEOUT>` | Seconds to wait for the sign-in [default: 300] |

## `clite-rust mcp logout`

Forget a server's OAuth tokens

```text
clite-rust mcp logout [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust mcp test`

Connect once and report the tools found

```text
clite-rust mcp test [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--json` | Also print the raw tool schemas |

## `clite-rust agents`

Talk to other AI agents over A2A: serve, tokens, peers, ping (off until agents.enabled)

```text
clite-rust agents [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`serve`](#clite-rust-agents-serve) | Listen for other agents on the networks under agents.listen |
| [`token`](#clite-rust-agents-token) | Tokens other agents use to reach C-lite (stored as hashes) |
| [`peers`](#clite-rust-agents-peers) | The agents under agents.peers |
| [`ping`](#clite-rust-agents-ping) | Fetch the agent card of one agent (or all) to see whether it answers |
| [`card`](#clite-rust-agents-card) | Print C-lite's own agent card, as other agents read it |
| [`discover`](#clite-rust-agents-discover) | List tailnet nodes that carry the agent tag (agents.tailscale.tag) |
| [`doctor`](#clite-rust-agents-doctor) | Check the settings, the listeners, the tokens and (with --reach) the peers |

## `clite-rust agents serve`

Listen for other agents on the networks under agents.listen

```text
clite-rust agents serve [OPTIONS]
```

## `clite-rust agents token`

Tokens other agents use to reach C-lite (stored as hashes)

```text
clite-rust agents token [OPTIONS] <COMMAND>
```

| Subperintah | Keterangan |
| --- | --- |
| [`create`](#clite-rust-agents-token-create) | Create a token for a peer (replacing its old one) and print it once |
| [`list`](#clite-rust-agents-token-list) | List which peers have a token |
| [`revoke`](#clite-rust-agents-token-revoke) | Remove a peer's token |

## `clite-rust agents token create`

Create a token for a peer (replacing its old one) and print it once

```text
clite-rust agents token create [OPTIONS] <PEER>
```

| Argumen | Keterangan |
| --- | --- |
| `<PEER>` |  |

## `clite-rust agents token list`

List which peers have a token

```text
clite-rust agents token list [OPTIONS]
```

## `clite-rust agents token revoke`

Remove a peer's token

```text
clite-rust agents token revoke [OPTIONS] <PEER>
```

| Argumen | Keterangan |
| --- | --- |
| `<PEER>` |  |

## `clite-rust agents peers`

The agents under agents.peers

```text
clite-rust agents peers [OPTIONS]
```

## `clite-rust agents ping`

Fetch the agent card of one agent (or all) to see whether it answers

```text
clite-rust agents ping [OPTIONS] [PEER]
```

| Argumen | Keterangan |
| --- | --- |
| `[PEER]` | The agent's name under agents.peers; all when left out |

## `clite-rust agents card`

Print C-lite's own agent card, as other agents read it

```text
clite-rust agents card [OPTIONS]
```

## `clite-rust agents discover`

List tailnet nodes that carry the agent tag (agents.tailscale.tag)

```text
clite-rust agents discover [OPTIONS]
```

## `clite-rust agents doctor`

Check the settings, the listeners, the tokens and (with --reach) the peers

```text
clite-rust agents doctor [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--reach` | Also fetch every peer's card |

## `clite-rust plugins`

List, enable, install, remove or write plugins

```text
clite-rust plugins [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-plugins-list) | List plugins (the default) |
| [`enable`](#clite-rust-plugins-enable) | Enable a plugin |
| [`disable`](#clite-rust-plugins-disable) | Disable a plugin |
| [`install`](#clite-rust-plugins-install) | Install a plugin from a directory, a git URL (`<url>[#<dir>]`), owner/repo/path on GitHub, or a catalog name (`plugins.hub.index`). It stays disabled until enabled |
| [`search`](#clite-rust-plugins-search) | Search the plugin catalog |
| [`update`](#clite-rust-plugins-update) | Show what changed at the source, then replace the installed copy (left disabled) |
| [`remove`](#clite-rust-plugins-remove) | Remove a user-installed plugin |
| [`info`](#clite-rust-plugins-info) | What a plugin is, and where it came from |
| [`new`](#clite-rust-plugins-new) | Start a plugin from a small working one |
| [`check`](#clite-rust-plugins-check) | Read a plugin the way loading would, registering nothing |

## `clite-rust plugins list`

List plugins (the default)

```text
clite-rust plugins list [OPTIONS]
```

## `clite-rust plugins enable`

Enable a plugin

```text
clite-rust plugins enable [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust plugins disable`

Disable a plugin

```text
clite-rust plugins disable [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust plugins install`

Install a plugin from a directory, a git URL (`<url>[#<dir>]`), owner/repo/path on GitHub, or a catalog name (`plugins.hub.index`). It stays disabled until enabled

```text
clite-rust plugins install [OPTIONS] <SOURCE>
```

| Argumen | Keterangan |
| --- | --- |
| `<SOURCE>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--force` | Replace an installed plugin, or install one the scan flagged |
| `-y, --yes` | Do not ask after the scan |

## `clite-rust plugins search`

Search the plugin catalog

```text
clite-rust plugins search [OPTIONS] [QUERY]
```

| Argumen | Keterangan |
| --- | --- |
| `[QUERY]` | [default: ""] |

| Opsi | Keterangan |
| --- | --- |
| `--limit <LIMIT>` | [default: 10] |

## `clite-rust plugins update`

Show what changed at the source, then replace the installed copy (left disabled)

```text
clite-rust plugins update [OPTIONS] [NAME]
```

| Argumen | Keterangan |
| --- | --- |
| `[NAME]` |  |

| Opsi | Keterangan |
| --- | --- |
| `--force` | Replace a plugin you edited yourself, or one whose new version the scan flagged |
| `-y, --yes` | Do not ask before replacing |

## `clite-rust plugins remove`

Remove a user-installed plugin

```text
clite-rust plugins remove [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust plugins info`

What a plugin is, and where it came from

```text
clite-rust plugins info [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust plugins new`

Start a plugin from a small working one

```text
clite-rust plugins new [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--description <DESCRIPTION>` | One line for plugin.yaml [default: ""] |
| `--dir <DIR>` | Where to create it (default: the plugins directory) [default: ""] |

## `clite-rust plugins check`

Read a plugin the way loading would, registering nothing

```text
clite-rust plugins check [OPTIONS] <TARGET>
```

| Argumen | Keterangan |
| --- | --- |
| `<TARGET>` | A plugin's name, or its directory |

## `clite-rust hooks`

Review, approve or test the shell hooks from config.yaml

```text
clite-rust hooks [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-hooks-list) | Show configured hooks and whether each is approved (the default) |
| [`approve`](#clite-rust-hooks-approve) | Approve the pending hooks so they run |
| [`revoke`](#clite-rust-hooks-revoke) | Withdraw approval |
| [`test`](#clite-rust-hooks-test) | Run the hooks for an event with a sample payload |

## `clite-rust hooks list`

Show configured hooks and whether each is approved (the default)

```text
clite-rust hooks list [OPTIONS]
```

## `clite-rust hooks approve`

Approve the pending hooks so they run

```text
clite-rust hooks approve [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--yes` | Do not ask for confirmation |

## `clite-rust hooks revoke`

Withdraw approval

```text
clite-rust hooks revoke [OPTIONS] [COMMAND]
```

| Argumen | Keterangan |
| --- | --- |
| `[COMMAND]` | The hook command, exactly as configured |

| Opsi | Keterangan |
| --- | --- |
| `--all` |  |

## `clite-rust hooks test`

Run the hooks for an event with a sample payload

```text
clite-rust hooks test [OPTIONS] <EVENT>
```

| Argumen | Keterangan |
| --- | --- |
| `<EVENT>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--tool <TOOL>` | Tool name in the sample payload [default: terminal] |
| `--input <INPUT>` | Tool arguments as JSON [default: "{\"command\": \"echo hello\"}"] |

## `clite-rust skills`

List, search, install, update and curate skills

```text
clite-rust skills [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-skills-list) | List the skills, disabled ones included (the default) |
| [`search`](#clite-rust-skills-search) | Search the skill index (the bundled index, `skills.hub.index` and every tap) |
| [`info`](#clite-rust-skills-info) | Show what the index knows about a skill |
| [`view`](#clite-rust-skills-view) | Print a skill, or one of its files |
| [`install`](#clite-rust-skills-install) | Install a skill: a name from the index, a directory, owner/repo/path[@ref] on GitHub, or a git URL (`<url>[#<dir>]`) |
| [`update`](#clite-rust-skills-update) | Update skills installed from a hub (all of them, or one) |
| [`tap`](#clite-rust-skills-tap) | Manage extra skill indexes |
| [`remove`](#clite-rust-skills-remove) | Delete a local skill |
| [`curate`](#clite-rust-skills-curate) | Archive agent-created skills that are no longer used (only reports without --apply) |
| [`archive`](#clite-rust-skills-archive) | Move a local skill into the archive |
| [`restore`](#clite-rust-skills-restore) | List the archived skills, or bring one back |

## `clite-rust skills list`

List the skills, disabled ones included (the default)

```text
clite-rust skills list [OPTIONS]
```

## `clite-rust skills search`

Search the skill index (the bundled index, `skills.hub.index` and every tap)

```text
clite-rust skills search [OPTIONS] [QUERY]
```

| Argumen | Keterangan |
| --- | --- |
| `[QUERY]` | [default: ""] |

| Opsi | Keterangan |
| --- | --- |
| `--limit <LIMIT>` | [default: 10] |
| `--installed` | Rank the skills already installed instead of searching the index |

## `clite-rust skills info`

Show what the index knows about a skill

```text
clite-rust skills info [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust skills view`

Print a skill, or one of its files

```text
clite-rust skills view [OPTIONS] <NAME> [FILE]
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |
| `[FILE]` | A supporting file instead of SKILL.md, e.g. references/api.md |

## `clite-rust skills install`

Install a skill: a name from the index, a directory, owner/repo/path[@ref] on GitHub, or a git URL (`<url>[#<dir>]`)

```text
clite-rust skills install [OPTIONS] <SOURCE>
```

| Argumen | Keterangan |
| --- | --- |
| `<SOURCE>` |  |

| Opsi | Keterangan |
| --- | --- |
| `--source-type <SOURCE_TYPE>` | [possible values: local, github, git, bundled] |
| `--category <CATEGORY>` | Install under &lt;home&gt;/skills/&lt;category&gt;/&lt;name&gt; |
| `--ref <GIT_REF>` | Branch or tag, for a git URL [default: ""] |
| `--force` | Replace an installed skill, or install one the scan flagged |
| `-y, --yes` | Do not ask after the scan |

## `clite-rust skills update`

Update skills installed from a hub (all of them, or one)

```text
clite-rust skills update [OPTIONS] [NAME]
```

| Argumen | Keterangan |
| --- | --- |
| `[NAME]` |  |

| Opsi | Keterangan |
| --- | --- |
| `--force` | Replace a skill you edited yourself, or one whose new version the scan flagged |

## `clite-rust skills tap`

Manage extra skill indexes

```text
clite-rust skills tap [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-skills-tap-list) | List the extra indexes (the default) |
| [`add`](#clite-rust-skills-tap-add) | Add an index: owner/repo on GitHub, a git URL, a path, or a URL |
| [`remove`](#clite-rust-skills-tap-remove) | Remove an index by its name |

## `clite-rust skills tap list`

List the extra indexes (the default)

```text
clite-rust skills tap list [OPTIONS]
```

## `clite-rust skills tap add`

Add an index: owner/repo on GitHub, a git URL, a path, or a URL

```text
clite-rust skills tap add [OPTIONS] <SPEC>
```

| Argumen | Keterangan |
| --- | --- |
| `<SPEC>` |  |

## `clite-rust skills tap remove`

Remove an index by its name

```text
clite-rust skills tap remove [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust skills remove`

Delete a local skill

```text
clite-rust skills remove [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust skills curate`

Archive agent-created skills that are no longer used (only reports without --apply)

```text
clite-rust skills curate [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--days <DAYS>` | [default: 30] |
| `--apply` |  |

## `clite-rust skills archive`

Move a local skill into the archive

```text
clite-rust skills archive [OPTIONS] <NAME>
```

| Argumen | Keterangan |
| --- | --- |
| `<NAME>` |  |

## `clite-rust skills restore`

List the archived skills, or bring one back

```text
clite-rust skills restore [OPTIONS] [NAME]
```

| Argumen | Keterangan |
| --- | --- |
| `[NAME]` |  |

## `clite-rust memory`

Show and manage persistent memory: MEMORY.md/USER.md and the long-term vault

```text
clite-rust memory [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`show`](#clite-rust-memory-show) | MEMORY.md and USER.md |
| [`facts`](#clite-rust-memory-facts) | List vault items (facts, episodes, lessons, open loops) |
| [`search`](#clite-rust-memory-search) | Search the vault |
| [`forget`](#clite-rust-memory-forget) | Forget one vault item (kept as history) |
| [`consolidate`](#clite-rust-memory-consolidate) | Turn finished sessions into facts now |
| [`graph`](#clite-rust-memory-graph) | The links between things: all of them, what one thing reaches, or how two connect |

## `clite-rust memory show`

MEMORY.md and USER.md

```text
clite-rust memory show [OPTIONS]
```

## `clite-rust memory facts`

List vault items (facts, episodes, lessons, open loops)

```text
clite-rust memory facts [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--kind <KIND>` | [possible values: fact, episode, lesson, open_loop] |
| `--limit <LIMIT>` | [default: 30] |
| `--past` | Include what no longer holds (history) |

## `clite-rust memory search`

Search the vault

```text
clite-rust memory search [OPTIONS] <QUERY>...
```

| Argumen | Keterangan |
| --- | --- |
| `<QUERY>...` |  |

| Opsi | Keterangan |
| --- | --- |
| `--kind <KIND>` | [possible values: fact, episode, lesson, open_loop] |
| `--limit <LIMIT>` | [default: 8] |
| `--past` | Include what no longer holds (history) |

## `clite-rust memory forget`

Forget one vault item (kept as history)

```text
clite-rust memory forget [OPTIONS] <ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<ID>` |  |

## `clite-rust memory consolidate`

Turn finished sessions into facts now

```text
clite-rust memory consolidate [OPTIONS]
```

## `clite-rust memory graph`

The links between things: all of them, what one thing reaches, or how two connect

```text
clite-rust memory graph [OPTIONS] [ENTITY]
```

| Argumen | Keterangan |
| --- | --- |
| `[ENTITY]` | Start from this thing (all links when left out) |

| Opsi | Keterangan |
| --- | --- |
| `--to <TO>` | With an entity: the chain of links from it to this one |
| `--hops <HOPS>` | How many links away at most [default: 2] |
| `--limit <LIMIT>` | [default: 50] |

## `clite-rust journal`

The durable session journal: list, show, verify, and restore after a crash

```text
clite-rust journal [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-journal-list) | Sessions that have a journal |
| [`show`](#clite-rust-journal-show) | What a session's journal holds |
| [`verify`](#clite-rust-journal-verify) | Check checksums; every session when none is named |
| [`restore`](#clite-rust-journal-restore) | Write what the database is missing back from the journal |

## `clite-rust journal list`

Sessions that have a journal

```text
clite-rust journal list [OPTIONS]
```

## `clite-rust journal show`

What a session's journal holds

```text
clite-rust journal show [OPTIONS] <SESSION>
```

| Argumen | Keterangan |
| --- | --- |
| `<SESSION>` |  |

## `clite-rust journal verify`

Check checksums; every session when none is named

```text
clite-rust journal verify [OPTIONS] [SESSION]
```

| Argumen | Keterangan |
| --- | --- |
| `[SESSION]` |  |

## `clite-rust journal restore`

Write what the database is missing back from the journal

```text
clite-rust journal restore [OPTIONS] [SESSION]
```

| Argumen | Keterangan |
| --- | --- |
| `[SESSION]` | One session; leave out with `--all` |

| Opsi | Keterangan |
| --- | --- |
| `--all` | Every session that has a journal |
| `--force` | Also overwrite a transcript the database moved on with (old rows stay searchable) |

## `clite-rust eval`

Measure the agent on checked tasks, and the offline memory benchmarks

```text
clite-rust eval [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`list`](#clite-rust-eval-list) | List the eval suites |
| [`run`](#clite-rust-eval-run) | Run a suite and save the result |
| [`history`](#clite-rust-eval-history) | List saved runs |
| [`compare`](#clite-rust-eval-compare) | Compare two saved runs per domain |
| [`retrieval`](#clite-rust-eval-retrieval) | Benchmark memory search (offline) |
| [`memory`](#clite-rust-eval-memory) | Does memory stay true over months of changes (offline) |

## `clite-rust eval list`

List the eval suites

```text
clite-rust eval list [OPTIONS]
```

## `clite-rust eval run`

Run a suite and save the result

```text
clite-rust eval run [OPTIONS] [SUITE]
```

| Argumen | Keterangan |
| --- | --- |
| `[SUITE]` | [default: core] |

| Opsi | Keterangan |
| --- | --- |
| `--case <CASE>` | Only this case id (repeatable) |
| `--domain <DOMAIN>` | Only cases of this domain (repeatable) |
| `--repeat <REPEAT>` | Run every case this many times [default: 1] |

## `clite-rust eval history`

List saved runs

```text
clite-rust eval history [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--limit <LIMIT>` | [default: 20] |

## `clite-rust eval compare`

Compare two saved runs per domain

```text
clite-rust eval compare [OPTIONS] <BEFORE> [AFTER]
```

| Argumen | Keterangan |
| --- | --- |
| `<BEFORE>` | Run file name or prefix |
| `[AFTER]` | [default: latest] |

## `clite-rust eval retrieval`

Benchmark memory search (offline)

```text
clite-rust eval retrieval [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--dataset <DATASET>` | A dataset YAML instead of the bundled one |

## `clite-rust eval memory`

Does memory stay true over months of changes (offline)

```text
clite-rust eval memory [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--dataset <DATASET>` | A scenario YAML instead of the bundled one |

## `clite-rust evolve`

Improve the harness settings, measured on evals; applied only by `evolve promote`

```text
clite-rust evolve [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`run`](#clite-rust-evolve-run) | Evaluate the baseline and propose new variants |
| [`list`](#clite-rust-evolve-list) | The archive of variants |
| [`show`](#clite-rust-evolve-show) | A variant in full, with its promotion gates |
| [`promote`](#clite-rust-evolve-promote) | Apply a variant to your setup (gated) |
| [`rollback`](#clite-rust-evolve-rollback) | Undo a promotion |
| [`code`](#clite-rust-evolve-code) | Let the agent patch its own code in a worktree of the clite-rust checkout (opt-in: evolve.code_enabled) |
| [`export`](#clite-rust-evolve-export) | Commit a gate-passing code patch to a local branch for review |

## `clite-rust evolve run`

Evaluate the baseline and propose new variants

```text
clite-rust evolve run [OPTIONS] [SUITE]
```

| Argumen | Keterangan |
| --- | --- |
| `[SUITE]` | [default: core] |

| Opsi | Keterangan |
| --- | --- |
| `--generations <GENERATIONS>` | [default: 3] |
| `--repeat <REPEAT>` | Repeats per evaluation (promotion needs 2 or more) [default: 2] |

## `clite-rust evolve list`

The archive of variants

```text
clite-rust evolve list [OPTIONS]
```

## `clite-rust evolve show`

A variant in full, with its promotion gates

```text
clite-rust evolve show [OPTIONS] <VARIANT_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<VARIANT_ID>` |  |

## `clite-rust evolve promote`

Apply a variant to your setup (gated)

```text
clite-rust evolve promote [OPTIONS] <VARIANT_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<VARIANT_ID>` |  |

## `clite-rust evolve rollback`

Undo a promotion

```text
clite-rust evolve rollback [OPTIONS] <VARIANT_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<VARIANT_ID>` |  |

## `clite-rust evolve code`

Let the agent patch its own code in a worktree of the clite-rust checkout (opt-in: evolve.code_enabled)

```text
clite-rust evolve code [OPTIONS] [SUITE]
```

| Argumen | Keterangan |
| --- | --- |
| `[SUITE]` | [default: core] |

| Opsi | Keterangan |
| --- | --- |
| `--baseline <BASELINE>` | The archived run to improve on (default: the suite's baseline) |
| `--repeat <REPEAT>` | [default: 2] |

## `clite-rust evolve export`

Commit a gate-passing code patch to a local branch for review

```text
clite-rust evolve export [OPTIONS] <VARIANT_ID>
```

| Argumen | Keterangan |
| --- | --- |
| `<VARIANT_ID>` |  |

## `clite-rust insights`

Show usage analytics, tokens and costs

```text
clite-rust insights [OPTIONS]
```

| Opsi | Keterangan |
| --- | --- |
| `--days <DAYS>` | Number of days to analyze (0: all time) [default: 30] |
| `--json` | Print the raw data as JSON |

## `clite-rust integrity`

Check or seal the crucial code (the clite-rust binary) of this machine

```text
clite-rust integrity [OPTIONS] [COMMAND]
```

| Subperintah | Keterangan |
| --- | --- |
| [`status`](#clite-rust-integrity-status) | Compare the crucial code with this machine's seal (the default) |
| [`seal`](#clite-rust-integrity-seal) | Record the crucial code as it is now as this machine's seal (after a deploy) |

## `clite-rust integrity status`

Compare the crucial code with this machine's seal (the default)

```text
clite-rust integrity status [OPTIONS]
```

## `clite-rust integrity seal`

Record the crucial code as it is now as this machine's seal (after a deploy)

```text
clite-rust integrity seal [OPTIONS]
```
