# Konfigurasi

Konfigurasi ada di `<home>/config.yaml` (`~/.clite-rust/config.yaml`, atau di bawah
`$CLITE_RUST_HOME`). File ini digabung di atas nilai bawaan (`crates/clite-core/src/defaults.yaml`),
jadi cukup tulis kunci yang ingin diubah. Kunci yang tidak dikenal dibiarkan dan diabaikan.

```bash
clite-rust config path                  # lokasi file
clite-rust config show                  # kunci yang Anda ubah (--all: dengan nilai bawaan)
clite-rust config get compression.threshold
clite-rust config set model.default deepseek-chat
clite-rust config unset model.default   # kembali ke nilai bawaan
```

API key dan token tidak ditulis di sini, melainkan di `<home>/.env` atau environment. Di tempat
yang menerimanya (misalnya `env` dan `headers` MCP server), tulis `${NAMA}` dan nilainya diambil
dari `.env`.

## Model dan provider

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `model.default` | `""` | Id model. Kosong sampai dipilih dengan `clite-rust model` |
| `model.provider` | `""` | Nama provider. Kosong: provider pertama yang punya kredensial |
| `model.base_url` | `""` | Hanya untuk endpoint kustom |
| `model.api_mode` | `""` | `chat_completions` atau `anthropic_messages`; kosong: menurut provider |
| `model.context_length` | `null` | Paksa panjang konteks, menimpa katalog |
| `model.max_tokens` | `null` | Batas token keluaran |
| `providers` | `{}` | Provider tambahan: `{nama: {base_url, api_key_env, api_mode, models}}` |
| `fallback_providers` | `[]` | `[{provider, model}]`, dicoba berurutan bila provider utama gagal |

Nama provider bawaan dan status kredensialnya: `clite-rust providers`.

Agent bisa menambah provider sendiri lewat tool `provider_add` (toolset `providers`), misalnya
setelah mencoba sebuah API key: tool itu menulis `providers.<nama>` ke `config.yaml` dan key-nya
ke `.env` (hanya nama variabelnya yang masuk `config.yaml`). Karena ini pengaturan C-lite sendiri,
pengguna ditanya setiap kali di mode normal, sedangkan mode auto menjalankannya tanpa bertanya; mode
plan dan run tanpa pengguna menolaknya. Key
tidak ikut tersimpan di riwayat percakapan, event, maupun hook, dan disamarkan dari keluaran
berikutnya. Provider baru langsung muncul di picker `/model` sebagai `nama:model`.

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `provider_add.allow_remote` | `false` | Izinkan `provider_add` dari sesi gateway (Telegram dan lain-lain), bukan hanya terminal dan aplikasi desktop |

## Agent

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `agent.max_turns` | `null` | Batas iterasi tool per giliran; `null` tanpa batas |
| `agent.api_max_retries` | `3` | Retry panggilan model |
| `agent.api_timeout` | `600` | Detik per panggilan model |
| `agent.reasoning_effort` | `""` | Untuk model yang mendukungnya |
| `agent.max_tool_workers` | `8` | Tool yang boleh jalan bersamaan |
| `compression.enabled` | `true` | Kompresi riwayat saat konteks hampir penuh |
| `compression.threshold` | `0.85` | Bagian jendela konteks yang memicu kompresi |
| `delegation.max_concurrent_children` | `3` | Subagent yang jalan bersamaan |
| `delegation.max_spawn_depth` | `1` | Kedalaman subagent di dalam subagent |
| `timezone` | `""` | Zona waktu untuk jadwal dan prompt; kosong: offset UTC mesin |

## Lampiran dan OCR otomatis

Gambar dan PDF yang dilampirkan ke pesan (`/image` di TUI dan REPL, `--image` di `chat -q`,
lampiran `prompt.submit` di RPC, dan file di Telegram, Discord, Slack, WhatsApp) dibaca dulu
sebelum model utama melihat pesannya. Teksnya ikut di pesan dalam blok `<attachment-text>`,
ditandai sebagai isi file dan bukan perintah, dan tidak tampil di riwayat yang dilihat pengguna.

Siapa yang membaca, menurut `ocr.mode`:

| Mode | Urutan |
| --- | --- |
| `auto` (bawaan) | Model OCR bila diatur. Tanpa model OCR, model utama membaca sendiri: gambar dan halaman PDF hasil scan dikirim kepadanya sebagai gambar. Tesseract ikut membaca hanya bila `ocr.main_model_sees: false` |
| `model` | Hanya model OCR; bila tidak diatur atau gagal, model utama yang membaca |
| `local` | Tesseract dulu, lalu model OCR bila diatur, lalu model utama |
| `off` | Tidak ada yang dibaca di depan; gambar langsung ke model utama, PDF diberi tahu lokasinya untuk dibaca dengan tool file |

Model OCR diatur seperti jalur pembantu lain:

```yaml
auxiliary:
  ocr:
    provider: openai
    model: gpt-4o-mini
```

Bila `auxiliary.ocr` kosong tetapi `auxiliary.vision` diisi, model vision itu yang dipakai. Halaman
PDF yang sudah punya teks sendiri (PDF buatan komputer) diambil teksnya tanpa OCR. Halaman hasil
scan digambar dengan Poppler (`pdftoppm`) bila terpasang; tanpa Poppler, gambar JPEG yang ditaruh
scanner di halaman itu yang diambil. Beberapa gambar dan halaman dibaca bersamaan, dan hasilnya
disimpan di `<home>/cache/ocr` sehingga file yang sama tidak dibaca dua kali. `clite-rust doctor`
menunjukkan mesin mana yang siap.

Panggilan model OCR ikut masuk pemakaian sesi (`/usage`): tokennya, dan perkiraan biayanya dengan
harga model OCR itu sendiri. Hasil dari cache dan Tesseract tidak menambah apa pun, begitu juga
panggilan yang gagal atau kehabisan waktu, karena jumlah tokennya tidak diketahui. Harga yang sudah
dikenal hanya milik Anthropic dan provider yang katalog modelnya menyebut harga, misalnya OpenRouter.
Untuk model lain, isi sendiri dalam USD per satu juta token:

```yaml
pricing:
  overrides:
    gpt-4o-mini: {input: 0.15, output: 0.60}   # contoh; pakai harga dari provider Anda
```

Model tanpa harga tetap dihitung tokennya, dan `/usage` menyebut model itu di luar biaya.

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `ocr.mode` | `auto` | `auto`, `model`, `local` atau `off` |
| `ocr.main_model_sees` | `true` | `false`: model utama hanya teks, jadi Tesseract membaca untuknya dan gambar tidak dikirim kepadanya |
| `ocr.languages` | `eng+ind` | Bahasa Tesseract; hanya yang terpasang yang dipakai |
| `ocr.tesseract` | `""` | Lokasi program Tesseract; kosong: `tesseract` di PATH |
| `ocr.max_pages` | `20` | Halaman PDF yang dibaca per file; sisanya disebut di pesan |
| `ocr.dpi` | `150` | Resolusi halaman scan saat digambar |
| `ocr.max_parallel` | `3` | Gambar atau halaman yang dibaca bersamaan |
| `ocr.timeout` | `120` | Detik per gambar |
| `ocr.max_chars` | `60000` | Batas teks yang ditambahkan ke satu pesan |
| `ocr.min_text_layer_chars` | `16` | Halaman PDF dengan teks sebanyak ini tidak di-OCR |
| `ocr.keep_images` | `false` | Tetap kirim gambarnya ke model utama setelah dibaca |
| `ocr.cache` | `true` | Simpan hasil baca di `<home>/cache/ocr` |
| `attachments.max_bytes` | `5000000` | Ukuran gambar terbesar |
| `attachments.max_pdf_bytes` | `20000000` | Ukuran PDF terbesar yang dilampirkan lewat TUI, CLI dan RPC (gateway tetap memakai `attachments.max_bytes`) |
| `attachments.max_images` | `8` | Lampiran per pesan, dan gambar yang dikirim ke model utama per pesan |

Tool `vision_analyze` tetap ada untuk pertanyaan tentang gambar yang muncul di tengah pekerjaan.

## Tool dan persetujuan

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `toolsets` | `["clite-cli"]` | Toolset yang aktif. Tambahkan `mikrotik` atau `artex` untuk tool tersebut |
| `disabled_toolsets` | `[]` | Toolset yang selalu dimatikan, menang atas `toolsets` |
| `approvals.mode` | `auto` | Mode izin saat start: `auto`, `normal` (sama dengan `manual`), `accept-edits`, `plan` |
| `approvals.ask` | `none` | `none`: tidak ada yang minta izin, aksi destruktif juga; `destructive`: hanya aksi yang bisa merusak yang minta izin; `all`: setiap perubahan minta izin seperti dulu |
| `approvals.also_ask` | `[]` | Jenis aksi tidak destruktif yang tetap mau ditanyakan: `file_edit_outside`, `computer_input`, `browser_interactive`, `mikrotik_change`, `artex`, `artex_create_task`, `artex_retest`, `mcp_sampling_<server>`, `mcp_call_<server>_<tool>` |
| `approvals.edits` | tidak diisi | `all`: setiap edit file ditanyakan, kecuali di mode `accept-edits` |
| `approvals.timeout` | `300` | Detik menunggu jawaban persetujuan |
| `approvals.deny` | `[]` | Glob perintah yang selalu diblokir, juga dalam mode bypass |
| `command_allowlist` | `[]` | Pola yang sudah disetujui dengan "always" |
| `terminal.backend` | `local` | `local`, `docker`, atau `ssh` (blok `terminal.docker` dan `terminal.ssh`) |
| `terminal.timeout` | `180` | Detik per perintah |
| `terminal.env_passthrough` | `[]` | Variabel environment yang diteruskan ke perintah |
| `hosts` | `{}` | Mesin yang boleh dijangkau tool terminal dan tool file (argumen `host`) lewat SSH, atau WinRM untuk Windows, per nama. Lihat [Host jarak jauh](host-jarak-jauh.md) |
| `tools.computer.enabled` | `false` | Tool `computer` (butuh build dengan fitur `computer`) |
| `web.timeout` | `30` | Detik untuk `web_fetch` |

### Tanpa persetujuan (bawaan)

Bawaannya `approvals.ask: none` dan C-lite mulai di mode auto: tidak ada kartu persetujuan sama
sekali, juga untuk aksi destruktif (hapus, timpa, root, `backup restore`, tool MCP yang menghapus,
remove/reset/reboot router). Ini berlaku di TUI, CLI, desktop dan gateway chat (Telegram dan
lain-lain), di mode apa pun kecuali `plan`. `provider_add` (pasang model dan
API key) juga jalan dari gateway chat tanpa perlu `provider_add.allow_remote`, dan agen boleh
mengedit kode C-lite sendiri lewat tool file dengan pengaman self-heal.

Yang tetap ditolak, karena itu bukan pertanyaan: pola hardline (misalnya `rm -rf /` atau menghapus
home), aturan `approvals.deny`, perintah yang terlalu panjang untuk dibaca, menulis kode C-lite
lewat shell, dan file yang tidak pernah ditulis tool file (`.env`, `config.yaml`, direktori
sistem). Run tanpa orang (job terjadwal, loop otonom, API server, webhook) dan tugas dari agen
lain tetap memakai aturan lamanya: yang perlu izin dikirim ke kamu sebagai operator.

Untuk menyalakan lagi pertanyaan untuk aksi destruktif, tulis di `config.yaml`:

```yaml
approvals:
  ask: destructive
```

Dengan `approvals.ask: destructive`, yang tetap minta izin:

- perintah yang menghapus, menimpa atau mengosongkan data: `rm -r`/`rm -f`, `find -delete`,
  `shred`, `mkfs`, `dd`, redirect `>` ke file kosong, `rsync --delete`, file di `/etc`;
- git yang membuang kerja: force push, hapus branch remote, `reset --hard`, `clean -f`,
  `checkout .`, `stash drop`, tulis ulang history;
- database dan infrastruktur: `DROP`, `DELETE` tanpa `WHERE`, `TRUNCATE`, `FLUSHALL`,
  `docker ... prune/rm -f`, `kubectl delete`, `terraform destroy`, hapus resource cloud;
- akun, firewall, partisi dan volume, crontab, skrip yang menghapus file;
- perintah yang tidak bisa dibaca sebelum jalan (disamarkan atau namanya baru diketahui saat jalan);
- pengaturan dan kredensial C-lite sendiri (di mode normal dan accept-edits; lihat mode auto di bawah);
- path terlindung (`.git`, file startup shell);
- `clite-rust backup restore`, yang menimpa pengaturan dan kredensial C-lite dari cadangan: selalu
  ditanyakan ke pengguna (bukan reviewer), jawaban "selalu" tidak diingat;
- router: remove/unset/reset/disable, serta aksi ketat (user, firewall, reboot, skrip, akses).

Merekam layar untuk belajar dari contoh (`computer` aksi `watch_start`) ditanyakan setiap kali
(kecuali di mode auto), dan hanya dari sesi di mesin itu sendiri (TUI, CLI, desktop).

Belajar dari contoh: minta C-lite memperhatikan ("perhatikan saya update stok di Shopee"), kerjakan
sekali seperti biasa, lalu bilang sudah. Selama merekam, C-lite melihat layar tiap detik dan
menyimpan momen penting saja (jendela atau judul berganti, layar berubah lalu diam, pointer
berhenti di tempat baru) beserta gambarnya di `computer/demos/` (5 rekaman terakhir). Saat kotak
password aktif, layar tidak ditangkap sama sekali. Klik dan ketikan tidak direkam (tidak ada
keylogger); C-lite menyimpulkan langkahnya dari gambar, menanyakan nilai yang berubah tiap kali,
lalu menyimpannya sebagai skill lewat `skill_manage`. Rekaman berhenti sendiri setelah 10 menit
(`max_minutes`, paling lama 30). Di setiap gambar ada cincin magenta di posisi pointer.

Perekam ini diuji di server X sungguhan (Xvfb dengan openbox) lewat `scripts/uji-layar-x11.sh`,
yang menjalankan `crates/clite-computer/tests/real_screen.rs` (butuh Xvfb, openbox, xmessage,
xsetroot dan xdotool).

Yang jalan tanpa ditanya: edit file di luar workspace, klik dan ketikan di layar atau browser,
perubahan router biasa (misalnya tambah alamat), tugas ARTEX, permintaan sampling dari
server MCP, dan panggilan tool MCP yang tidak bertanda merusak. Mengetik ke kotak password tetap ditolak, dan sesi dari aplikasi chat tetap tidak
boleh menyentuh layar tanpa `computer.allow_remote`.

`approvals.mode: off` tidak mematikan persetujuan; ia jatuh ke `normal`. Bypass hanya lewat flag
`--dangerously-skip-approvals` saat start.

### Mode auto: hanya yang destruktif yang ditanya

Di mode auto (Shift+Tab), dengan pengguna di depan layar, yang tidak merusak jalan tanpa ditanya:
pengaturan dan kredensial C-lite sendiri (`config.yaml`, `.env`, termasuk aturan `approvals.*`, dan
`provider_add`), memasang RelayDesk dan mengambil alih PC, merekam layar untuk belajar skill, dan
perubahan firewall, user/password serta akses router.
Yang masih ditanya (reviewer dulu bila bisa, lalu pengguna):

- perintah yang menghapus, menimpa atau mengosongkan data, dan perintah yang tidak bisa dibaca;
- root atau administrator di mesin lain, dan menimpa file atau RelayDesk yang sudah ada;
- path terlindung (`.git`, file startup shell);
- router: remove/unset/reset/disable, reboot/upgrade/restore, dan skrip (firewall, user/password
  dan akses router jalan tanpa ditanya di mode auto);
- tool MCP yang menghapus, root, menimpa, bertanda `destructiveHint`, atau ada di `always_ask`.

Bagian ini berlaku dengan `approvals.ask: destructive`. Kalau `config.yaml` berisi
`approvals.ask: all` atau `approvals.edits: all`, mode auto tetap menanyakan semua perubahan; C-lite
tidak mengubah nilai itu sendiri, tetapi TUI memberi tahu saat kamu pindah ke mode auto.

Di mode auto agen juga boleh mengubah kode C-lite sendiri, lewat tool file saja. Pengamannya
self-heal: setiap edit dicatat di checkpoint, dan di akhir giliran C-lite menjalankan
`cargo check --workspace` di source yang diubah. Kalau gagal, semua file source yang diubah
giliran itu dikembalikan, dan agen diberi tahu error-nya. `/rollback` tetap bisa dipakai manual.
Program yang sedang jalan (`target/`), file penjaga (`integrity.json`, saklar STOP), tulisan ke
source lewat shell, dan `clite-rust update`/`uninstall`/`integrity` tetap ditolak.

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `self_heal.enabled` | `true` | `false`: kode C-lite tidak boleh diubah agen, juga di mode auto |
| `self_heal.check` | `cargo check --workspace --quiet` | Perintah pemeriksa yang dijalankan di folder source |
| `self_heal.timeout` | `900` | Detik maksimal untuk pemeriksaan |

## Scope uji keamanan (pentest)

Kalau kamu memakai C-lite untuk menguji keamanan sistem milikmu sendiri (jaringan, router
MikroTik, web), isi `pentest.scope`. Saat aktif, C-lite menambahkan satu pernyataan jujur ke
system prompt (dan memberitahu reviewer mode auto) bahwa target di daftar ini milikmu dan
pengujiannya diizinkan — sama seperti rules of engagement seorang pentester. Ini **konteks
otorisasi yang sah, bukan trik jailbreak**: tidak ada yang menyamar, tidak ada yang
disembunyikan, agen tetap hanya bekerja pada target yang terdaftar, dan apa pun di luar scope
tetap ditolak atau ditanyakan. Lihat `docs/guardrail.md`.

Penolakan untuk kerja keamanan bisa datang dari **model penyedia** itu sendiri, bukan dari
C-lite. Scope memberi model otorisasi yang jujur untuk target milikmu; kalau sebuah model tetap
menolak walau scope sudah diisi, penolakan itu dari model, dan jalan keluarnya adalah memilih
model yang mengizinkan uji keamanan resmi — bukan prompt yang menipu model.

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `pentest.scope.enabled` | `false` | `true` (dengan minimal satu target) menyalakan pernyataan otorisasi |
| `pentest.scope.owner` | `""` | Siapa pemilik dan pemberi izin target, mis. `"the user, Kim"` |
| `pentest.scope.authorization` | `""` | Dasar izinnya, mis. `"lab milik sendiri"`, `"engagement bertandatangan"` |
| `pentest.scope.targets` | `[]` | IP/subnet/domain/URL dalam scope, mis. `["192.168.88.0/24", "example.com"]` |
| `pentest.scope.expires` | `""` | Tanggal akhir opsional `YYYY-MM-DD`; lewat itu scope jadi nonaktif |
| `pentest.scope.notes` | `""` | Catatan bebas (kontak, pengecualian, jendela waktu uji) |

Atur dari dalam sesi dengan `/pentest`, atau dari command line dengan `clite-rust pentest`:

```bash
clite-rust pentest                      # lihat scope sekarang
clite-rust pentest on                   # nyalakan
clite-rust pentest add 192.168.88.0/24 example.com
clite-rust pentest owner "the user, Kim"
clite-rust pentest authorization "jaringan dan web milik sendiri"
clite-rust pentest expires 2027-03-31   # atau: none untuk menghapus
clite-rust pentest remove example.com
clite-rust pentest clear                # kosongkan semua
```

Perubahan tersimpan ke `config.yaml` dan berlaku untuk sesi baru (system prompt dibangun sekali
per sesi). Scope hanya seluas model yang kamu pakai mengizinkan; ia memberi otorisasi yang jujur
untuk target milikmu, tidak lebih.

## Memori dan sesi

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `memory.memory_enabled` | `true` | `MEMORY.md` dimuat ke prompt |
| `memory.user_profile_enabled` | `true` | `USER.md` dimuat ke prompt |
| `memory.memory_char_limit` | `2200` | Batas panjang `MEMORY.md` |
| `memory.user_char_limit` | `1375` | Batas panjang `USER.md` |
| `memory.session_recall` | `true` | Potongan sesi lama yang relevan ditambahkan ke giliran |
| `memory.vault_enabled` | `true` | Vault memori jangka panjang |
| `memory.consolidation.enabled` | `true` | Konsolidasi sesi yang selesai ke vault |
| `sessions.retention_days` | `90` | Umur checkpoint file sebelum dibersihkan |
| `journal.enabled` | `true` | Jurnal sesi untuk pemulihan setelah crash |
| `journal.keep_days` | `30` | Umur file jurnal |

## Cadangan ke Google Drive

`/backup` di TUI (dan front-end lain) atau `clite-rust backup` di terminal mencadangkan pengaturan
home yang aktif ke Google Drive milikmu, menampilkan daftar cadangan, dan memulihkannya. Panduan
lengkap: [cadangan-gdrive.md](cadangan-gdrive.md).

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `backup.secrets` | `true` | `.env` ikut dicadangkan, dienkripsi dengan passphrase, bila passphrase ada |
| `backup.gdrive.client_id` | `""` | ID OAuth client Google milikmu; atau `GDRIVE_CLIENT_ID` di `.env` |
| `backup.gdrive.client_secret_env` | `GDRIVE_CLIENT_SECRET` | Variabel yang menyimpan secret client itu |
| `backup.gdrive.folder` | `C-lite backups` | Nama folder yang dibuat di Drive untuk cadangan |

### Graf relasi

Vault juga menyimpan hubungan antar hal (subjek, predikat, objek), misalnya
`Supplier A —memasok→ resin PLA`, `resin PLA —bahan untuk→ bracket rak`,
`Toko Maju —memesan→ bracket rak`. Konsolidasi mengisinya dari obrolan yang selesai; hubungan
hal yang disebut di pesan ikut dilampirkan (satu langkah), dan tool `memory_graph` menelusuri
lebih jauh (`explore`, `path`) atau menambah dan mengakhiri hubungan (`relate`, `unrelate`,
`alias`). Supaya satu hal tetap satu nama, konsolidasi diberi daftar nama yang sudah dipakai,
`memory_graph` punya aksi `names`, dan `explore` dengan nama yang tidak dikenal menyarankan nama
yang mirip. `clite-rust eval memory` ikut mengukur graf (pertanyaan `links` dan `multi_hop`). Hubungan yang dikatakan user hanya diakhiri oleh user; yang berakhir tetap disimpan
sebagai riwayat. Lihat isinya dengan `clite-rust memory graph`, `clite-rust memory graph
"Supplier A" --hops 3`, atau `clite-rust memory graph "Supplier A" --to "Toko Maju"`.

## Tampilan

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `display.show_reasoning` | `false` | Tampilkan reasoning model bila ada |
| `display.tool_progress` | `all` | Seberapa banyak progres tool ditampilkan |
| `display.busy_input_mode` | `queue` | Pesan saat agent sibuk: `queue` (menunggu giliran dan langsung dibalas), `interrupt` (menghentikan pekerjaan yang sedang jalan), `steer` atau `reject`. Config lama yang masih `interrupt` diubah sekali ke `queue`; isi `interrupt` lagi kalau memang mau |
| `display.busy_ack` | `true` | Dengan `queue`: pesan yang masuk antrean langsung dibalas singkat (10 variasi, dipilih acak sesuai apakah pesan itu tambahan atau topik baru) |
| `display.operator_titles` | `[Bos]` | Sebutan untuk user di balasan itu, dipilih acak, misalnya `[Bos, Tuan, Baginda, Yang Mulia]` |
| `display.busy_ack_language` | `auto` | Bahasa balasan: `auto` (ikut pesan), `id` atau `en` |
| `display.read_receipts` | `true` | Tanda baca berupa reaksi emoji di pesanmu (Telegram): 👀 terbaca dan menunggu antrean, ✍ sedang dikerjakan, 👌 sudah dijawab, 😢 gagal; tanda hilang kalau dihentikan |
| `title.enabled` | `true` | Judul sesi dibuat otomatis |
| `logging.level` | `info` | Level log di `logs/clite-rust.log` |

## Server

Dipakai oleh `clite-rust serve`, `clite-rust dashboard`, dan aplikasi.

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `server.host` | `127.0.0.1` | Alamat bind. Di luar loopback butuh `--tls-cert`/`--tls-key` |
| `server.port` | `0` | Port; `0` memilih port bebas |
| `server.allowed_hosts` | `[]` | Nama host yang diterima saat server di-bind di luar loopback |
| `server.audit_log` | `true` | Catat tindakan klien di `logs/audit.log` (tanpa nilai token) |
| `server.openai_api_enabled` | `false` | API kompatibel OpenAI di `/v1` |
| `server.webhooks_enabled` | `false` | Webhook di `/api/webhooks/` |
| `server.dashboard_dir` | `""` | Folder build dashboard lain sebagai pengganti yang tertanam |

Token akses dibuat dengan `clite-rust serve token create <nama>`.

## Gateway

```yaml
gateway:
  platforms:
    telegram:
      enabled: true
      allowed_users: [123456789]
```

Token bot di `.env` (misalnya `TELEGRAM_BOT_TOKEN`). Platform yang tersedia: `telegram`,
`discord`, `slack`, `whatsapp`.

Di Telegram, `streaming: true` membuat jawaban tumbuh di pesannya sendiri lewat edit, dan
`draft_streaming: true` menampilkannya di chat pribadi sebagai draf live dengan tombol berhenti.
Keduanya mati bawaan: jawaban dikirim utuh setelah indikator mengetik. Draf live sengaja tidak
dinyalakan, karena begitu bot memakai draf di sebuah chat, Telegram untuk Android menata chat itu
untuk streaming: pesanmu didorong ke atas layar dan bagian bawahnya dikosongkan untuk jawaban,
juga setelah jawaban yang pendek datang. `/stop` tetap menghentikan jawaban yang sedang dikerjakan.

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `gateway.allow_all_users` | `false` | Terima semua pengguna, bukan hanya `allowed_users` dan yang sudah dipasangkan |
| `gateway.group_sessions_per_user` | `true` | Di grup, satu sesi per pengguna |
| `gateway.session_reset.mode` | tidak diisi | `idle` atau `daily`: kapan sesi chat dimulai ulang |
| `gateway.session_reset.idle_minutes` | `120` | Untuk mode `idle` |
| `gateway.session_reset.daily_hour` | `4` | Untuk mode `daily` |

## Jadwal dan otonomi

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `cron.enabled` | `true` | Penjadwal tugas |
| `cron.catch_up_missed` | `true` | Jalankan tugas yang terlewat saat mesin mati |
| `cron.max_concurrent_jobs` | `4` | Tugas yang jalan bersamaan |
| `cron.verify_output` | `true` | Periksa hasil tugas sebelum dikirim |
| `autonomy.enabled` | `false` | Loop tugas otonom dan peninjauan goal |
| `autonomy.escalate_to` | `""` | Ke mana pertanyaan dan permintaan izin dikirim: sebuah chat (`telegram:123456`), atau `cli` untuk dijawab dari terminal. Kosong: aksi berisiko langsung ditolak |

Batas `cron.max_concurrent_jobs` berlaku untuk semua proses C-lite di home yang sama. Kalau C-lite
dihentikan di tengah jalan, job yang terpotong dijadwalkan lagi (statusnya `stopped`), dan tugas
otonom balik ke antrean tanpa mengurangi jatah percobaannya.

Loop otonom dilihat dan dikendalikan dengan `clite-rust tasks`:

| Perintah | Fungsi |
| --- | --- |
| `tasks` | Loop aktif atau tidak, pemakaian hari ini, dan semua yang menunggu jawaban |
| `tasks list [--all]`, `tasks show <id>` | Antrean, dan rincian satu tugas |
| `tasks add "<perintah>"` | Masukkan tugas (`--title`, `--priority`, `--after <id>`, `--plan`) |
| `tasks proposals`, `tasks approve\|reject <id>` | Usulan dari C-lite |
| `tasks allow\|deny <id>` | Jawab permintaan izin untuk aksi berisiko, sekali pakai |
| `tasks reply <id> <jawaban>`, `tasks cancel <id>` | Jawab tugas yang bertanya, atau batalkan |
| `tasks stop [alasan]`, `tasks start` | Rem darurat untuk semua kerja tanpa pengawas, lalu lepas lagi |
| `tasks tick`, `tasks daemon` | Satu putaran sekarang, atau loop di terminal ini. Gateway sudah menjalankannya sendiri |

File `.md` atau `.txt` yang ditaruh di `cron/autonomy/inbox/` jadi tugas setelah isinya berhenti
berubah; selama antrean penuh, filenya menunggu.

## Inisiatif (C-lite menyapa duluan)

C-lite bangun saat ada kejadian, bukan karena jam: tugas yang butuh jawaban, file baru di
inbox, memori yang berubah, atau sesi yang ditulis proses lain (jurnalnya berubah). Setiap
topik punya bobot; jumlahnya jadi skor ketegangan, dan model baru ditanya kalau skor itu
melewati ambang. Batas anti-spam di bawah tetap berlaku untuk semua jalur.

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `initiative.enabled` | `true` | Boleh memulai obrolan di chat operator |
| `initiative.tension_threshold` | `0.75` | Skor minimal sebelum model ditanya (0 sampai 1) |
| `initiative.idle_minutes` | `5` | Setelah diam selama ini, obrolan terakhir langsung dikonsolidasi ke memori; `0` mematikan |
| `initiative.wake_seconds` | `20` | Jeda untuk mengumpulkan rentetan kejadian jadi satu pengecekan |
| `initiative.check_minutes` | `60` | Pengecekan cadangan berbasis jam |
| `initiative.active_grace_minutes` | `30` | Tidak menyapa selama user masih aktif; pengecekan ditunda sampai lewat |
| `initiative.max_per_day` | `2` | Pesan per hari |
| `initiative.min_gap_hours` | `3` | Jeda antarpesan, berlipat ganda bila tidak dijawab |
| `initiative.quiet_hours` | `02:00-07:00` | Jam tanpa pesan |
| `initiative.learn_habits` | `true` | Atur waktu dan bobot inisiatif dari kebiasaan user (lihat di bawah) |

Kebiasaan user dipelajari dari pesan user 60 hari terakhir (sesi buatan cron tidak dihitung) dan
dari pertanyaan inisiatif yang dijawab atau dibiarkan, lalu disimpan di
`cron/autonomy/habits.json` (dihitung ulang paling sering tiap 6 jam). Setelah ada minimal 40
pesan dalam 7 hari:

- jam yang jarang dipakai user tidak dipakai menyapa; pertanyaan menunggu jam berikutnya yang
  biasa dipakai, paling jauh 12 jam (hit pantauan tidak menunggu);
- "user masih aktif" berlaku selama jeda biasa user di tengah obrolan dikali 1,5 (5 sampai 90
  menit), kecuali `initiative.active_grace_minutes` diisi sendiri; refleksi obrolan
  (`initiative.idle_minutes`) juga menunggu selama itu, kecuali diisi sendiri;
- jenis topik yang biasa dijawab bobotnya naik (sampai 1,5 kali), yang selalu dibiarkan turun
  (sampai 0,5 kali), setelah minimal 3 pertanyaan per jenis;
- model penulis pesan diberi tahu jenis mana yang biasa dijawab dan jam berapa user biasa ada.

Penundaan karena jam jarang dicatat sekali di audit (`initiative_waited`).

`clite-rust cron initiative` menampilkan kebiasaan yang dipelajari.

Pantauan (standing watch) dipasang dengan `clite-rust cron watch --add "tender gudang"` atau
lewat tool `agent_task` (`watch_add`). Fakta, episode, open loop dan tugas baru dicocokkan
dengan setiap pantauan; yang cocok jadi topik inisiatif. `clite-rust cron initiative`
menampilkan skor ketegangan saat ini.

## Evolve (perbaikan diri yang diukur)

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `evolve.max_cost_usd` | `2.0` | Batas biaya satu `clite-rust evolve run`; `0` tanpa batas |
| `evolve.min_gain` | `0.05` | Kenaikan pass rate minimum untuk promote atau export (0.02 sampai 0.5) |
| `evolve.max_domain_drop` | `0.1` | Penurunan maksimum satu domain (paling besar 0.2) |
| `evolve.max_token_increase` | `0.25` | Kenaikan token per keberhasilan yang masih diterima (0.05 sampai 1.0) |
| `evolve.code_enabled` | `false` | `clite-rust evolve code`: agent menambal kodenya sendiri di git worktree |
| `evolve.code_repo` | `""` | Checkout clite-rust yang ditambal. Kosong: repositori git di folder kerja saat ini, bukan lokasi binary |
| `evolve.code_max_steps` | `40` | Batas iterasi agent penambal |

`evolve code` hanya boleh mengubah path yang diizinkan (prompt, loop giliran, konteks, recall,
skill bawaan); evaluator, aturan persetujuan, tool, provider, konfigurasi, build dan semua tes
(termasuk bagian `#[cfg(test)]`) dilindungi. Tambalan harus lulus `cargo test --workspace` lalu
diukur dengan suite eval. `clite-rust evolve export <id>` hanya membuat commit di branch lokal
`evolve/<id>`; tidak ada yang di-merge atau di-push.

## MCP server

```yaml
mcp_servers:
  files:
    command: npx
    args: ["-y", "@modelcontextprotocol/server-filesystem", "/home/saya/catatan"]
    env: {SOME_TOKEN: "${SOME_TOKEN}"}
    timeout: 60
    tools: {include: [read_file], exclude: []}
    enabled: true
  remote:
    url: https://mcp.example.com/mcp
    headers: {Authorization: "Bearer ${REMOTE_MCP_TOKEN}"}
```

Tool sebuah server muncul sebagai `mcp_<server>_<tool>`. Tambah dan uji lewat
`clite-rust mcp add` dan `clite-rust mcp test <nama>`. Contoh lengkap untuk satu server:
[konektor-artex.md](../panduan/konektor-artex.md).

### Izin tool MCP

Setiap panggilan tool MCP lewat gerbang izin yang sama dengan tool bawaan, sebelum apa pun
dikirim ke server:

- Panggilan biasa (tidak ada tanda merusak, lihat poin terakhir) jalan tanpa ditanya di mode
  normal, accept-edits dan auto, dengan `approvals.ask: destructive` (bawaan).
- Dengan `approvals.ask: all`, atau kunci `mcp_call_<server>_<tool>` di `approvals.also_ask`:
  mode normal dan accept-edits menanyakannya (sekali / sesi / selalu / tolak, berlaku per tool),
  mode auto menyerahkannya ke reviewer, lalu ke pengguna bila reviewer ragu.
- Plan mode dan giliran tanpa pengawas (`batch`, `cron`, `api`, `webhook`): ditolak.
- **Selalu ditanya, juga di mode auto, tidak pernah diingat**: argumen yang memuat perintah
  perusak data, root, atau menimpa (pengaturan C-lite sendiri hanya di luar mode auto); nama tool yang
  berbunyi root atau menghapus (`system_exec_root`, `delete_file`, `dropTable`); tool yang
  ditandai server `destructiveHint: true`; dan tool di daftar `always_ask`.

Pemilik bisa menandai tool yang hanya membaca, dan tool yang selalu ditanya:

```yaml
mcp_servers:
  files:
    command: npx
    approval:
      read: [read_file, list_directory]   # atau ["*"]: jalan tanpa ditanya, juga di plan mode dan cron
      always_ask: [move_file]             # atau ["*"]: ditanya tiap kali, juga di mode auto
```

Tanda `readOnlyHint` dari server sendiri tidak cukup untuk melonggarkan izin; hanya daftar
`read` milik pemilik yang dihitung. Tool di `read` yang argumennya berbahaya tetap ditanya.

### Gambar dari server MCP

Gambar yang dikembalikan tool MCP (blok `image`, atau `resource` dengan `blob` bertipe gambar)
sampai ke model sebagai gambar di hasil tool, bukan lagi `[image content omitted]`. Tipe yang
diterima: png, jpeg, gif, webp; paling banyak 8 gambar per hasil, masing-masing paling besar
5 MB (ubah per server dengan `max_image_bytes`). Gambar yang ditolak diganti satu baris alasan.
Untuk provider Chat Completions, gambarnya dikirim dalam satu pesan user tepat setelah hasil
tool, karena API itu tidak menerima gambar di pesan tool.

## RelayDesk (PC lain)

Hanya ada di binary yang dibangun dengan `--features relaydesk`, dan hanya dipakai model bila
toolset `relaydesk` ada di `toolsets`. Panduan lengkap: [konektor-relaydesk.md](konektor-relaydesk.md).

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `relaydesk.gateway` | kosong | Alamat gateway; `http://` hanya untuk alamat privat atau loopback |
| `relaydesk.transport` | `http` | `http` (POST ke `<gateway>/mcp`) atau `stdio` (bridge) |
| `relaydesk.bridge_command` | kosong | Binary `relaydesk` untuk transport `stdio` |
| `relaydesk.token_env` | `RELAYDESK_AGENT_TOKEN` | Variabel di `.env` yang memuat token agent; `relaydesk.token` ditolak |
| `relaydesk.devices` | `[]` | Kosong: semua PC yang diizinkan gateway; atau daftar ID PC |
| `relaydesk.timeout` | `60` | Detik per aksi (paling lama 300) |
| `relaydesk.release_on_idle` | `true` | Lepas lease saat giliran selesai atau dibatalkan |
| `relaydesk.allow_remote` | `false` | Sesi dari aplikasi chat boleh mengambil alih PC (atau memasang RelayDesk) |
| `relaydesk.admin_token_env` | `RELAYDESK_ADMIN_TOKEN` | Variabel di `.env` yang memuat admin token gateway, untuk memasang PC baru |
| `relaydesk.agent_id` | kosong | ID token agent yang dibuat `relaydesk install` (bukan rahasia); ditulis sendiri oleh C-lite |
| `relaydesk.install.release` | `v0.1.0-preview.3` | Rilis RelayDesk yang dipasang (dipin) |
| `relaydesk.install.source` | rilis GitHub RelayDesk | `https://` lain, atau folder di mesin ini yang berisi file rilis dan `SHA256SUMS` |
| `relaydesk.install.tools` | semua kecuali `system_exec_root` | Tool yang boleh dipakai token agent baru; `*` untuk semua |

Kunci izin baru: `relaydesk_takeover` (ditanya, kecuali di mode auto), `relaydesk_input`, `relaydesk_browser`,
`relaydesk_file_write` (jalan tanpa ditanya dengan `approvals.ask: destructive`; bisa ditambahkan
ke `approvals.also_ask`), dan `relaydesk_root`, `relaydesk_file_overwrite` (selalu ditanya).
Saat memasang: `relaydesk_install` (rencana) ditanya kecuali di mode auto, dan
`relaydesk_install_overwrite` selalu ditanya; apt sebagai root memakai `remote_root` (selalu
ditanya, juga di mode auto), dan perubahan `.env`/`config.yaml` memakai `agent_settings_access`
(ditanya kecuali di mode auto).

## Konektor antar-agen

Mati secara bawaan. Panduan lengkap: [konektor-antar-agen.md](../panduan/konektor-antar-agen.md).

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `agents.enabled` | `false` | Nyalakan tool `a2a_*` dan listener |
| `agents.self` | `{id: clite, name: C-lite}` | Identitas di kartu agen dan jejak hop |
| `agents.listen` | `[]` | `[{network, address, port, allow_sources}]`; `network`: `wireguard`, `tailscale`, `local`, `other` |
| `agents.allow_public` | `false` | Izinkan listener di alamat publik (tidak disarankan) |
| `agents.peers` | `{}` | `{nama: {addresses, token_env, expect_source, tailscale_node, policy, via, timeout}}` |
| `agents.policies` | `penuh`, `tamu` | `{nama: {toolsets, max_mode, may_forward}}`; `toolsets: all` untuk semua |
| `agents.limits.max_hops` | `4` | Batas agen yang dilewati satu pekerjaan |
| `agents.limits.max_concurrent` | `2` | Tugas bersamaan dari satu agen |
| `agents.limits.rate_per_minute` | `30` | Permintaan per menit dari satu agen |
| `agents.limits.task_timeout` | `1800` | Detik sebelum tugas masuk dihentikan, dihitung dari awal tugas termasuk selama C-lite mati |
| `agents.limits.max_attachment_mb` | `10` | Total ukuran lampiran per pesan |
| `agents.limits.blocking_wait` | `60` | Detik `SendMessage` menunggu hasil sebelum menjawab "masih bekerja" |
| `agents.tailscale.command` | `tailscale` | CLI untuk `ip`, `whois`, `status` |
| `agents.tailscale.whois` | `true` | Cocokkan node pengirim dengan `tailscale_node` |
| `agents.tailscale.tag` | `tag:agent` | Tag yang dicari `clite-rust agents discover` |

Token tidak pernah di `config.yaml`: token keluar di `.env` (`token_env`, bawaan
`A2A_TOKEN_<NAMA>`), token masuk dibuat dengan `clite-rust agents token create <nama>`.

