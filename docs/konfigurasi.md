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

## Tool dan persetujuan

| Kunci | Bawaan | Isi |
| --- | --- | --- |
| `toolsets` | `["clite-cli"]` | Toolset yang aktif. Tambahkan `mikrotik` atau `artex` untuk tool tersebut |
| `disabled_toolsets` | `[]` | Toolset yang selalu dimatikan, menang atas `toolsets` |
| `approvals.mode` | `manual` | Mode izin saat start: `normal` (sama dengan `manual`), `accept-edits`, `plan`, `auto` |
| `approvals.ask` | `destructive` | `destructive`: hanya aksi yang bisa merusak yang minta izin; `all`: setiap perubahan minta izin seperti dulu |
| `approvals.also_ask` | `[]` | Jenis aksi tidak destruktif yang tetap mau ditanyakan: `file_edit_outside`, `computer_input`, `browser_interactive`, `mikrotik_change`, `artex`, `artex_create_task`, `artex_retest`, `mcp_sampling_<server>` |
| `approvals.edits` | tidak diisi | `all`: setiap edit file ditanyakan, kecuali di mode `accept-edits` |
| `approvals.timeout` | `300` | Detik menunggu jawaban persetujuan |
| `approvals.deny` | `[]` | Glob perintah yang selalu diblokir, juga dalam mode bypass |
| `command_allowlist` | `[]` | Pola yang sudah disetujui dengan "always" |
| `terminal.backend` | `local` | `local`, `docker`, atau `ssh` (blok `terminal.docker` dan `terminal.ssh`) |
| `terminal.timeout` | `180` | Detik per perintah |
| `terminal.env_passthrough` | `[]` | Variabel environment yang diteruskan ke perintah |
| `hosts` | `{}` | Mesin yang boleh dijangkau tool terminal lewat SSH, per nama |
| `tools.computer.enabled` | `false` | Tool `computer` (butuh build dengan fitur `computer`) |
| `web.timeout` | `30` | Detik untuk `web_fetch` |

Dengan `approvals.ask: destructive` (bawaan), yang tetap minta izin:

- perintah yang menghapus, menimpa atau mengosongkan data: `rm -r`/`rm -f`, `find -delete`,
  `shred`, `mkfs`, `dd`, redirect `>` ke file kosong, `rsync --delete`, file di `/etc`;
- git yang membuang kerja: force push, hapus branch remote, `reset --hard`, `clean -f`,
  `checkout .`, `stash drop`, tulis ulang history;
- database dan infrastruktur: `DROP`, `DELETE` tanpa `WHERE`, `TRUNCATE`, `FLUSHALL`,
  `docker ... prune/rm -f`, `kubectl delete`, `terraform destroy`, hapus resource cloud;
- akun, firewall, partisi dan volume, crontab, skrip yang menghapus file;
- perintah yang tidak bisa dibaca sebelum jalan (disamarkan atau namanya baru diketahui saat jalan);
- pengaturan dan kredensial C-lite sendiri (selalu ditanyakan, juga di mode auto);
- path terlindung (`.git`, file startup shell);
- router: remove/unset/reset/disable, serta aksi ketat (user, firewall, reboot, skrip, akses).

Merekam layar untuk belajar dari contoh (`computer` aksi `watch_start`) selalu ditanyakan, setiap
kali, dan hanya dari sesi di mesin itu sendiri (TUI, CLI, desktop).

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
perubahan router biasa (misalnya tambah alamat), tugas ARTEX, dan permintaan sampling dari
server MCP. Mengetik ke kotak password tetap ditolak, dan sesi dari aplikasi chat tetap tidak
boleh menyentuh layar tanpa `computer.allow_remote`.

`approvals.mode: off` tidak mematikan persetujuan; ia jatuh ke `normal`. Bypass hanya lewat flag
`--dangerously-skip-approvals` saat start.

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
[konektor-artex.md](konektor-artex.md).
