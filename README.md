# clite-rust

clite-rust adalah agent terminal: ia membaca dan menulis file, menjalankan perintah, mencari di
web, dan memakai skill atas permintaan Anda, dengan persetujuan untuk tindakan yang berisiko.
Semuanya satu binary Rust (`clite-rust`): TUI, mode satu pertanyaan, server untuk dashboard web
dan aplikasi, gateway chat (Telegram, Discord, Slack, WhatsApp), penjadwal tugas, serta MCP
client dan server.

## Pasang

Butuh Rust 1.97 atau lebih baru.

```bash
git clone https://github.com/ni-zham/clite.git
cd clite
cargo install --path crates/clite-cli      # memasang clite-rust ke ~/.cargo/bin
```

Fitur opsional saat build:

```bash
cargo install --path crates/clite-cli --features computer          # tool computer (X11, Windows, macOS)
cargo install --path crates/clite-cli --features computer-wayland  # tool computer di Wayland
```

Dashboard web sudah tertanam di binary, jadi tidak perlu Node untuk memakainya.

## Pakai

```bash
clite-rust                          # TUI
clite-rust --provider mock          # coba tanpa API key
clite-rust chat -q "halo"           # satu pertanyaan, jawaban ke stdout
clite-rust -c                       # lanjutkan sesi terakhir
clite-rust -r <id>                  # buka sesi tertentu
clite-rust model [nama]             # lihat atau ganti model default
clite-rust providers                # provider dan status kredensialnya
clite-rust sessions list|show|search|export|delete|rename
clite-rust config path|show|get|set|unset
clite-rust backup now|list|restore  # cadangkan setelan ke Google Drive (juga /backup di TUI)
clite-rust doctor                   # periksa instalasi
clite-rust dashboard                # server + buka dashboard di browser
clite-rust serve                    # server HTTP/WebSocket untuk dashboard dan aplikasi
clite-rust gateway                  # gateway chat
clite-rust cron list|add|run|...    # tugas terjadwal
clite-rust tasks                    # loop otonom: antrean, permintaan izin, stop dan start
clite-rust mcp list|add|test|serve  # sambungkan MCP server, atau jalankan clite-rust sebagai MCP server
```

Gambar dan PDF yang dilampirkan (`/image`, `--image`, atau file di chat gateway) dibaca dulu
dengan OCR sebelum model utama melihatnya: lewat model OCR di `auxiliary.ocr`, Tesseract, atau
model utama sendiri bila tidak ada model OCR. Lihat [konfigurasi](docs/konfigurasi.md#lampiran-dan-ocr-otomatis).

Mode izin dipilih dengan `--permission-mode normal|accept-edits|plan|auto` atau digilir dengan
Shift+Tab di TUI. Bawaannya C-lite mulai di mode auto dengan `approvals.ask: none`: tidak ada
yang minta persetujuan, aksi destruktif juga; `approvals.ask: destructive` menyalakan lagi
pertanyaan untuk aksi destruktif (lihat [konfigurasi](docs/konfigurasi.md#tanpa-persetujuan-bawaan)).
Daftar lengkap perintah: `clite-rust --help`.

## Konfigurasi dan home

Semua data ada di satu folder home: `~/.clite-rust`, atau `$CLITE_RUST_HOME` bila diisi. Profil
(`-p nama`) memakai home sendiri di `<home>/profiles/<nama>`.

| Path | Isi |
| --- | --- |
| `config.yaml` | Konfigurasi; kunci yang tidak ditulis memakai nilai bawaan |
| `.env` | API key dan token, format `KUNCI=nilai` |
| `state.db` | Sesi dan transkrip (SQLite, pencarian FTS5) |
| `journal/` | Jurnal sesi append-only untuk pemulihan setelah crash |
| `memories/` | `MEMORY.md`, `USER.md`, dan vault memori jangka panjang (`vault.sqlite3`) |
| `skills/` | Skill yang dipasang |
| `logs/` | `clite-rust.log` dan log audit server |
| `SOUL.md` | Opsional: mengganti identitas agent di prompt sistem |
| `backups/` | Salinan file yang ditimpa saat cadangan dari Google Drive dipulihkan |

API key dibaca dari environment lebih dulu, lalu dari `<home>/.env`. Bila ada, `.env` di
`~/.clite` (atau `$CLITE_HOME`) juga dibaca, hanya baca; clite-rust tidak pernah menulis ke sana.

Contoh `config.yaml` minimal, dengan `DEEPSEEK_API_KEY` di `.env`:

```yaml
model:
  provider: deepseek
  default: deepseek-chat
approvals:
  mode: normal
```

Satu nilai bisa diubah tanpa membuka editor: `clite-rust config set model.default <model>`.
Kunci yang tersedia: [docs/konfigurasi.md](docs/konfigurasi.md).

## Struktur

Workspace Cargo dengan 17 crate di `crates/`:

| Crate | Isi |
| --- | --- |
| `clite-cli` | Binary `clite-rust`: argumen, subcommand, logging |
| `clite-core` | Tipe pesan, trait Provider/Tool, konfigurasi, path home, mode izin, hook |
| `clite-providers` | Provider model: Chat Completions kompatibel OpenAI (OpenAI, OpenRouter, DeepSeek, Gemini, Groq, Mistral, Ollama, endpoint kustom, dan lainnya), Anthropic Messages, mock offline |
| `clite-tools` | Tool bawaan (file, terminal, process, execute_code, todo, web, skills, delegate_task, provider_add, mikrotik, artex, computer) dan gerbang persetujuan |
| `clite-agent` | Loop agent, retry dan fallback, kompresi konteks, subagent, prompt sistem, runtime sesi, slash command |
| `clite-state` | Penyimpanan sesi (SQLite + FTS5), `MEMORY.md`/`USER.md`, jurnal sesi |
| `clite-memory` | Memori jangka panjang: vault fakta, episode, pelajaran dan open loop, graf relasi antar hal, recall hibrida, konsolidasi |
| `clite-ext` | MCP client, plugin, shell hook, skills hub dan skill bawaan |
| `clite-tui` | TUI (ratatui) |
| `clite-rpc` | Protokol JSON-RPC untuk semua front-end (stdio dan WebSocket), ACP untuk editor |
| `clite-server` | Server HTTP dan WebSocket: dashboard tertanam, token akses, API kompatibel OpenAI opsional, webhook |
| `clite-gateway` | Gateway chat: Telegram, Discord, Slack, WhatsApp |
| `clite-cron` | Tugas terjadwal, goal jangka panjang, loop tugas otonom, inisiatif dan model kebiasaan user |
| `clite-mcp-server` | clite-rust sebagai MCP server (stdio, dan Streamable HTTP dengan autentikasi) |
| `clite-a2a` | Konektor antar-agen: klien dan server A2A |
| `clite-backup` | Cadangan pengaturan ke Google Drive: `config.yaml`, `SOUL.md`, `.env` terenkripsi passphrase |
| `clite-relaydesk` | Opsional (feature `relaydesk`): tool `relaydesk_*` untuk mengendalikan PC lain lewat gateway RelayDesk (MCP) |
| `clite-computer` | Tangkapan layar, input mouse/keyboard, dan perekam contoh (belajar dari user) untuk tool `computer` |
| `clite-desktop` | Aplikasi desktop: jendela native yang menjalankan `clite-rust serve` dan membuka dashboard |

## Aplikasi

| Folder | Isi |
| --- | --- |
| `apps/web` | Dashboard web (React + Vite). Hasil build-nya ada di `crates/clite-server/static` dan tertanam di binary |
| `apps/shared` | Klien protokol JSON-RPC yang dipakai dashboard |
| `crates/clite-desktop` | Aplikasi desktop, butuh webview sistem: `cargo build -p clite-desktop --features window --release` |
| `apps/android` | Aplikasi Android (Java, Gradle) yang tersambung ke `clite-rust serve`; lihat [README-nya](apps/android/README.md) |

## Pengembangan

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release                 # LTO penuh
scripts/package.sh                    # arsip rilis untuk target host, ke dist/
```

Arsip rilis Linux, Windows dan macOS (Intel dan Apple Silicon) dibangun oleh workflow
[Release](.github/workflows/release.yml): jalankan manual dari tab Actions, atau push tag `v*`.
Arsip dan `SHA256SUMS` hanya disimpan sebagai artifact workflow; tidak ada yang dipublikasikan
atau ditandatangani.

Di Windows, tool `terminal` memakai Git Bash bila ada, dan `cmd.exe` bila tidak. Perintah yang
habis waktu atau diinterupsi dihentikan beserta seluruh proses turunannya (`taskkill /T /F`),
tanpa tahap SIGTERM. Backend Docker dan `gateway install`/`start`/`stop` tidak tersedia di
Windows (pakai backend local/ssh dan `gateway run`), dan koneksi ssh tidak dibagi
(ControlMaster). Cek kompilasinya dari Linux: `cargo check --workspace --all-targets --target
x86_64-pc-windows-gnu` (butuh MinGW-w64).

Dashboard (Node 22 atau lebih baru), dari folder `apps/`:

```bash
cd apps
npm ci
npm test
npm run typecheck
npm run build      # menulis ulang crates/clite-server/static
```

Hasil build dashboard ikut di-commit. Sebuah tes Rust mencocokkan hash sumber dashboard dengan
`crates/clite-server/static/build-info.json`, jadi setiap perubahan di `apps/web` atau
`apps/shared` harus diikuti `npm run build`.

## Dokumentasi

- [Arsitektur](docs/arsitektur.md): peta crate dan alur satu giliran
- [Konfigurasi](docs/konfigurasi.md): kunci utama `config.yaml`
- [Cadangan ke Google Drive](docs/cadangan-gdrive.md): `/backup` dan `clite-rust backup`
- [Konektor ARTEX](docs/konektor-artex.md): contoh menyambungkan MCP server
- [Konektor RelayDesk](docs/konektor-relaydesk.md): mengendalikan PC lain lewat gateway RelayDesk (feature `relaydesk`, mati bawaan)
- [Host jarak jauh](docs/host-jarak-jauh.md): terminal dan tool file di mesin lain lewat SSH atau WinRM (Windows)
- [Konektor antar-agen](docs/konektor-antar-agen.md): C-lite bicara dengan Hermes dan agen lain lewat A2A (opsional)
- [Rancangan konektor antar-agen](docs/rancangan-konektor-antar-agen.md): alasan dan keputusan di baliknya
- [Roadmap](ROADMAP.md): pekerjaan yang masih terbuka

## Lisensi

MIT, lihat [LICENSE](LICENSE).
