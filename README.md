# clite-rust

C-lite yang ditulis ulang dari nol dalam Rust. Programnya terpisah dari C-lite Python: folder
sendiri, binary sendiri (`clite-rust`), dan home sendiri (`~/.clite-rust`), jadi versi lama tetap
dipakai seperti biasa.

| Panggilan | Isi |
| --- | --- |
| `clite-tui` | C-lite lama: backend Python + TUI Node (`clite --tui`) |
| `clite-rust` | C-lite baru: satu binary Rust, TUI ratatui, tanpa Python dan Node |

## Pasang

```bash
cd clite-rust
cargo install --path crates/clite-cli      # memasang binary clite-rust ke ~/.cargo/bin
# opsional, nama untuk versi lama:
alias clite-tui='clite --tui'
```

Butuh Rust 1.97 atau lebih baru. Build rilis memakai LTO penuh (`cargo build --release`).

## Pakai

```bash
clite-rust                      # TUI
clite-rust --provider mock      # coba tanpa API key
clite-rust chat -q "halo"       # satu pertanyaan, jawaban ke stdout
clite-rust -c                   # lanjutkan sesi terakhir
clite-rust -r <id>              # buka sesi tertentu
clite-rust sessions list|show|search|export|delete|rename
clite-rust config path|show|get|set|unset
clite-rust model [nama]
clite-rust providers
clite-rust doctor
```

Konfigurasi memakai nama kunci yang sama dengan `config.yaml` C-lite Python, jadi file lama
bisa disalin ke `~/.clite-rust/config.yaml`. API key dibaca dari environment, lalu
`~/.clite-rust/.env`, lalu (hanya dibaca) `~/.clite/.env`. Database sesi tidak dibagi: clite-rust
tidak pernah menulis ke `~/.clite`.

## Struktur

| Crate | Isi |
| --- | --- |
| `clite-core` | Tipe pesan, trait Provider/Tool/Approver, config, path |
| `clite-providers` | OpenAI-compatible (OpenAI, OpenRouter, DeepSeek, Gemini, Ollama, kustom), Anthropic Messages, mock |
| `clite-tools` | read/write/patch/search file, terminal, process, execute_code, todo, clarify, delegate_task, web_fetch, web_search (Tavily), skills, dan gate persetujuan |
| `clite-state` | Sesi SQLite + FTS5, MEMORY.md / USER.md |
| `clite-agent` | Loop agent, retry/fallback, kompresi konteks, delegasi, prompt sistem, runtime sesi, slash command |
| `clite-tui` | TUI ratatui |
| `clite-cli` | Binary `clite-rust` |

## Belum diport

Gateway (Telegram, WhatsApp, email, webhook), server HTTP/dashboard, desktop dan Android, cron
dan loop otonom, plugin dan hook, MCP client/server, ACP, vault memori dan konsolidasi,
browser/vision/gambar/suara, backend terminal docker/ssh, checkpoint/rollback, OAuth, Bedrock,
Vertex, dan Responses API OpenAI. Mode persetujuan `smart` berjalan seperti `manual`.

## Cek

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```
