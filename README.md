# C-lite (clite-rust)

Agent AI untuk terminal dalam satu binary Rust: membaca dan menulis file, menjalankan perintah,
mencari di web, dan memakai skill atas permintaan Anda, dengan persetujuan untuk tindakan berisiko.

[![CI](https://github.com/ni-zham/clite/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/ni-zham/clite/actions/workflows/ci.yml)
[![Release](https://github.com/ni-zham/clite/actions/workflows/release.yml/badge.svg)](https://github.com/ni-zham/clite/actions/workflows/release.yml)
[![Rust 1.97+](https://img.shields.io/badge/rust-1.97%2B-555555?logo=rust&logoColor=white)](Cargo.toml)
[![Lisensi: MIT](https://img.shields.io/badge/lisensi-MIT-555555)](LICENSE)

- [Ikhtisar](#ikhtisar)
- [Fitur](#fitur)
- [Instalasi](#instalasi)
- [Mulai cepat](#mulai-cepat)
- [Konfigurasi](#konfigurasi)
- [Mode izin](#mode-izin)
- [Referensi perintah](#referensi-perintah)
- [Struktur repositori](#struktur-repositori)
- [Pengembangan](#pengembangan)
- [Rilis](#rilis)
- [Dokumentasi](#dokumentasi)
- [Kontribusi, keamanan, lisensi](#kontribusi-keamanan-lisensi)

## Ikhtisar

`clite-rust` adalah satu executable yang berisi semua bagian C-lite: TUI, mode satu pertanyaan
untuk skrip, server HTTP/WebSocket untuk dashboard web dan aplikasi, gateway chat (Telegram,
Discord, Slack, WhatsApp), penjadwal dan loop tugas otonom, serta MCP client dan server.
Front-end apa pun (TUI, dashboard, aplikasi desktop dan Android, editor lewat ACP) bicara dengan
inti yang sama lewat satu protokol JSON-RPC.

<p align="center">
  <img src="docs/img/dashboard-dark.png" alt="Dashboard web C-lite, tema gelap" width="760">
</p>

## Fitur

- **Banyak provider model**: endpoint kompatibel OpenAI Chat Completions (OpenAI, OpenRouter,
  DeepSeek, Gemini, Groq, Mistral, Ollama, endpoint kustom, dan lainnya), Anthropic Messages, login
  OAuth, rute fallback, dan provider `mock` untuk mencoba tanpa API key.
- **Tool bawaan**: file, terminal (lokal, Docker, SSH), proses, `execute_code`, todo, web,
  skill, subagent (`delegate_task`), MikroTik, ARTEX, dan `computer` (layar, mouse, keyboard).
- **Gerbang persetujuan**: empat mode izin yang digilir dengan Shift+Tab, daftar tolak yang
  berlaku di semua mode, dan path terlindung.
- **Sesi tahan crash**: SQLite dengan pencarian FTS5, jurnal append-only untuk pemulihan,
  checkpoint file dan `/rollback`.
- **Memori jangka panjang**: `MEMORY.md`/`USER.md`, vault fakta, episode, pelajaran dan open loop,
  graf relasi antar hal, recall hibrida, konsolidasi otomatis.
- **Lampiran dan OCR otomatis**: gambar dan PDF dibaca dulu (model OCR, Tesseract, atau model
  utama) sebelum model utama melihat pesannya.
- **Gateway chat** dengan pairing pengguna, tombol persetujuan, dan antrean pesan saat agent sibuk.
- **Otonomi**: tugas terjadwal (cron), goal jangka panjang, loop tugas dengan rem darurat, dan
  inisiatif berbasis kejadian yang belajar dari kebiasaan user.
- **Ekstensi**: MCP server (stdio dan Streamable HTTP dengan OAuth), plugin, shell hook, skills hub.
- **Konektor antar-agen (A2A)**: bicara dengan Hermes dan agen lain lewat WireGuard atau
  Tailscale; mati secara bawaan.
- **Pengukuran diri**: suite eval, benchmark memori offline, dan `evolve` yang hanya menerapkan
  perubahan yang lolos gerbang.

## Instalasi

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
cargo build -p clite-desktop --features window --release           # aplikasi desktop (butuh webview sistem)
```

Dashboard web sudah tertanam di binary, jadi Node tidak diperlukan untuk memakainya. Arsip siap
pakai untuk Linux, Windows dan macOS dibangun oleh workflow [Release](#rilis). Periksa
instalasi dengan `clite-rust doctor`.

## Mulai cepat

```bash
clite-rust --provider mock                     # coba TUI tanpa API key
echo 'DEEPSEEK_API_KEY=...' >> ~/.clite-rust/.env
clite-rust model deepseek:deepseek-chat        # simpan model default
clite-rust                                     # buka TUI
clite-rust chat -q "ringkas README ini"        # satu pertanyaan, jawaban ke stdout
clite-rust -c                                  # lanjutkan sesi terakhir
clite-rust dashboard                           # server + dashboard di browser
```

Di dalam TUI, ketik `/help` untuk daftar slash command, dan `?` pada draf kosong untuk pintasan
keyboard.

## Konfigurasi

### Folder home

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
| `auth.json`, `mcp-auth.json` | Token OAuth provider model dan MCP server |
| `SOUL.md` | Opsional: mengganti identitas agent di prompt sistem |

API key dibaca dari environment lebih dulu, lalu dari `<home>/.env`. Bila ada, `.env` di
`~/.clite` (atau `$CLITE_HOME`) juga dibaca, hanya baca; clite-rust tidak pernah menulis ke sana.

### Variabel environment

| Variabel | Fungsi |
| --- | --- |
| `CLITE_RUST_HOME` | Lokasi folder home (bawaan `~/.clite-rust`) |
| `CLITE_HOME` | Home C-lite versi Python; `.env`-nya ikut dibaca, hanya baca |
| `CLITE_SESSION_TOKEN` | Token sesi untuk `serve` dan `dashboard`; tanpa ini dibuat satu |
| `CLITE_RPC_PLATFORM` | Nama platform yang dilaporkan sesi `rpc` (bawaan `tui`) |
| `DEEPSEEK_API_KEY`, `TELEGRAM_BOT_TOKEN`, ... | Kredensial provider dan platform chat; `clite-rust providers` dan `clite-rust doctor` menunjukkan yang belum terisi |

### `config.yaml`

File ini digabung di atas nilai bawaan (`crates/clite-core/src/defaults.yaml`), jadi cukup tulis
kunci yang ingin diubah. Contoh:

```yaml
model:
  provider: deepseek
  default: deepseek-chat
fallback_providers:
  - {provider: openrouter, model: deepseek/deepseek-chat}

approvals:
  mode: normal          # normal, accept-edits, plan, auto
  ask: destructive      # hanya aksi yang bisa merusak yang ditanyakan

auxiliary:              # model pembantu untuk membaca lampiran
  ocr: {provider: openai, model: gpt-4o-mini}
ocr:
  mode: auto            # auto, model, local, off

display:
  busy_input_mode: queue    # queue, interrupt, steer, reject
  busy_ack: true
  operator_titles: [Bos, Tuan, Baginda, Yang Mulia]

gateway:
  platforms:
    telegram: {enabled: true, allowed_users: [123456789]}
```

Satu nilai bisa diubah tanpa membuka editor: `clite-rust config set model.default <model>`.

Kunci yang paling sering dipakai:

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `model.provider`, `model.default` | `""` | Provider dan model utama |
| `fallback_providers` | `[]` | `[{provider, model}]`, dicoba berurutan bila provider utama gagal |
| `toolsets` | `["clite-cli"]` | Toolset aktif; tambahkan `mikrotik` atau `artex` |
| `approvals.mode` | `manual` | Mode izin saat start (`manual` sama dengan `normal`) |
| `approvals.ask` | `destructive` | `destructive`, atau `all` untuk menanyakan setiap perubahan |
| `approvals.deny` | `[]` | Glob perintah yang selalu diblokir, juga dalam bypass |
| `terminal.backend` | `local` | `local`, `docker`, atau `ssh` |
| `auxiliary.ocr`, `auxiliary.vision` | kosong | Model pembaca lampiran; `vision` dipakai bila `ocr` kosong |
| `ocr.mode` | `auto` | `auto`, `model`, `local` atau `off` |
| `display.busy_input_mode` | `queue` | Pesan saat agent sibuk: `queue`, `interrupt`, `steer`, `reject` |
| `display.busy_ack` | `true` | Pesan yang masuk antrean langsung dibalas singkat |
| `display.busy_ack_language` | `auto` | `auto`, `id` atau `en` |
| `memory.vault_enabled` | `true` | Vault memori jangka panjang |
| `server.host`, `server.port` | `127.0.0.1`, `0` | Alamat server; di luar loopback butuh TLS |
| `cron.enabled` | `true` | Penjadwal tugas |
| `autonomy.enabled` | `false` | Loop tugas otonom dan peninjauan goal |
| `initiative.enabled` | `true` | C-lite boleh memulai obrolan di chat operator |
| `agents.enabled` | `false` | Konektor antar-agen (A2A) |

Semua kunci, beserta bawaan dan penjelasannya: [docs/referensi/konfigurasi.md](docs/referensi/konfigurasi.md).

## Mode izin

| Mode | Perilaku |
| --- | --- |
| `normal` | Perintah berbahaya dan edit di luar workspace ditanyakan dulu (bawaan) |
| `accept-edits` | Edit file lolos tanpa ditanya (path terlindung tetap ditanyakan); perintah seperti `normal` |
| `plan` | Hanya membaca: agent menyelidiki dan mengusulkan rencana, tidak ada yang diubah |
| `auto` | Model peninjau memutuskan hal yang di `normal` akan ditanyakan; perubahan pengaturan C-lite sendiri tetap ditanyakan ke Anda |
| bypass | Tidak ada yang ditanyakan (penolakan keras tetap berlaku). Hanya lewat `--dangerously-skip-approvals` saat start |

Pilih saat start dengan `--permission-mode`, ganti dengan `/mode`, atau gilir dengan Shift+Tab di
TUI. Daftar aksi yang dianggap destruktif ada di
[konfigurasi](docs/referensi/konfigurasi.md#tool-dan-persetujuan).

## Referensi perintah

Bagian ini memuat **setiap** perintah yang didaftarkan kode: subperintah CLI
(`crates/clite-cli/src/cli.rs` dan modulnya), slash command (`crates/clite-agent/src/slash.rs`),
perintah khusus gateway, dan pintasan keyboard TUI. Tes `crates/clite-cli/tests/cli_reference.rs`
gagal bila ada perintah yang belum tercantum di sini. Setiap opsi dan nilai bawaannya ada di
[docs/referensi/cli.md](docs/referensi/cli.md), yang dibuat otomatis dari `--help`;
`clite-rust <perintah> --help` menampilkan hal yang sama.

### Aturan penulisan

| Notasi | Arti |
| --- | --- |
| `<NAMA>` | Argumen wajib |
| `[NAMA]` | Argumen opsional |
| `<NAMA>...` / `[NAMA]...` | Boleh lebih dari satu kata atau nilai |
| `a\|b` | Pilih salah satu |
| `--opsi <NILAI>` | Opsi bernilai; yang boleh diulang ditandai "berulang" |
| `SESSION` | Id sesi, awalan id, atau judulnya |
| `JOB_ID`, `TASK_ID` | Id lengkap atau awalan unik |

Perintah grup yang dijalankan tanpa subperintah memakai subperintah bawaannya:

| Grup | Sama dengan |
| --- | --- |
| `clite-rust config` | `config show` |
| `clite-rust auth` | `auth status` |
| `clite-rust gateway` | `gateway run` |
| `clite-rust gateway pair` | `gateway pair list` |
| `clite-rust cron` | `cron list` |
| `clite-rust tasks` | `tasks status` |
| `clite-rust goals` | `goals list` |
| `clite-rust memory` | `memory show` |
| `clite-rust journal` | `journal list` |
| `clite-rust mcp`, `plugins`, `hooks`, `skills`, `skills tap`, `hosts`, `mikrotik` | `... list` |
| `clite-rust agents` | `agents peers` |
| `clite-rust eval`, `evolve` | `... list` |
| `clite-rust integrity` | `integrity status` |

`clite-rust serve` tanpa subperintah menjalankan server; `serve token` dan `agents token` wajib
diberi subperintah.

### Opsi global

Berlaku untuk `clite-rust` dan setiap subperintah.

| Opsi | Fungsi |
| --- | --- |
| `-p, --profile <NAME>` | Pakai profil lain (home sendiri: config, sesi, memori) |
| `--provider <NAME>` | Provider untuk run ini |
| `-m, --model <MODEL>` | Model untuk run ini, boleh `provider:model` |
| `--permission-mode <MODE>` | Mode izin saat start: `normal`, `accept-edits`, `plan`, `auto` |
| `--dangerously-skip-approvals` | Mulai dalam mode bypass (nama lama: `--yolo`) |
| `--cwd <DIR>` | Folder kerja untuk tool |
| `-r, --resume <SESSION>` | Buka sesi tertentu |
| `-c, --continue` | Lanjutkan sesi terakhir |
| `-t, --toolsets <LIST>` | Toolset untuk run ini, dipisah koma |
| `--max-turns <N>` | Batas iterasi tool per giliran |
| `-q, --query <TEXT>` | Hanya di tingkat atas: satu prompt lalu keluar, sama dengan `chat -q` |
| `-h, --help`, `-V, --version` | Bantuan, versi |

Tanpa subperintah, `clite-rust` membuka TUI (atau prompt biasa bila bukan di terminal).

### Perintah CLI

<details open>
<summary><b>Chat dan sesi</b></summary>

| Perintah | Fungsi |
| --- | --- |
| `clite-rust chat` | Bicara dengan agent. `-q <TEXT>` satu pertanyaan; `--image <PATH>` lampirkan gambar atau PDF (berulang); `--json` hasil lengkap; `--quiet` jawaban saja; `--tui` atau `--classic` pilih tampilan |
| `clite-rust sessions list` | Sesi terbaru. `-n, --limit <N>` (bawaan 20); `--all` termasuk yang diarsipkan |
| `clite-rust sessions show <SESSION>` | Cetak pesan sebuah sesi; `--all` termasuk catatan internal agent |
| `clite-rust sessions rename <SESSION> <TITLE>...` | Ganti judul sesi |
| `clite-rust sessions delete <SESSION>` | Hapus sesi |
| `clite-rust sessions export <SESSION>` | Tulis sesi sebagai Markdown atau JSON. `--format md\|json`; `-o, --output <FILE>` |
| `clite-rust sessions search <QUERY>...` | Pencarian teks penuh di semua sesi; `-n, --limit <N>` |
| `clite-rust journal list` | Sesi yang punya jurnal |
| `clite-rust journal show <SESSION>` | Isi jurnal sebuah sesi |
| `clite-rust journal verify [SESSION]` | Periksa checksum; semua sesi bila tidak disebut |
| `clite-rust journal restore [SESSION]` | Tulis kembali yang hilang dari database. `--all` semua sesi; `--force` timpa transkrip yang sudah berubah |

</details>

<details>
<summary><b>Model, provider, dan pengaturan</b></summary>

| Perintah | Fungsi |
| --- | --- |
| `clite-rust model [NAME]` | Lihat model saat ini, atau simpan model default (`model` atau `provider:model`) |
| `clite-rust providers` | Daftar provider dan status kredensialnya |
| `clite-rust auth login <PROVIDER>` | Login OAuth ke provider (misalnya `openrouter`). `--flow pkce\|device_code`; `--no-browser` |
| `clite-rust auth status` | Provider yang sudah login; `--json` |
| `clite-rust auth logout <PROVIDER>` | Lupakan token OAuth sebuah provider |
| `clite-rust config path` | Lokasi `config.yaml` |
| `clite-rust config show` | Pengaturan yang Anda ubah; `--all` dengan nilai bawaan |
| `clite-rust config get <KEY>` | Cetak satu nilai (kunci bertitik, misalnya `model.default`) |
| `clite-rust config set <KEY> <VALUE>` | Ubah satu nilai |
| `clite-rust config unset <KEY>` | Kembalikan ke nilai bawaan |
| `clite-rust doctor` | Periksa instalasi |
| `clite-rust insights` | Analitik pemakaian, token dan biaya. `--days <N>` (bawaan 30, `0` semua); `--json` |
| `clite-rust integrity status` | Bandingkan kode inti (binary) dengan segel mesin ini (bawaan) |
| `clite-rust integrity seal` | Rekam kode inti saat ini sebagai segel mesin ini (setelah deploy) |

</details>

<details>
<summary><b>Server, dashboard, dan front-end</b></summary>

| Perintah | Fungsi |
| --- | --- |
| `clite-rust serve` | Server HTTP dan WebSocket untuk dashboard, aplikasi desktop dan Android. `--host`, `--port` (`0` pilih port bebas), `--tls-cert <FILE>`, `--tls-key <FILE>`, `--insecure`, `--gateway` (jalankan gateway di proses yang sama) |
| `clite-rust serve token create <NAME>` | Buat token akses bernama dan cetak sekali; `--days <N>` masa berlaku |
| `clite-rust serve token list` | Daftar token dan kapan terakhir dipakai |
| `clite-rust serve token revoke <NAME>` | Cabut token; klien yang memakainya diputus di pesan berikutnya |
| `clite-rust dashboard` | `serve` lalu buka dashboard di browser. Opsi sama dengan `serve`, ditambah `--no-open` |
| `clite-rust rpc` | JSON-RPC di stdin/stdout, satu pesan per baris (dipakai TUI dan front-end lokal); `--platform <NAME>` |
| `clite-rust acp` | Server Agent Client Protocol untuk editor (Zed dan lainnya), di stdio |

</details>

<details>
<summary><b>Gateway chat</b></summary>

| Perintah | Fungsi |
| --- | --- |
| `clite-rust gateway run` | Jalankan gateway di foreground (bawaan); `--drain <DETIK>` waktu menyelesaikan giliran saat berhenti (bawaan 60) |
| `clite-rust gateway status` | Platform, status gateway, dan pengguna yang dipasangkan |
| `clite-rust gateway install` | Tulis user service (systemd di Linux, launchd di macOS) yang menjalankan `gateway run` |
| `clite-rust gateway uninstall` | Hapus user service |
| `clite-rust gateway start` | Nyalakan user service |
| `clite-rust gateway stop` | Hentikan user service |
| `clite-rust gateway restart` | Mulai ulang user service |
| `clite-rust gateway logs` | Log terbaru user service |
| `clite-rust gateway pair list` | Kode yang menunggu dan pengguna yang disetujui |
| `clite-rust gateway pair approve <PLATFORM> <CODE>` | Setujui pengguna yang diberi kode ini |
| `clite-rust gateway pair revoke <PLATFORM> <USER_ID>` | Cabut akses seorang pengguna |

</details>

<details>
<summary><b>Tugas terjadwal, loop otonom, dan goal</b></summary>

| Perintah | Fungsi |
| --- | --- |
| `clite-rust cron list` | Daftar job |
| `clite-rust cron add <SCHEDULE> <PROMPT>` | Jadwalkan prompt (`30m`, `every 2h`, `0 9 * * 1-5`, atau waktu ISO). `--name`; `--deliver local\|origin\|<platform>:<chat id>`; `--repeat <N>`; `--skill <SKILL>` (berulang); `--script <SCRIPT>` |
| `clite-rust cron history [JOB_ID]` | Riwayat eksekusi |
| `clite-rust cron pause <JOB_ID>` | Jeda job |
| `clite-rust cron resume <JOB_ID>` | Lanjutkan job |
| `clite-rust cron run <JOB_ID>` | Jadikan job jatuh tempo di tick berikutnya |
| `clite-rust cron remove <JOB_ID>` | Hapus job |
| `clite-rust cron tick` | Jalankan sekali semua job yang jatuh tempo |
| `clite-rust cron daemon` | Tetap jalan dan tick berkala; `--interval <DETIK>` (bawaan 60) |
| `clite-rust cron watchdog` | Periksa heartbeat penjadwal dan kanal operator; masalah dilaporkan lewat `autonomy.fallback_channels` (jalankan dari timer sistem) |
| `clite-rust cron calibration` | Seberapa cocok keyakinan loop otonom dengan hasilnya; `--bins <N>` |
| `clite-rust cron ideas` | Yang dipertimbangkan dan diusulkan sesi ide semalam terakhir |
| `clite-rust cron lessons [QUERY]` | Pelajaran yang dipetik loop otonom dari run-nya |
| `clite-rust cron watch` | Pantauan tetap. `--add <TEKS>` (dengan `--threshold <0.1-0.95>`); `--remove <ID>` |
| `clite-rust cron initiative` | Obrolan yang dimulai C-lite. `--silence <30m\|3h\|2d\|off>`; `--unsilence` |
| `clite-rust tasks status` | Loop aktif atau tidak, pemakaian hari ini, dan yang menunggu jawaban |
| `clite-rust tasks list` | Antrean; `--all` termasuk yang selesai |
| `clite-rust tasks show <TASK_ID>` | Rincian satu tugas: prompt, hasil, riwayatnya |
| `clite-rust tasks add <PROMPT>` | Masukkan tugas. `--title`; `--priority low\|normal\|high\|urgent`; `--after <TASK_ID>` (berulang); `--plan` |
| `clite-rust tasks cancel <TASK_ID>` | Batalkan tugas; run yang sedang jalan dihentikan |
| `clite-rust tasks proposals` | Usulan dari C-lite |
| `clite-rust tasks approve <TASK_ID>` | Terima usulan: masuk antrean |
| `clite-rust tasks reject <TASK_ID> [REASON]...` | Tolak usulan: tidak diusulkan lagi |
| `clite-rust tasks reply <TASK_ID> <ANSWER>...` | Jawab tugas yang bertanya, atau beri arahan untuk tugas yang menyerah |
| `clite-rust tasks allow <REQUEST_ID>` | Izinkan sekali aksi yang ditunggu sebuah run (`tasks status` menunjukkan id-nya) |
| `clite-rust tasks deny <REQUEST_ID> [REASON]...` | Tolak aksi yang ditunggu sebuah run |
| `clite-rust tasks stop [REASON]...` | Rem darurat: tidak ada yang baru dimulai, yang jalan kembali ke antrean |
| `clite-rust tasks start` | Lepas rem darurat |
| `clite-rust tasks tick` | Satu putaran sekarang, meski `autonomy.enabled` mati |
| `clite-rust tasks daemon` | Jalankan loop di terminal ini (gateway sudah menjalankannya sendiri) |
| `clite-rust goals list` | Goal dan progres terakhirnya |
| `clite-rust goals add <TITLE> [DESCRIPTION]` | Tambah goal; `--every 6h\|1d\|1w` interval tinjauan (bawaan `1d`) |
| `clite-rust goals show <GOAL_ID>` | Goal dengan semua catatan progres |
| `clite-rust goals pause <GOAL_ID>` | Jeda goal |
| `clite-rust goals resume <GOAL_ID>` | Lanjutkan goal |
| `clite-rust goals done <GOAL_ID>` | Tandai goal selesai |
| `clite-rust goals remove <GOAL_ID>` | Hapus goal |

</details>

<details>
<summary><b>Memori</b></summary>

| Perintah | Fungsi |
| --- | --- |
| `clite-rust memory show` | Isi `MEMORY.md` dan `USER.md` |
| `clite-rust memory facts` | Item vault (fakta, episode, pelajaran, open loop). `--kind fact\|episode\|lesson\|open_loop`; `--limit <N>`; `--past` termasuk riwayat |
| `clite-rust memory search <QUERY>...` | Cari di vault; opsi sama dengan `facts` |
| `clite-rust memory forget <ID>` | Lupakan satu item vault (tetap disimpan sebagai riwayat) |
| `clite-rust memory consolidate` | Ubah sesi yang selesai menjadi fakta sekarang |
| `clite-rust memory graph [ENTITY]` | Graf relasi: semuanya, yang dijangkau satu hal, atau hubungan dua hal. `--to <ENTITY>`; `--hops <N>` (bawaan 2); `--limit <N>` |

</details>

<details>
<summary><b>Ekstensi: MCP, plugin, hook, skill</b></summary>

| Perintah | Fungsi |
| --- | --- |
| `clite-rust mcp list` | MCP server yang dikonfigurasi (bawaan) |
| `clite-rust mcp add <NAME>` | Tambah MCP server. `--command <CMD>` dengan `--args <ARG>` (stdio) atau `--url <URL>` (HTTP); `--header <NAME=VALUE>` dan `--env <NAME=VALUE>` (berulang, `${VAR}` dari `.env`); `--server-cwd <DIR>`; `--timeout <DETIK>`; `--disabled` |
| `clite-rust mcp remove <NAME>` | Hapus MCP server dari config |
| `clite-rust mcp login <NAME>` | Login OAuth ke server HTTP (PKCE dengan redirect lokal). `--no-browser`; `--timeout <DETIK>` |
| `clite-rust mcp logout <NAME>` | Lupakan token OAuth sebuah server |
| `clite-rust mcp test <NAME>` | Sambung sekali dan laporkan tool yang ditemukan; `--json` sertakan skemanya |
| `clite-rust mcp serve` | Jalankan C-lite sebagai MCP server. `--transport stdio\|http`; `--host`; `--port`; `--timeout <DETIK>`; `--cancel-grace <DETIK>` |
| `clite-rust plugins list` | Daftar plugin (bawaan) |
| `clite-rust plugins enable <NAME>` | Nyalakan plugin |
| `clite-rust plugins disable <NAME>` | Matikan plugin |
| `clite-rust plugins install <SOURCE>` | Pasang dari folder, URL git (`<url>[#<dir>]`), `owner/repo/path` GitHub, atau nama katalog; tetap mati sampai dinyalakan. `--force`; `-y, --yes` |
| `clite-rust plugins search [QUERY]` | Cari di katalog plugin; `--limit <N>` |
| `clite-rust plugins update [NAME]` | Tampilkan perubahan di sumber lalu ganti salinan terpasang (tetap mati). `--force`; `-y, --yes` |
| `clite-rust plugins remove <NAME>` | Hapus plugin yang dipasang user |
| `clite-rust plugins info <NAME>` | Apa plugin itu dan dari mana asalnya |
| `clite-rust plugins new <NAME>` | Buat plugin baru dari contoh kecil yang jalan. `--description <TEKS>`; `--dir <DIR>` |
| `clite-rust plugins check <TARGET>` | Baca plugin seperti saat dimuat, tanpa mendaftarkan apa pun |
| `clite-rust hooks list` | Hook dan status persetujuannya (bawaan) |
| `clite-rust hooks approve` | Setujui hook yang menunggu; `--yes` tanpa konfirmasi |
| `clite-rust hooks revoke [COMMAND]` | Tarik persetujuan satu hook; `--all` semuanya |
| `clite-rust hooks test <EVENT>` | Jalankan hook untuk sebuah event dengan payload contoh. `--tool <TOOL>`; `--input <JSON>` |
| `clite-rust skills list` | Daftar skill, termasuk yang dimatikan (bawaan) |
| `clite-rust skills search [QUERY]` | Cari di indeks skill (bawaan, `skills.hub.index`, dan setiap tap). `--limit <N>`; `--installed` |
| `clite-rust skills info <NAME>` | Yang diketahui indeks tentang sebuah skill |
| `clite-rust skills view <NAME> [FILE]` | Cetak skill, atau salah satu file pendukungnya |
| `clite-rust skills install <SOURCE>` | Pasang dari indeks, folder, `owner/repo/path[@ref]` GitHub, atau URL git. `--source-type local\|github\|git\|bundled`; `--category <NAMA>`; `--ref <REF>`; `--force`; `-y, --yes` |
| `clite-rust skills update [NAME]` | Perbarui skill dari hub (semua, atau satu); `--force` |
| `clite-rust skills tap list` | Indeks skill tambahan (bawaan) |
| `clite-rust skills tap add <SPEC>` | Tambah indeks: `owner/repo` GitHub, URL git, path, atau URL |
| `clite-rust skills tap remove <NAME>` | Hapus indeks berdasarkan namanya |
| `clite-rust skills remove <NAME>` | Hapus skill lokal |
| `clite-rust skills curate` | Arsipkan skill buatan agent yang tidak lagi dipakai. `--days <N>` (bawaan 30); `--apply` (tanpa ini hanya laporan) |
| `clite-rust skills archive <NAME>` | Pindahkan skill lokal ke arsip |
| `clite-rust skills restore [NAME]` | Daftar skill yang diarsipkan, atau kembalikan satu |

</details>

<details>
<summary><b>Jaringan dan mesin: SSH, MikroTik, antar-agen</b></summary>

| Perintah | Fungsi |
| --- | --- |
| `clite-rust hosts list` | Inventaris host SSH (`hosts:` di config) (bawaan) |
| `clite-rust hosts check [NAMES]...` | Sambung ke setiap host (atau yang disebut) dan jalankan perintah yang aman |
| `clite-rust mikrotik list` | Router di `mikrotik.routers` dan apakah password-nya terisi (bawaan) |
| `clite-rust mikrotik test [ROUTER]` | Sambung, login, baca identitas dan versi (tidak mengubah apa pun) |
| `clite-rust agents serve` | Dengarkan agen lain di jaringan `agents.listen` |
| `clite-rust agents token create <PEER>` | Buat token untuk sebuah peer (mengganti yang lama) dan cetak sekali |
| `clite-rust agents token list` | Peer yang punya token |
| `clite-rust agents token revoke <PEER>` | Hapus token sebuah peer |
| `clite-rust agents peers` | Agen di `agents.peers` |
| `clite-rust agents ping [PEER]` | Ambil kartu agen satu peer (atau semua) untuk melihat apakah ia menjawab |
| `clite-rust agents card` | Cetak kartu agen C-lite sendiri |
| `clite-rust agents discover` | Node tailnet yang punya tag agen (`agents.tailscale.tag`) |
| `clite-rust agents doctor` | Periksa pengaturan, listener, dan token; `--reach` juga hubungi setiap peer |

</details>

<details>
<summary><b>Eval dan evolve</b></summary>

| Perintah | Fungsi |
| --- | --- |
| `clite-rust eval list` | Daftar suite eval |
| `clite-rust eval run [SUITE]` | Jalankan suite (bawaan `core`) dan simpan hasilnya. `--case <ID>` dan `--domain <DOMAIN>` (berulang); `--repeat <N>` |
| `clite-rust eval history` | Run yang tersimpan; `--limit <N>` |
| `clite-rust eval compare <BEFORE> [AFTER]` | Bandingkan dua run per domain (`AFTER` bawaan `latest`) |
| `clite-rust eval retrieval` | Benchmark pencarian memori (offline); `--dataset <YAML>` |
| `clite-rust eval memory` | Apakah memori tetap benar setelah berbulan-bulan perubahan (offline); `--dataset <YAML>` |
| `clite-rust evolve run [SUITE]` | Ukur baseline dan usulkan varian baru. `--generations <N>`; `--repeat <N>` |
| `clite-rust evolve list` | Arsip varian |
| `clite-rust evolve show <VARIANT_ID>` | Satu varian lengkap dengan gerbang promosinya |
| `clite-rust evolve promote <VARIANT_ID>` | Terapkan varian ke setup Anda (bergerbang) |
| `clite-rust evolve rollback <VARIANT_ID>` | Batalkan promosi |
| `clite-rust evolve code [SUITE]` | Agent menambal kodenya sendiri di worktree (opt-in `evolve.code_enabled`). `--baseline <RUN>`; `--repeat <N>` |
| `clite-rust evolve export <VARIANT_ID>` | Commit tambalan yang lolos gerbang ke branch lokal untuk ditinjau |

</details>

### Slash command

Diketik di TUI, prompt biasa (`chat --classic`), dashboard, dan gateway chat. `/help` menampilkan
daftarnya, Tab melengkapi. Kolom "Saat sibuk" menandai perintah yang boleh jalan ketika agent
sedang mengerjakan giliran; yang lain menunggu giliran selesai atau `/stop`. Prompt dari MCP
server yang tersambung juga bisa dipanggil sebagai `/<nama-prompt>`.

**Sesi**

| Perintah | Alias | Argumen | Fungsi | Saat sibuk |
| --- | --- | --- | --- | --- |
| `/new` | `/reset` | | Mulai sesi baru | |
| `/image` | `/attach` | `<path>` | Lampirkan gambar atau PDF ke pesan berikutnya | |
| `/retry` | | | Hapus pertukaran terakhir dan kirim ulang pesan terakhir | |
| `/undo` | | | Hapus pertukaran terakhir | |
| `/history` | | `[count]` | Tampilkan percakapan sejauh ini | |
| `/title` | | `[title]` | Lihat atau ganti judul sesi | |
| `/sessions` | | `[count]` | Daftar sesi terbaru | |
| `/resume` | | `<id \| title>` | Pindah ke sesi sebelumnya | |
| `/branch` | | `[title]` | Salin percakapan ini ke sesi baru | |
| `/queue` | | `<text>` | Antrekan pesan untuk dijalankan setelah giliran yang berjalan | ya |
| `/export` | | `[path]` | Simpan transkrip sebagai Markdown atau JSON | |
| `/pin` | | | Tandai sesi agar tidak pernah dipangkas | |
| `/archive` | | | Sembunyikan sesi dari daftar sesi | |
| `/compress` | | `[focus]` | Ringkas giliran lama untuk membebaskan konteks | |
| `/rollback` | | `[turns]` | Batalkan perubahan file oleh agent di giliran terakhir | |
| `/checkpoints` | | | Daftar checkpoint file sesi ini | |
| `/stop` | | | Hentikan giliran yang berjalan | ya |
| `/steer` | | `<text>` | Arahkan giliran yang berjalan tanpa menghentikannya | ya |
| `/goal` | `/goals` | `[target \| stop]` | Terus bekerja sampai target tercapai | ya |
| `/quit` | `/exit`, `/q` | | Keluar | ya |
| `/clear` | | | Bersihkan layar | ya |

**Konfigurasi**

| Perintah | Alias | Argumen | Fungsi | Saat sibuk |
| --- | --- | --- | --- | --- |
| `/model` | | `[provider:model] [--global]` | Lihat atau ganti model; `--global` menyimpannya sebagai default | |
| `/provider` | | | Daftar provider dan status konfigurasinya | |
| `/reasoning` | | `[none\|minimal\|low\|medium\|high\|xhigh\|max]` | Lihat atau atur tingkat reasoning | |
| `/yolo` | | | Bypass butuh flag saat start; lihat `/mode` | |
| `/mode` | `/permissions` | `[normal\|accept-edits\|plan\|auto]` | Lihat atau ganti mode izin (Shift+Tab menggilir) | ya |
| `/config` | | `[key]` | Tampilkan satu pengaturan atau lokasi file config | |
| `/profile` | | | Profil aktif dan daftar profil lain | |
| `/reload` | | | Muat ulang config dan plugin | |
| `/verbose` | `/tool_progress` | `[off\|new\|all\|verbose\|message]` | Atur seberapa banyak progres tool ditampilkan | |

**Tool dan skill**

| Perintah | Alias | Argumen | Fungsi | Saat sibuk |
| --- | --- | --- | --- | --- |
| `/skills` | | `[filter]` | Daftar skill | |
| `/memory` | | | Isi memori persisten | |
| `/hosts` | | | Mesin yang bisa dijangkau terminal lewat SSH | |
| `/plugins` | | | Daftar plugin dan statusnya | |
| `/hooks` | | | Daftar shell hook dan yang menunggu persetujuan | |
| `/mcp` | | `[name]` | Status MCP server | |

**Info**

| Perintah | Alias | Argumen | Fungsi | Saat sibuk |
| --- | --- | --- | --- | --- |
| `/help` | `/?` | | Daftar perintah | ya |
| `/status` | | | Model, sesi, dan pemakaian konteks | ya |
| `/context` | | | Rincian jendela konteks: tingkatan prompt, tool, riwayat | |
| `/usage` | | | Pemakaian token sesi ini | ya |
| `/insights` | | `[days]` | Analitik pemakaian, token dan biaya | |
| `/tasks` | | | Daftar todo sesi ini | ya |
| `/copy` | | | Salin jawaban terakhir ke clipboard | |
| `/debug` | | | Detail internal prompt dan konteks | |

### Perintah khusus gateway chat

Di Telegram, Discord, Slack dan WhatsApp, slash command di atas berlaku kecuali `/quit`, `/clear`
dan `/image` (kirim file langsung sebagai lampiran). `/model` dan `/reasoning` tanpa argumen
menampilkan tombol pilihan, dan `/new` saat agent sibuk menghentikan giliran lalu memulai sesi
baru. Gateway menambahkan:

| Perintah | Fungsi |
| --- | --- |
| `/approve [session\|always]` | Setujui perintah yang menunggu: sekali (bawaan), untuk sesi ini, atau selalu. Jawaban `yes`, `y`, `ok`, `once` juga diterima |
| `/deny` | Tolak perintah yang menunggu (juga `no`, `n`) |
| `/sethome` | Jadikan chat ini kanal home platformnya |
| `/restart` | Mulai ulang gateway |
| `/diam [durasi]` | C-lite berhenti memulai obrolan sampai `/bicara`, atau selama durasi (`30m`, `3h`, `2d`). Alias `/quiet` |
| `/bicara` | C-lite boleh memulai obrolan lagi. Alias `/talk` |

### Pintasan keyboard TUI

| Tombol | Fungsi |
| --- | --- |
| Enter | Kirim (masuk antrean bila giliran sedang berjalan) |
| Shift+Enter, Alt+Enter, Ctrl+J | Baris baru (atau akhiri baris dengan `\`) |
| Ctrl+Enter | Kirim, juga dari menu perintah |
| ↑ / ↓ | Pesan sebelumnya / berikutnya |
| Tab | Lengkapi `/perintah` |
| Shift+Tab | Mode izin berikutnya: normal, accept edits, plan, auto |
| Esc | Hentikan giliran, tutup menu |
| Ctrl+C | Bersihkan draf, hentikan giliran; dua kali untuk keluar |
| Ctrl+D | Keluar (pada draf kosong) |
| Ctrl+T | Tampilkan atau sembunyikan reasoning |
| Ctrl+G | Tampilkan atau sembunyikan pane subagent |
| Ctrl+Y | Salin jawaban terakhir |
| Seret mouse | Pilih dan salin teks (Shift+seret: seleksi bawaan terminal) |
| Ctrl+X, Ctrl+Q | Buang pesan antrean berikutnya, kosongkan antrean |
| PgUp, PgDn, Shift+↑↓, roda mouse | Gulir transkrip |
| Ctrl+Home, Ctrl+End | Awal / akhir transkrip |
| Ctrl+L | Gambar ulang layar |
| Ctrl+A, E, W, U, K | Edit baris seperti di shell |
| `?` | Bantuan pintasan (pada draf kosong) |

## Struktur repositori

```text
.
├── crates/                 Workspace Cargo, 17 crate (lihat tabel di bawah)
├── apps/
│   ├── web/                Dashboard web (React + Vite); hasil build tertanam di clite-server
│   ├── shared/             Klien protokol JSON-RPC untuk dashboard
│   └── android/            Aplikasi Android (Java, Gradle)
├── docs/
│   ├── README.md           Indeks dokumentasi
│   ├── panduan/            Panduan langkah demi langkah
│   ├── referensi/          Referensi konfigurasi dan CLI (cli.md dibuat otomatis)
│   ├── rancangan/          Arsitektur dan dokumen rancangan
│   └── img/                Gambar untuk dokumentasi
├── scripts/                Skrip rilis, uji layar, dan pembuat referensi CLI
├── .github/                CI, rilis, template issue dan pull request, CODEOWNERS
├── CHANGELOG.md  CONTRIBUTING.md  SECURITY.md  ROADMAP.md  LICENSE
└── Cargo.toml  Cargo.lock  rustfmt.toml  .editorconfig
```

| Crate | Isi |
| --- | --- |
| `clite-cli` | Binary `clite-rust`: argumen, subperintah, logging |
| `clite-core` | Tipe pesan, trait Provider/Tool, konfigurasi, path home, mode izin, hook |
| `clite-providers` | Provider model: Chat Completions kompatibel OpenAI, Anthropic Messages, mock offline |
| `clite-tools` | Tool bawaan dan gerbang persetujuan |
| `clite-agent` | Loop agent, retry dan fallback, kompresi konteks, subagent, prompt sistem, runtime sesi, slash command |
| `clite-state` | Penyimpanan sesi (SQLite + FTS5), `MEMORY.md`/`USER.md`, jurnal sesi |
| `clite-memory` | Memori jangka panjang: vault, episode, pelajaran, open loop, graf relasi, recall hibrida, konsolidasi |
| `clite-ext` | MCP client, plugin, shell hook, skills hub dan skill bawaan |
| `clite-tui` | TUI (ratatui) |
| `clite-rpc` | Protokol JSON-RPC untuk semua front-end (stdio dan WebSocket), ACP untuk editor |
| `clite-server` | Server HTTP dan WebSocket: dashboard tertanam, token akses, API kompatibel OpenAI opsional, webhook |
| `clite-gateway` | Gateway chat: Telegram, Discord, Slack, WhatsApp |
| `clite-cron` | Tugas terjadwal, goal, loop tugas otonom, inisiatif dan model kebiasaan user |
| `clite-mcp-server` | clite-rust sebagai MCP server (stdio, dan Streamable HTTP dengan autentikasi) |
| `clite-a2a` | Konektor antar-agen: klien dan server A2A |
| `clite-computer` | Tangkapan layar, input mouse/keyboard, dan perekam contoh untuk tool `computer` |
| `clite-desktop` | Aplikasi desktop: jendela native yang menjalankan `clite-rust serve` |

## Pengembangan

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release                 # LTO penuh
scripts/gen-cli-reference.sh          # tulis ulang docs/referensi/cli.md setelah mengubah perintah
```

Setelah menambah atau mengubah perintah CLI atau slash command, jalankan
`scripts/gen-cli-reference.sh` dan tambahkan barisnya di [Referensi perintah](#referensi-perintah).
Tes `cli_reference` gagal sampai keduanya sesuai.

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

Di Windows, tool `terminal` memakai Git Bash bila ada, dan `cmd.exe` bila tidak. Perintah yang
habis waktu atau diinterupsi dihentikan beserta seluruh proses turunannya (`taskkill /T /F`),
tanpa tahap SIGTERM. Backend Docker dan `gateway install`/`start`/`stop` tidak tersedia di
Windows (pakai backend local/ssh dan `gateway run`), dan koneksi ssh tidak dibagi
(ControlMaster). Cek kompilasinya dari Linux: `cargo check --workspace --all-targets --target
x86_64-pc-windows-gnu` (butuh MinGW-w64).

Panduan untuk kontributor: [CONTRIBUTING.md](CONTRIBUTING.md).

## Rilis

```bash
scripts/package.sh                    # arsip rilis untuk target host, ke dist/
```

Arsip Linux, Windows dan macOS (Intel dan Apple Silicon) dibangun oleh workflow
[Release](.github/workflows/release.yml): jalankan manual dari tab Actions, atau push tag `v*`.
Arsip dan `SHA256SUMS` hanya disimpan sebagai artifact workflow; tidak ada yang dipublikasikan
atau ditandatangani. Perubahan per versi dicatat di [CHANGELOG.md](CHANGELOG.md).

## Dokumentasi

Indeks lengkap: [docs/README.md](docs/README.md).

- [Referensi CLI](docs/referensi/cli.md): setiap perintah, argumen dan opsi (dibuat otomatis)
- [Konfigurasi](docs/referensi/konfigurasi.md): kunci `config.yaml`
- [Arsitektur](docs/rancangan/arsitektur.md): peta crate dan alur satu giliran
- [Konektor ARTEX](docs/panduan/konektor-artex.md): contoh menyambungkan MCP server
- [Konektor antar-agen](docs/panduan/konektor-antar-agen.md): C-lite bicara dengan Hermes dan agen lain lewat A2A
- [Rancangan konektor antar-agen](docs/rancangan/konektor-antar-agen.md): alasan dan keputusan di baliknya
- [Aplikasi Android](apps/android/README.md)
- [Roadmap](ROADMAP.md): pekerjaan yang masih terbuka

## Kontribusi, keamanan, lisensi

- Kontribusi: [CONTRIBUTING.md](CONTRIBUTING.md)
- Melaporkan celah keamanan: [SECURITY.md](SECURITY.md)
- Lisensi: MIT, lihat [LICENSE](LICENSE)
