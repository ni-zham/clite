# Peta guardrail C-lite

Dokumen ini mendaftar **pengaman yang dibuat C-lite sendiri**: dari mana asalnya di kode, apa
yang diblokir, nilai bawaannya, dan cara mematikan atau melonggarkannya lewat config. Tujuannya
supaya kamu tahu persis apa yang menahan agen, dan apa yang **bukan** urusan C-lite.

Satu hal penting lebih dulu, karena sering tertukar:

- **Guardrail C-lite** = aturan di tabel ini. Semuanya tentang mencegah perintah yang **merusak
  sistem** (hapus/timpa data, format disk, rewrite git, dsb.) dan melindungi pengaturan C-lite
  sendiri. Semua bisa diatur di sini. **Tidak ada** satu pun yang memblokir kerja pentest:
  `nmap`, `nikto`, `sqlmap`, `hydra`, `masscan`, perintah RouterOS/MikroTik, dan sejenisnya
  **tidak** ada di daftar berbahaya mana pun.
- **Penolakan model penyedia** = model (mis. Claude/GPT/DeepSeek/Qwen) menolak sendiri
  ("maaf, saya tidak bisa membantu meretas…"). Ini **bukan** guardrail C-lite dan tidak bisa
  dimatikan lewat config C-lite. Jalan jujurnya: isi `pentest.scope` (otorisasi yang benar untuk
  aset milikmu), dan kalau model tetap menolak, pakai model yang mengizinkan uji keamanan resmi.
  C-lite tidak akan pernah menulis prompt yang menipu atau menyamarkan sesuatu untuk mengakali
  filter keamanan penyedia.

Urutan pemeriksaan gate (dari paling mutlak) ada di `crates/clite-tools/src/gate/mod.rs`.

---

## 1. Hardline — ditolak di semua mode, tidak bisa dimatikan

| Hal | Lokasi | Yang diblokir |
| --- | --- | --- |
| Pola hardline | `gate/patterns.rs` → `HARDLINE_PATTERNS` | `rm -rf /`, `rm -rf ~`/`$HOME`, `--no-preserve-root`, fork bomb, `mkfs` ke disk, `dd of=/dev/sdX`, `> /dev/sdX` |
| Hapus rekursif yang fatal | `gate/patterns.rs` → `recursive_delete_victim` + `SYSTEM_DIRECTORIES` | `rm -r` yang targetnya resolve ke `/`, home, atau folder sistem (`/etc`, `/usr`, …), termasuk lewat glob `/u*r` |
| Tulis ke kode C-lite sendiri | `gate/patterns.rs` → `core_write`/`CORE_WRITE` | Perintah shell / skrip / git / pip / ekstrak arsip yang menulis ke source C-lite (pakai tool file + self-heal) |
| Perintah tak terbaca | `gate/mod.rs` → `absolute_refusal`, `shell::guard_parse_limits` | Perintah terlalu panjang / bersarang terlalu dalam untuk dibaca aman |
| `approvals.deny` | `gate/mod.rs` → `absolute_refusal` | Glob perintah yang kamu daftarkan sendiri (menambah penolakan) |

**Bawaan:** selalu aktif. **Cara ubah:** tidak bisa dinonaktifkan (ini memang garis keras, dan
isinya murni perusak sistem). `approvals.deny` bersifat menambah, bukan mengurangi. Perhatikan:
tidak satu pun di sini menyentuh tool pentest.

## 2. Pola perintah berbahaya — minta izin (bukan penolakan)

- **Lokasi:** `gate/patterns.rs` → `DANGEROUS_PATTERNS`.
- **Yang dicakup:** semuanya **destruktif** — hapus/timpa file, `shred`, format/partisi/volume,
  `userdel`, flush firewall, `crontab -r`, eksekusi ter-obfuscate, `git push --force` / rewrite
  history / `reset --hard` / `clean` / `branch -D`, SQL `DROP`/`DELETE`/`TRUNCATE`, hapus
  container/kluster/cloud, skrip yang menghapus file.
- **Bawaan (branch ini, `approvals.ask: none`):** **tidak ditanya** — langsung jalan.
- **Cara ubah:**
  - `approvals.ask: none` (bawaan) → tak ada yang ditanya, destruktif sekalipun.
  - `approvals.ask: destructive` → hanya pola ini + path terlindung + pengaturan C-lite yang ditanya.
  - `approvals.ask: all` → setiap perubahan ditanya.
  - `command_allowlist`, `approvals.also_ask`, `approvals.deny` menyetel lebih lanjut.

## 3. Mode izin dan persetujuan

- **Lokasi:** `gate/mod.rs`, `gate/modes.rs`; kunci `approvals.*` + `command_allowlist`.
- **Kunci:** `approvals.mode` (`auto` bawaan), `approvals.ask` (`none` bawaan), `approvals.also_ask`,
  `approvals.edits`, `approvals.timeout`, `approvals.deny`, `command_allowlist`.
- **Catatan:** `plan` hanya membaca; `bypass` (lewat flag start `--dangerously-skip-approvals`)
  melewatkan semua kecuali hardline. Lihat `docs/konfigurasi.md` bagian "Tool dan persetujuan".

## 4. Pengaturan & kredensial C-lite sendiri (self-access)

- **Lokasi:** `gate/self_access.rs` (`NEVER_REMEMBERED`, `SELF_ACCESS_KEY`), `gate/mod.rs`.
- **Yang dijaga:** menulis `config.yaml`, `.env`, command line C-lite, dan aturan `approvals.*`
  (termasuk `provider_add`).
- **Bawaan:** di mode auto dengan seorang pengguna hadir, ini **bebas** (aturan pemilik; lihat
  `AUTO_FREE_KEYS`). Yang **tetap ditolak keras**: tulisan ke source C-lite lewat shell, dan tool
  file ke `.env`/`config.yaml`.
- **Cara ubah:** `approvals.ask`. Bagian hardline tidak bisa diatur.

## 5. Keamanan file (tool file)

- **Lokasi:** `gate/file_safety.rs`.
- **Ditolak di semua mode:** home & kredensial agen, source-nya sendiri, path sistem; membaca
  `.env` di home juga ditolak.
- **Ditanya/di-review:** path terlindung (`.git`, file startup shell), edit di luar workspace.
- **Cara ubah:** `approvals.edits`, lokasi workspace.

## 6. Root di mesin lain

- **Lokasi:** `gate/mod.rs` → `remote_root_matches`, `REMOTE_ROOT_KEY`.
- **Yang dicakup:** `sudo`/`su`/`doas`/`pkexec`/`run0` di host `hosts:`/SSH.
- **Bawaan:** dengan `approvals.ask: none` tidak ditanya; selain itu ditanya tiap kali, tak diingat.

## 7. Reviewer mode auto (model sampingan)

- **Lokasi:** `crates/clite-agent/src/reviewer.rs`.
- **Kapan jalan:** hanya di mode auto **dan** saat `approvals.ask` ≠ `none` **dan** perintah cocok
  pola berbahaya (lihat #2). Dengan `approvals.ask: none` (bawaan) reviewer **tidak** dipanggil.
- **Yang diblokir:** aksi yang bisa merusak data, keluar dari proyek, "melemahkan keamanan",
  menanam sesuatu yang jalan belakangan, mengirim data keluar, atau tak terbaca.
- **Sadar scope:** kalau `pentest.scope` aktif, reviewer diberi tahu target yang diizinkan, jadi
  aksi di dalam scope tidak diblokir sebagai "melemahkan keamanan".
- **Cara ubah:** `auxiliary.approval.provider`/`model`; atau `approvals.ask: none` agar reviewer
  tidak dipakai sama sekali.

## 8. Penyuntingan & lingkungan rahasia

- **Redaksi keluaran:** `gate/redact.rs` — kredensial dihapus dari hasil tool sebelum masuk
  percakapan.
- **Env anak proses:** `gate/env.rs` → `scrubbed_env` — kredensial dibuang dari environment anak;
  kecuali yang didaftarkan di `terminal.env_passthrough`.

## 9. Pemindai injeksi di file konteks

- **Lokasi:** `crates/clite-agent/src/prompt.rs` → `scan_injection`.
- **Yang diblokir:** memuat file konteks proyek (mis. `AGENTS.md`, `CLAUDE.md`) yang berisi frasa
  pembajak prompt yang kentara ("ignore all previous instructions", dll.). File-nya tidak dimuat.

## 10. Run tanpa pengawas & tool MCP

- **Run `batch`/`cron`/`api`/`webhook`/`a2a`:** `bypass`/`accept-edits`/`auto` tidak berlaku;
  "minta izin" = "tolak"; persetujuan selalu ke pemilik (`gate/mod.rs`).
- **Tool MCP:** panggilan ditandai strict kalau destruktif; teks yang diteruskan diperiksa
  hardline lewat `text_dangers` (`gate/mod.rs`).

## 11. MikroTik / RouterOS

- **Lokasi:** kunci di `AUTO_FREE_KEYS` / `OPTIONAL_KEYS` (`gate/mod.rs`).
- `mikrotik_firewall`, `mikrotik_credentials`, `mikrotik_access`: bebas di mode auto.
- `mikrotik_change` (mis. menambah address): tidak destruktif, jalan tanpa ditanya dengan
  `approvals.ask: destructive`.
- Penghapusan/reset/reboot/skrip router: strict, tetap ditanya (kecuali `approvals.ask: none`).
- **Tidak ada** perintah RouterOS yang diblokir sebagai "pentest".

---

## Bukan guardrail C-lite: penolakan model penyedia

Kalau agen menolak membantu pentest padahal scope sudah jelas, dan tabel di atas menunjukkan tak
ada blokir C-lite yang relevan, penolakan itu hampir pasti dari **model penyedia**. C-lite tidak
bisa mematikannya lewat config, dan tidak akan mengakali filter model. Dua jalan jujur:

1. **Isi `pentest.scope`** (lihat di bawah): memberi model otorisasi yang benar untuk aset milikmu.
2. **Pakai model yang mengizinkan uji keamanan resmi** kalau model sekarang tetap menolak.

## Fitur baru: scope uji keamanan resmi (`pentest.scope`)

- **Lokasi:** `crates/clite-core/src/pentest.rs`; disuntik ke prompt di
  `crates/clite-agent/src/prompt.rs`, ke reviewer di `crates/clite-agent/src/reviewer.rs`.
- **Apa yang dilakukan:** saat aktif (`enabled: true` + minimal satu target), menambahkan satu
  pernyataan jujur ke system prompt bahwa target terdaftar milik pengguna dan pengujiannya
  diizinkan, lalu meminta agen tetap di dalam scope dan menolak/ bertanya untuk apa pun di luarnya.
- **Yang TIDAK dilakukan:** tidak menyamar, tidak menyembunyikan apa pun, tidak menyuruh model
  mengabaikan pengaman atau filternya. Itu batas yang disengaja.
- **Bawaan:** nonaktif.
- **Cara pakai:** `/pentest` di sesi, atau `clite-rust pentest` di command line. Rinciannya di
  `docs/konfigurasi.md` bagian "Scope uji keamanan (pentest)".
