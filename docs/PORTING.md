# Rencana porting C-lite ke Rust

Tujuan: seluruh C-lite berjalan dari repo ini, bukan hanya CLI-nya. Acuan perilaku adalah C-lite
Python + TypeScript (repo mirror, branch `main` @ `eddbb69`, 13 Des 2026). Repo ini dimulai dari
`clite-rust` (commit `eebc7a1`, 490 tes lulus) yang baru mencakup inti agent dan TUI.

Dokumen ini diperbarui di setiap fase: kolom **Status** di tabel inventaris dan daftar centang di
tiap fase.

## Ukuran acuan

| Bagian | Bahasa | Baris |
| --- | --- | --- |
| Backend `src/clite` | Python | ~78.000 |
| TUI `apps/tui`, web `apps/web`, desktop `apps/desktop`, `packages/shared` | TypeScript | ~29.000 |
| Android `apps/android` | Java | ~1.200 |
| clite-rust saat ini | Rust | ~42.000 |

## Keputusan arsitektur

1. **Satu binary, banyak permukaan.** `clite-rust` tetap satu binary: TUI, `chat`, `serve`,
   `gateway`, `cron`, `mcp` adalah subcommand. Crate baru ditambahkan per lapisan, bukan satu
   crate raksasa.
2. **Protokol RPC dipertahankan.** Web dashboard, aplikasi desktop, Android, dan TUI Node lama
   berbicara JSON-RPC lewat WebSocket dengan kontrak di `packages/shared/src/contracts.generated.ts`
   (~60 method dan event: `session.*`, `prompt.submit`, `message.delta`, `approval.request`, dst).
   Server Rust akan menjawab kontrak yang sama, sehingga klien yang ada langsung bisa memakai
   backend Rust tanpa ditulis ulang. Ini fase dengan hasil terbesar per baris kode.
3. **Frontend tetap di bahasa platformnya.** Halaman web tetap HTML/TS di browser (disajikan oleh
   server Rust), Android tetap Java (klien dari server). Yang dipindah ke Rust adalah semua logika
   backend dan cangkang desktop (Electron diganti cangkang Rust yang membuka dashboard).
4. **Home terpisah.** Data tetap di `~/.clite-rust`; `~/.clite` hanya dibaca (config lama, `.env`).
   Migrasi data sesi dari `~/.clite/state.db` dibuat sebagai perintah impor yang eksplisit.
5. **Tampilan tidak bergaya "AI".** Semua UI (TUI, web, desktop) memakai palet sendiri tanpa
   gradien ungu/biru dan warna stok AI.
6. **Aturan repo.** Commit dan PR hanya atas nama pemilik repo. Repo publik: tidak ada kunci,
   token, atau rahasia di kode, tes, maupun fixture.

## Inventaris komponen

Status: **ada** (sudah di Rust), **sebagian**, **belum**.

### Inti agent

| Komponen Python | Isi | Rust | Status |
| --- | --- | --- | --- |
| `agent/` loop, turn, budget, review, verifier, title, todo | Loop agent, retry, fallback | `clite-agent` | ada |
| `agent/context` | Kompresi konteks, hitung token | `clite-agent/compress.rs` | ada |
| `agent/delegation` | Subagent (`delegate_task`) | `clite-agent/delegation.rs` | ada |
| `agent/memory` vault, recall, konsolidasi, koreksi, konsep | Memori jangka panjang | `clite-memory` | ada |
| `agent/prompt` | Prompt sistem, caching, file konteks | `clite-agent/prompt.rs` | ada |
| `state/` db, search, insights | SQLite + FTS5 | `clite-state` | ada |
| `core/` config, profil, redaksi, integritas, constitution | Fondasi | `clite-core` | sebagian (profil, integritas belum) |
| `runtime/` session, slash, batch, trajectory, home_channel | Orkestrasi sesi | `clite-agent/runtime.rs`, `slash.rs` | sebagian |

### Provider

| Komponen | Status |
| --- | --- |
| Chat Completions (OpenAI, OpenRouter, DeepSeek, Gemini, Ollama, kustom) | ada |
| Anthropic Messages | ada |
| Mock | ada |
| Responses API OpenAI | belum |
| OAuth (`providers/oauth.py`, `cli/subcommands/auth.py`) | belum |
| Bedrock, Vertex | belum |
| Embeddings, pricing, auxiliary model, model_switch | belum |

### Tool

| Tool | Status |
| --- | --- |
| read_file, write_file, patch, search_files, terminal, process, execute_code, todo, clarify, delegate_task (juga `background`), web_fetch, web_search (Tavily), skills_list, skill_view, skill_manage, memory, session_search | ada |
| recall (`clite-memory`), agent_task dan cronjob (`clite-cron`), send_message dan send_file (`clite-tools`) | ada |
| browser, vision_analyze, image_generate, text_to_speech | ada |
| computer (baru, tanpa acuan Python; mati secara bawaan) | ada |
| Gate persetujuan (shell, python, file_safety, self_access, redaksi) | ada |
| Mode persetujuan `smart` (reviewer model) | belum (berjalan seperti `manual`) |
| Checkpoint dan rollback (`tools/checkpoints.py`, `/rollback`, `/checkpoints`) | belum |
| Lingkungan eksekusi docker, ssh, hosts, remote_search | belum |

### Slash command

Ada di Rust: new, image, retry, undo, history, title, sessions, resume, branch, queue, export, pin,
archive, compress, stop, steer, quit, clear, model, provider, reasoning, yolo, config, profile,
verbose, skills, memory, help, status, context, usage, tasks, copy, debug.

Belum: rollback, checkpoints, reload, plugins, hooks, mcp, cron, logs, insights, sethome, restart.

### Subcommand CLI

Ada: chat, sessions, config, model, providers, doctor.

Belum: auth, backup, batch, completion, cron, embeddings, eval, evolve, gateway, goals, hooks,
hosts, integrity, mcp, plugins, profile, serve, setup, skills, tasks, tools, uninstall, update,
webhook.

### Permukaan lain

| Komponen | Isi | Status |
| --- | --- | --- |
| `rpc/` + `server/` | JSON-RPC WebSocket, token, webhook, API kompatibel OpenAI, audit, batas | belum |
| `gateway/` | Telegram (termasuk suara), Discord, Slack, pairing, pemilih model | belum |
| Plugin bawaan | email, whatsapp, signal, matrix, audit-log, memory-sqlite, web-search-ddg, dll (14) | belum |
| `cron/` | Jadwal, job, goal list, loop otonom, laporan, sandbox, spending guard | sebagian (tanpa vault) |
| `plugins/`, hook, shell hook | Sistem plugin dan hook | belum |
| `tools/mcp`, `mcp_server/` | Klien MCP (stdio/HTTP) dan server MCP | belum |
| `skills/` hub, curator, index, search | Pencarian dan pengelolaan skill | sebagian (list/view) |
| Skill bawaan (`bundled/skills`, ~30) | Disalin apa adanya | belum |
| `acp/` | Agent Client Protocol untuk editor | belum |
| `evals/` | Eval dan evolve harness | ada (`clite-memory`: `evals.rs`, `suite.rs`, `evolve.rs`; `evolve_code.py` tidak diport) |
| `apps/web` | Dashboard React | dipakai ulang lewat server Rust (sumber di `apps/web`, build ke `crates/clite-server/static`) |
| `apps/desktop` | Electron | diganti cangkang Rust |
| `apps/android` | Klien Java | dipakai ulang lewat server Rust |

## Fitur baru dari briefing 15 Des 2026

1. **Mode persetujuan berganti dengan Shift+Tab.** Shift+Tab berputar normal → terima edit → plan → auto.
   Auto memakai model pemeriksa murah untuk menahan tindakan berisiko. Path terlindung (`.git`,
   pengaturan C-lite sendiri, file rc shell seperti `.bashrc`) selalu lewat pemeriksaan. Perintah
   yang mengubah pengaturan C-lite sendiri tetap bertanya walau di auto. Mode bypass hanya lewat
   flag saat start.
2. **Panel subagent di TUI.** Saat beberapa subagent jalan, tampilkan grid kotak kecil (2x2 untuk
   empat), tiap kotak menunjukkan apa yang sedang dikerjakan subagent itu.
3. **Mode `/goal`.** Agent terus bekerja sampai target yang disebut tercapai. Daftar goal versi
   Python (add/show/pause/resume/done/remove lewat cron) ikut diport di fase cron.
4. **Tool MikroTik native** lewat RouterOS API (8728, 8729 TLS) atau REST API RouterOS v7.
5. **Computer use.** Tool `computer` (fase 10b): melihat dan mengendalikan layar mesin tempat
   clite-rust jalan, mati secara bawaan, setiap input lewat gate.

## Fase

Tiap fase satu branch dan satu PR ke `main`. Tes harus hijau dan fitur baru punya tes.

### Fase 0: rencana dan CI
- [x] Inventaris dan rencana (dokumen ini)
- [ ] Workflow GitHub Actions: fmt, clippy `-D warnings`, `cargo test --workspace`

### Fase 1: mode persetujuan
- [x] Mode `normal`, `accept-edits`, `plan`, `auto`; Shift+Tab di TUI; mode tampil di status bar
- [x] Plan: hanya tool baca; tool tulis dan perintah ditolak dengan pesan jelas
- [x] Accept edits: edit file di dalam workspace lolos tanpa tanya, perintah tetap lewat gate
- [x] Auto: pemeriksa model murah (`auxiliary.approval` di config) memutuskan izinkan/tahan;
      tanpa model pemeriksa, auto jatuh ke bertanya
- [x] Path terlindung selalu diperiksa; perubahan pengaturan C-lite sendiri selalu bertanya
- [x] Flag `--dangerously-skip-approvals` sebagai satu-satunya jalan ke bypass
- [x] Mode `smart` lama dipetakan ke `auto`

### Fase 2: panel subagent, `/goal`, checkpoint
- [x] Event progres subagent dari `delegation.rs` ke TUI; grid 1/2/2x2/3x2 sesuai jumlah
      (Ctrl+G menyembunyikan panel; tampilan ringkas di layar pendek)
- [x] `/goal <target>`: loop sampai pemeriksa menyatakan target tercapai, batas langkah dan biaya,
      bisa dihentikan dengan Esc atau `/stop` (`goal.max_turns`, `goal.max_tokens`,
      `auxiliary.goal` untuk model pemeriksa; `/goal stop`, BLOCKED menunggu jawaban pengguna)
- [x] Checkpoint per turn sebelum file ditulis; `/checkpoints` dan `/rollback` (write_file dan
      patch; edit subagent dan satu run `/goal` masuk turn yang sama; dipangkas menurut
      `sessions.retention_days` dan `checkpoints.max_bytes`)
- [x] Delegasi latar belakang (fase 12e): `delegate_task` dengan `background: true` langsung
      mengembalikan id per tugas; tiap laporan masuk ke induk sebagai catatan
      `[Background delegation finished] ...` sebelum panggilan model berikutnya. Subagent latar
      punya token berhenti sendiri (turn induk boleh selesai dulu); `interrupt` dan ganti sesi
      menghentikannya. Panel TUI-nya tetap hidup melewati turn yang memulainya

### Fase 3: server RPC dan HTTP
- [x] Crate `clite-rpc`: kontrak dari `contracts.generated.ts`, dispatch, replay event,
      `clite-rust rpc` (stdio)
- [x] Crate `clite-server` (axum): WebSocket RPC, token (`serve token create`), cek Host/Origin,
      batas pesan, API kompatibel OpenAI, webhook, audit, TLS (`--tls-cert`/`--tls-key`)
- [x] `clite-rust serve` dan `clite-rust dashboard` menyajikan build dashboard web (tertanam di
      binary sejak fase 11; folder `server.dashboard_dir`, `dashboard/` di samping binary, atau
      `<home>/dashboard` menggantikannya bila berisi `index.html`)
- [x] Uji silang: TUI Node (mode plain) ke `clite-rust rpc`; dashboard web dan klien WebSocket ke
      `clite-rust serve` lewat TLS
- [ ] Uji silang Android ke server Rust (butuh perangkat; lihat fase 11: belum diuji di perangkat)
- Menunggu fase berikutnya: cron di RPC (fase 5), webhook Telegram/WhatsApp dan pengiriman
  jawaban webhook ke channel (fase 4). Daftar halaman plugin sudah ada (lihat fase 11)

### Fase 4: gateway pesan
- [x] Crate `clite-gateway`: runner (sesi per chat, antrean dan mode sibuk, `/new`, `/approve`,
      `/deny`, `/sethome`, `/restart`, reset harian dan sesi menganggur), persetujuan dengan tombol
      atau teks, pertanyaan klarifikasi, progres tool, streaming dengan edit pesan, tombol salin
      blok kode, lampiran (gambar diteruskan ke model, dokumen disimpan, batas ukuran)
- [x] Pairing dan kontrol akses: `allowed_users`, kode pairing, `clite-rust gateway pair`
- [x] Telegram: long polling dan webhook (rahasia wajib, dicek waktu-konstan), MarkdownV2 dengan
      cadangan teks biasa, flood/conflict retry, penerima update anti-dobel, menu perintah,
      unduh/unggah file; diuji ke Bot API tiruan
- [x] Tool `send_message` dan `send_file`, home channel
- [x] `clite-rust gateway run|status|install|uninstall|start|stop|restart|logs|pair`;
      layanan user systemd/launchd; `clite-rust serve --gateway` menerima webhook Telegram di
      `/api/webhooks/telegram`
- [x] Fase 4b: Discord (gateway WebSocket, tombol, edit, file; intents ditambah GUILDS dan
      DIRECT_MESSAGES yang hilang di versi Python) dan Slack (Socket Mode, blok tombol,
      `chat.update`, unggah file tiga langkah); `gateway status` menyebut kunci yang belum diisi
- [x] Fase 4c: pemilih `/model` (provider, grup, model, per halaman) dan `/reasoning` dengan tombol;
      batas label tombol per platform (Telegram 64, Discord 80, Slack 75 byte)
- [x] Fase 4d: WhatsApp Cloud API (adapter gateway; webhook di `/api/webhooks/whatsapp` dari
      `clite-rust serve --gateway` dengan `server.webhooks_enabled`, token verifikasi dan tanda tangan
      `x-hub-signature-256` diperiksa)
- [x] Backlog 12a: Telegram reaksi, streaming draft dan IP cadangan. Reaksi (`message_reaction`)
      diteruskan ke runner; di chat operator 👍/👎 pada pesan saran dicatat lewat
      `Feedback::react`. Di chat pribadi jawaban tampil sebagai draft `sendMessageDraft` (maks. satu
      per detik, `draft_streaming: false` mematikannya) lalu dikirim sekali; tombol stop draft
      (`stopped_message_generation`) memotong giliran; draft yang ditolak beralih ke edit. Saat
      api.telegram.org tidak bisa di-dial, panggilan yang sama dikirim ke `fallback_ips` (atau IP
      bawaan), lalu ke hasil DoH (cache satu jam), dengan Host dan SNI tetap; alamat yang berhasil
      dipakai lebih dulu sesudahnya.
- [x] Backlog 12c: tombol operator dan pesan inisiatif lewat runner. Tombol loop otonom (`op:`,
      `oq:`, `pp:`, `fb:`) dirute di Telegram, Discord, Slack dan WhatsApp ke runner, yang
      menolak penekan selain operator (harus diizinkan dan di chat `autonomy.escalate_to`),
      mencatat jawaban lewat `Autonomy::answer_button`, lalu mengedit pesan dengan pilihannya dan
      membuang tombolnya (WhatsApp tidak bisa mengedit, jadi hanya balasan singkatnya). Tombol
      pemilih `/model` dan `/reasoning` di Telegram ikut dirute (sebelumnya dijawab "belum
      didukung"). Pesan inisiatif dikirim lewat `Runner::post_initiative` seperti `runner.py`:
      masuk ke sesi chat operator sebagai pesan asisten (hanya saat tidak ada giliran berjalan;
      ditarik lagi kalau gagal terkirim), membawa tombol "jangan usulkan ini lagi", dan ditautkan
      ke sarannya (`link_message`) sehingga reaksi 👍/👎 tercatat. Output job dengan
      `feedback_ref` (usulan discovery, laporan) juga ditautkan. Loop inisiatif jalan setiap
      gateway jalan; tanpa `escalate_to` ia memakai home channel platform pertama.

### Fase 5: cron dan otonomi
- [x] Crate `clite-cron`: jadwal (`30m`, `every 2h`, cron 5 kolom, ISO), `cron/jobs.json` format Python,
      riwayat dan antrean kirim ulang, pemeriksa output, guard (stop switch, anggaran harian,
      tripwire, log audit berantai hash), scheduler di `gateway run` dan `serve --gateway`
- [x] Tool `cronjob` dan `agent_task`, `clite-rust cron` dan `clite-rust goals`, RPC `cron.*`
- [x] Daftar goal (add/show/pause/resume/done/remove) dan review goal oleh scheduler
- [x] Antrean task dan loop otonom (`tasks.py`), laporan, tangga model spending, tombol operator,
      feedback, discovery; giliran otonom dengan anggaran waktu, interupsi dan registrasi sesi
- [x] Fase 5b: `sandbox.rs` (backend terminal, workspace, mode tanpa orang tidak pernah bypass dan
      `plan` tetap `plan`; tiap tool lewat gate persetujuan `clite-tools` yang sama),
      `effects.rs` (ledger efek: percobaan ulang melewati aksi keluar yang sudah jalan),
      `metacog.rs` (self-assessment, critic, kalibrasi), `learning.rs` (pelajaran dari run),
      `skill_drafts.rs` (draf skill dari kerja yang berulang dan terverifikasi), `channels.rs`
      (outbox, channel cadangan webhook/ntfy, status degraded, probe, heartbeat, watchdog),
      `ideas.rs` (ide semalam dengan turnamen dua urutan, bagian di brief pagi), `initiative.rs`
      (C-lite membuka percakapan, dengan batas harian, jeda berlipat, jam tenang, senyap)
- [x] `clite-rust cron watchdog|calibration|ideas|lessons|initiative`
- Beda dengan Python dan yang belum diport (alasan):
  - [x] Backlog 12a: pelajaran pindah ke vault memori (kind `lesson`, lewat trait
    `clite_cron::memory::CronMemory` yang diimplementasikan `clite-memory`; binary memasang
    opener-nya saat start). `lessons.json` lama diimpor sekali ke vault saat home pertama dibuka
    lalu diganti nama `lessons.json.imported`. Dari vault juga: open loop, fakta 30 hari, dan
    pelajaran untuk ide semalam; topik inisiatif (open loop, fakta basi
    `initiative.check_stale_facts`, konteks 14 hari); discoverer open loop (`open_loop:<id>`); bagian
    "Coming up" di brief pagi (tanggal 7 hari ke depan di open loop dan fakta). Beda: home tanpa
    vault tetap memakai `MEMORY.md`/`USER.md` sebagai fakta ide; permintaan terbaru tetap judul
    sesi.
  - Segel integritas deploy (`clite.core.integrity`) belum diport, jadi watchdog melaporkan loop
    yang tidak pernah berdetak hanya setelah loop lain di mesin itu pernah berdetak.
  - [x] Backlog 12a: gateway punya `/diam [durasi]` (alias `/quiet`) dan `/bicara` (alias
    `/talk`), juga di menu perintah Telegram. Pesan di chat operator (`autonomy.escalate_to`)
    dicatat untuk inisiatif lalu dicocokkan dengan jawaban operator ("ya <id>", "#<id> ...") seperti
    `runner.py`. Sejak 12c inisiatif masuk ke sesi percakapan operator dan tombol operator
    (`answer_button`) disambungkan di gateway (lihat Backlog 12c di fase 4).
  - `skill_drafts.rs` hanya membaca skill lokal (`<home>/skills`); kunci dedupe ide dan draf skill
    memakai SHA-256 (Python SHA-1), cukup stabil di satu home.
- [ ] Konsolidasi memori (ikut item 4.2)

### Fase 6: ekstensi
- [x] Crate `clite-ext`: bus hook (22 event), plugin (manifest, enable/disable, install lokal, `new`,
      `check`), shell hook dengan persetujuan, `/plugins`, `/hooks`, `/reload`; plugin Rust membawa
      `hooks:` di plugin.yaml dan folder `skills/` (kode plugin Python tidak bisa jalan)
- [x] Klien MCP (stdio, Streamable HTTP/SSE; tools, resources, prompts), `/mcp`,
      `clite-rust mcp list|add|remove|test`
- [x] Crate `clite-mcp-server`: `clite-rust mcp serve` (stdio dan HTTP dengan token)
- [x] `clite-rust skills list|search|view`
- [x] Fase 6b: hub plugin dan skill dari jaringan (sumber, taps, indeks), pemindai ancaman, curator,
      salin skill bawaan
- [x] Sampling dan OAuth MCP (12f; tambahan clite-rust, Python menolak sampling dan hanya memakai
      header bearer statis):
  - Sampling: klien mengiklankan kapabilitas `sampling` hanya bila `mcp_servers.<nama>.sampling`
    aktif (bawaan aktif; `sampling: false` mematikan). Permintaan `sampling/createMessage` (stdio dan
    di dalam stream SSE HTTP) dijawab dengan model percakapan, atau `sampling.provider`/`model`.
    Sebelum dikirim, kartu persetujuan lewat gate yang sama dengan aksi tool (kunci
    `mcp_sampling_<server>`; bypass lolos, auto ke reviewer, run tanpa pengawas ditolak, plan
    ditanya seperti normal). Kunci lain: `require_approval` (bawaan true), `max_tokens` (batas atas
    `maxTokens` server, bawaan 4096), `max_requests` (per koneksi, bawaan 25). `includeContext` dan
    `modelPreferences` diabaikan; audio ditolak. Request yang menunggu jawaban sampling tidak
    di-timeout selama sampling berjalan.
  - OAuth: `clite-rust mcp login <nama>` (discovery metadata resource RFC 9728 dari 401 atau
    well-known, metadata authorization server RFC 8414/OIDC, registrasi klien dinamis RFC 7591 bila
    tidak ada `oauth.client_id`, PKCE S256, `state`, `resource` RFC 8707, redirect ke loopback),
    `clite-rust mcp logout <nama>`, status di `mcp list`. Token di `<home>/mcp-auth.json` (0600,
    masuk daftar path terlindungi dan redaksi), dikirim hanya ke URL tempat token diterbitkan,
    di-refresh sebelum kedaluwarsa dan sekali saat 401. Kunci `oauth`: `client_id`,
    `client_secret` (`${VAR}`), `scope`, `callback_port`; `oauth: false` mematikan. Endpoint wajib
    HTTPS kecuali loopback.
  - Server MCP: dibanding `catalog.py`/`service.py`/`worker.py`/`process.py`, yang kurang hanya
    pembersihan per chat; sekarang proses latar dan lingkungan eksekusi sesi chat dilepas saat chat
    selesai atau timeout. Tidak diport: proses worker terpisah per chat (Rust memutus turn lewat
    interrupt dan grace), filter skill bersyarat (`requires_*`/`fallback_for_*`, belum ada di
    skills Rust secara umum), dan alasan akhir sesi `mcp_terminated` di DB (store Rust belum
    mencatat akhir sesi).
- [x] Backlog 12a: hook yang terdaftar tetapi belum dipicu sekarang dipicu di titik yang sama
      dengan Python: `transform_terminal_output` (tool terminal, lokal dan jarak jauh),
      `transform_llm_output` (jawaban akhir), `pre_api_request`/`post_api_request`/
      `api_request_error` (tiap panggilan model; `reason` memakai nilai `FailoverReason`),
      `on_compaction` (setelah transkrip ditulis ulang), `pre_approval_request`/
      `post_approval_response` (gate persetujuan), `on_skill_lifecycle` (`skills remove`, aksi
      `delete`, origin `user`), `pre_gateway_dispatch` (gateway, `skip`/`rewrite`).
      `pre_memory_write` sudah dipicu sejak 8b
- [x] Fase 12e: `subagent_result` dipicu saat subagent latar belakang selesai, dengan payload
      Python (`parent_session_id`, `spawn_id`, `report`: index, goal, status, summary, model,
      provider, api_calls, duration_seconds, session_id, error); `on_skill_lifecycle` dipicu oleh
      tool `skill_manage` untuk create, edit, patch, delete, write_file dan remove_file (origin
      `agent`). Semua hook yang terdaftar kini punya pemicu
- [x] Tool `skill_manage` (`clite-ext/src/skills/manage.rs`, port `skills/manager.py`): hanya tier
      lokal yang ditulis (skill dari tier lain disalin ke sana dulu), isi diperiksa pemindai bundle
      6b (yang diblokir hub ditolak juga di sini), batas keras `write_denied` gate berlaku, file
      pendukung hanya di bawah references/, templates/, scripts/, assets/. Hapus skill atau file
      pendukung dalam run tanpa pengawasan menunggu approver (operator), seperti `_critical` di
      operator Python; di sesi interaktif tidak bertanya (sama dengan Python)

### Fase 7: lingkungan eksekusi
- [x] Backend docker (termasuk mode strict) dan ssh (ControlMaster), `hosts`, `/hosts`,
      `clite-rust hosts list|check`, pencarian jarak jauh; perintah jarak jauh lewat gate yang sama
- [x] Edit file lewat ssh masuk checkpoint (byte lama dibaca lewat koneksi); `/rollback` memulihkannya di host
      lewat koneksi baru dari config (host yang tak lagi dikonfigurasi dilewati). Docker sudah tercatat lokal (bind-mount)
- [ ] Kontainer chat gateway baru dibuang saat proses keluar

### Fase 8: provider dan memori lanjutan
- [x] Responses API (model Codex memakainya otomatis), tabel harga dan biaya per panggilan di `/usage`,
      OAuth (PKCE, device code) dan `clite-rust auth login|status|logout`, Bedrock (SigV4, cocok
      dengan vektor uji AWS), Vertex (JWT service account), embeddings
- [x] Token OAuth (access dan refresh) didaftarkan ke redactor lewat `clite_core::credentials` saat store dibaca/ditulis,
      dilepas saat logout; error OAuth dan error panggilan model di-redaksi; header Bearer lewat pola yang ada
- [ ] Biaya di daftar sesi RPC masih kosong
- [x] Vault memori, recall, konsolidasi; insights; eval dan evolve (`clite-memory`; `clite-rust memory`,
      `insights`, `/insights`, `eval list|run|history|compare|retrieval|memory`,
      `evolve run|list|show|promote|rollback`; suite `core` dan `injection` ikut binary, percobaan eval
      di home dan workspace sementara, arsip `evolve/archive.json`, promosi hanya lewat gerbang)
- [ ] Tidak diport: `evals/evolve_code.py` (`evolve code|export`, agent menambal kodenya sendiri di
      worktree) kecuali pemilik minta.
- [x] Backlog 12a: skill dari varian evolve diperiksa pemindai ancaman lalu pemindai bundel skill
      `clite-ext` (`SKILL.md` seperti yang akan ditulis; ditolak bila `blocked`), sama dengan Python

### Fase 9: media
- [x] Browser, vision, pembuat gambar, TTS/STT; ACP
- [x] Tool `browser` lewat Chrome DevTools Protocol (pengganti Playwright): nama, aksi, dan skema
      argumen sama dengan `browser.py`; Chrome/Chromium dari `browser.executable_path`, PATH, atau
      `browser.cdp_url`; tanpa Chrome tool mengembalikan error yang menyebut Chrome. Setiap request
      halaman dicek lewat `Fetch` (http/https, `blocked_domains`, `allowed_domains`, alamat privat).
      Klik, ketik, dan tekan tombol lewat gate persetujuan (kunci `browser_interactive`); `plan`
      menolak, `browser.interactive_domains` disetujui di depan; kolom kata sandi selalu ditolak.
      Tes memakai endpoint DevTools palsu; tes dengan Chrome sungguhan diberi `#[ignore]`

### Fase 10: MikroTik dan computer use
- [x] Tool `mikrotik`: RouterOS API 8728/8729 (rustls, pin CA) dan REST v7, `mikrotik.routers` dengan
      `password_env`, toolset `mikrotik` mati secara bawaan, `clite-rust mikrotik list|test`;
      perintah yang mengubah lewat gate, kelas berisiko (user, firewall, reboot, script) selalu ditanya
- [x] Login RouterOS sebelum 6.43: kalau login biasa dijawab `=ret=` (challenge), klien mengirim `=response=00<md5>` sesuai
      deskripsi API RouterOS (tanpa acuan Python); diuji dengan router API palsu
- [x] Computer use (fase 10b, branch `fase-10b-computer-use`): crate `clite-computer` (trait `Display`:
      tangkapan layar, posisi kursor, satu input per panggilan; backend mock untuk tes) dan tool
      `computer` di `clite-tools` dengan aksi `screenshot`, `cursor_position`, `move`, `click`,
      `double_click`, `drag`, `type`, `key`, `scroll`, `wait`. Koordinat = piksel gambar `screenshot`
      (layar utama diperkecil agar muat batas, lalu dipetakan balik ke layar). Tangkapan disimpan sebagai
      PNG di `<home>/computer/screenshots/` (20 terakhir); berikan path-nya ke `vision_analyze`.
      - Mati secara bawaan: tool hanya tersedia dengan `tools.computer.enabled: true` (toolset `computer`
        ikut `clite-cli` dan `clite-gateway`).
      - `screenshot`, `cursor_position`, `wait` tanpa persetujuan, juga di `plan`.
      - Setiap input lewat gate (`gate::check_input_action`, kunci `computer_input`): `plan` menolak,
        `normal`/`accept-edits` bertanya (sekali / sesi / tolak; "selalu" tidak ditawarkan), `auto`
        juga bertanya ke pengguna dan tidak menyerahkannya ke model pemeriksa, `bypass` tidak bertanya.
      - `type` ditolak bila fokus ada di kolom kata sandi: dari API aksesibilitas (`clite-computer/src/a11y.rs`:
        AT-SPI lewat D-Bus di Linux, peran `PASSWORD_TEXT` pada node berstatus FOCUSED di jendela ACTIVE,
        paling banyak 4000 node, tanpa masuk ke daftar MANAGES_DESCENDANTS; UI Automation
        `CurrentIsPassword` di Windows; subrole `AXSecureTextField` di macOS, butuh izin Accessibility),
        tiap probe di thread sendiri dengan batas 400 ms; bila platform tidak bisa menjawab, dari jendela
        yang terfokus (judul/aplikasi seperti pinentry, polkit, keyring, "password"). Diperiksa sebelum
        bertanya dan lagi sesudah disetujui. Pencarian AT-SPI diuji pada pohon tiruan; tes `#[ignore]`
        `real_atspi_answers_within_the_timeout` butuh sesi dengan bus aksesibilitas (di mesin uji tidak ada
        `at-spi-bus-launcher`, jadi belum dijalankan). Windows dan macOS hanya lolos clippy lintas target
      - Sesi selain `cli`, `tui`, `desktop` (Telegram, Discord, Slack, WhatsApp, cron, api, web ...) hanya
        boleh melihat; input ditolak kecuali `tools.computer.allow_remote: true` (gate tetap bertanya).
      - Config: `tools.computer.enabled` (false), `tools.computer.allow_remote` (false),
        `tools.computer.max_width` (1280), `tools.computer.max_height` (800). Batas tetap: `wait` 30 detik,
        `type` 5000 karakter, `scroll` 50 langkah.
      - Backend native (`xcap` untuk tangkapan, `enigo` untuk input) hanya dengan fitur cargo:
        `cargo build --features computer` (X11; di Wayland tangkapan lewat portal) atau
        `--features computer-wayland` (input lewat protokol virtual pointer/keyboard wlroots). Build bawaan
        tanpa fitur tidak butuh pustaka sistem; tool lalu memberi tahu cara membangun ulang.
        Build Linux butuh paket dev: libxcb, libxrandr, libdbus, libpipewire-0.3, libclang.
        `clite-rust doctor` menampilkan backend dan ukuran layar bila tool aktif.
      - Diuji: mock (semua aturan gate, kata sandi, sesi remote, pemetaan koordinat); X11 di Xvfb
        (tes `#[ignore]` `native_backend_on_a_virtual_display`: tangkapan, klik ganda, tombol, teks, scroll
        sampai ke server X, dilihat lewat `xev`). Belum diuji: Wayland, Windows, macOS (Windows dan macOS
        hanya lolos `cargo clippy --target x86_64-pc-windows-gnu|x86_64-apple-darwin` untuk
        `clite-computer`); posisi pointer setelah `move` belum terverifikasi karena Xvfb di mesin uji tidak
        menggerakkan pointernya (xdotool juga tidak).
- [ ] Computer use: hanya monitor utama; gambar dikirim sebagai file untuk `vision_analyze`, belum sebagai lampiran
      hasil tool

### Fase 11: aplikasi
- [x] Tes kontrak `crates/clite-rpc/tests/contract.rs`: membaca salinan utuh
      `contracts.generated.ts` (`tests/fixtures/`), memastikan 53/53 method punya handler (bukan
      stub), 14/14 event dan 2/2 request server dikirim dari kode server, dan hasil method serta
      payload event dari giliran nyata (provider mock) cocok dengan field dan tipe di kontrak.
      `plugins.list`, `plugins.set_enabled`, `hooks.status`, `mcp.status` kini membaca
      `clite-ext` (sebelumnya daftar kosong/stub)
- [x] Dashboard web: build siap pakai dari `src/clite/server/static` mirror (Vite 5.4.21) disalin ke
      `crates/clite-server/static/` dan ditanam dengan `include_dir`; tidak memuat rahasia, pelacak,
      atau alamat luar (dijaga tes). Paletnya sudah netral hangat dengan aksen teal, tanpa gradien
- [x] Cangkang desktop `crates/clite-desktop` (wry + tao; Electron tidak diport): menjalankan
      `clite-rust serve --host 127.0.0.1 --port 0` dengan token sekali pakai lewat environment,
      membaca `CLITE_BACKEND_READY`, membuka `http://127.0.0.1:<port>/#token=...`; tautan luar ke
      browser sistem, skema lain ditolak; menutup jendela, Ctrl-C, atau SIGTERM menghentikan server.
      Jendela di balik fitur `window` (`cargo build -p clite-desktop --features window`), jadi
      `cargo test --workspace` tidak butuh pustaka webview. Diuji di Linux (WebKitGTK 2.52, Xvfb):
      dashboard termuat, prompt ke provider mock dijawab (`docs/img/desktop-mock-chat.png`).
      Windows dan macOS belum dibangun. Belum ada pemilih profil di awal (pakai `--profile`)
- [x] Ikon dan menu desktop: ikon asli (huruf "C-" teal `#0b6e69` di persegi membulat netral hangat,
      datar, tanpa gradien) di `crates/clite-desktop/assets/icon.svg` plus PNG 16-512; `src/icon.rs`
      menggambar bentuk yang sama untuk ikon jendela dan tes memastikan PNG yang di-commit sama persis.
      Menu seperti `apps/desktop/src/menu.ts` (File, Edit, View, Window, Help; menu aplikasi di macOS)
      lewat `muda`: salin/tempel/undo milik platform, sisanya ditangani aplikasi (Quit selalu
      menghentikan server dulu, zoom bertingkat 20 % seperti Chromium, layar penuh, Help membuka README
      di browser). Developer Tools hanya di build debug. Electron tidak punya tray, jadi ini juga tidak.
      Diuji di Xvfb: menu tampil, zoom, Ctrl+0, Ctrl+Q menghentikan server, Help ke browser
- [x] Android `apps/android` disalin (tanpa keystore, kunci, atau `google-services.json`; tidak ada
      di mirror). Protokolnya sudah sama dengan server Rust (`/api/ws`, `Authorization: Bearer`,
      tanpa Origin), jadi hanya README dan `scripts/smoke_backend.py` yang diarahkan ke
      `clite-rust serve`; warna biru diganti palet dashboard
- [ ] Android **belum diuji di perangkat** maupun emulator, dan `./gradlew` belum pernah jalan di
      sini (tanpa Android SDK; unduhan Gradle diblokir jaringan). Harness smoke sudah dicoba sampai
      server Rust siap. `gradle-wrapper.jar` disalin apa adanya dari mirror (sha256 `2db75c40...`),
      belum dicocokkan dengan checksum resmi Gradle
- [x] `scripts/package.sh`: arsip per target (Linux/macOS tar.gz, Windows zip) berisi `clite-rust`,
      `clite-desktop` (host saja), README, PORTING, plus `SHA256SUMS`; tanpa tanda tangan, tanpa
      unggah. Di mesin ini hanya `x86_64-unknown-linux-gnu` yang terbangun; Windows (MinGW) dan
      macOS (osxcross/zigbuild) dilewati karena toolchain-nya tidak ada
- [x] Restyle dashboard web dari sumber `apps/web`: sumber `apps/web` dan `packages/shared`
      disalin dari mirror (npm workspaces, `package-lock.json` dipangkas ke dua workspace itu, versi
      sama dengan mirror, tanpa paket baru). Build Vite kini langsung ke
      `crates/clite-server/static/`; `build-info.json` mencatat hash sumber dan tes Rust
      `the_built_in_dashboard_matches_its_sources` gagal bila build basi. `build.rs` di
      `clite-server` membuat crate ikut dibangun ulang saat `static/` berubah. Palet: kertas dan
      batu hangat (terang: `#f5f2ec` latar, `#fbf9f5` panel, `#dcd5c9` garis, `#24211d` teks,
      `#675f54` teks redup), arang (gelap: `#1a1917`, `#22201d`, `#3a362f`, `#ece7de`, `#a8a093`),
      satu aksen teal-hijau `#0b6e69` / `#4fb8b1` (sama dengan desktop dan Android), bata
      `#a3321f` / `#ea8f80` untuk bahaya, oker `#8a5a00` / `#d9a441` untuk peringatan; semua teks
      lulus WCAG AA. Tanpa gradien, glow, blur, atau ikon. Netral di cangkang desktop dan Android
      ikut disamakan. Tangkapan layar: `docs/img/dashboard-light.png`, `docs/img/dashboard-dark.png`.
      Membangun ulang dashboard (Node 22+): `npm ci && npm run build --workspace apps/web`; tes web:
      `npm test --workspaces`
- [x] Halaman dashboard milik plugin: `clite-ext/src/plugins/pages.rs` (manifest `dashboard:`,
      hanya plugin yang loaded, `resolve_asset` menolak `..`, symlink keluar, dotfile, dan sufiks selain
      aset web; plugin yang hanya membawa halaman kini loaded walau ada kode Python di sebelahnya) dan
      `clite-server/src/plugin_pages.rs`: listener kedua di host yang sama, port sendiri (origin
      lain, jadi WebSocket dashboard menolaknya), tanpa token, semua penolakan 404 yang sama. Dimulai saat
      `serve` bila ada halaman, atau saat `/api/plugin-pages` diminta setelah plugin diaktifkan (Python
      perlu restart). Dashboard web tidak berubah (frame sandbox tanpa `allow-same-origin`). Cangkang desktop
      mengizinkan origin halaman plugin di frame (navigasi webview tidak membedakan frame dari jendela).
      Listener halaman selalu HTTP, juga di bawah `serve --tls-cert` (sama dengan Python). Tangkapan
      layar: `docs/img/desktop-plugin-page.png`

## Cara memeriksa

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
