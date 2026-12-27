# Rancangan: RelayDesk sebagai modul opsional

Status: **rancangan**, belum dibangun. Tidak ada kode C-lite yang berubah karena dokumen ini.

Dokumen ini menjawab satu pertanyaan: bagaimana C-lite memakai RelayDesk untuk melihat dan
mengendalikan PC lain (Windows, Linux X11, GNOME Wayland) tanpa memasukkan kerumitan desktop
RelayDesk ke inti C-lite.

## Ringkasan keputusan

1. **RelayDesk tetap proyek terpisah.** C-lite tidak memuat satu baris pun kode RelayDesk.
   Sambungannya lewat MCP: gateway RelayDesk sudah menjadi MCP server (`/mcp`, Streamable HTTP)
   dan punya bridge stdio, dan C-lite sudah punya MCP client penuh di `clite-ext`.
2. **Di sisi C-lite ada satu crate tipis, `clite-relaydesk`**, di balik cargo feature `relaydesk`
   dan toolset `relaydesk` yang mati secara bawaan. Isinya bukan kemampuan desktop, melainkan:
   tabel izin per tool RelayDesk, siklus lease, gambar screenshot ke model, dan `relaydesk doctor`.
3. **Izin tetap milik C-lite.** Setiap aksi yang mengambil alih PC lewat gerbang izin
   `clite-tools` yang sama dengan tool `terminal` dan `computer`. Izin di gateway RelayDesk
   adalah lapisan kedua, bukan pengganti.
4. **Dua rilis tidak saling mengunci.** Kontraknya hanya nama tool, skema, dan versi protokol
   MCP. Tool baru dari RelayDesk yang belum dikenal C-lite selalu ditanyakan (gagal tertutup).
5. **C-lite bisa memasang RelayDesk sendiri** ke host-nya sendiri atau ke host lain lewat SSH
   (Linux) atau kredensial Windows. Kredensial tidak lewat chat dan tidak disimpan sebagai teks
   biasa. Lihat [Memasang RelayDesk ke host tujuan](#memasang-relaydesk-ke-host-tujuan).

## Yang ditemukan saat meninjau kedua repo

### RelayDesk

Dibaca dari `firefuck/connector-for-agent` (publik), cabang `ccr-2e328d98-9pbxx2` yang memuat
rilis `v0.1.0-preview.3` (22 Des). `main` masih di 12 Nov dan jauh tertinggal.

| Hal | Isi |
| --- | --- |
| Bahasa | **Go** (module `relaydesk`, Go 1.24), plus helper Python untuk portal GNOME Wayland. Bukan Rust |
| Bentuk | Satu binary: gateway, connector, admin CLI, bridge MCP stdio. Dashboard web di gateway |
| Arah koneksi | Agent → gateway lewat MCP; connector di tiap PC polling keluar ke gateway |
| MCP | Protokol `2025-03-26`, respons JSON stateless, tanpa SSE GET (GET `/mcp` dijawab 405) |
| Token | Empat jenis: admin, kode pairing, token perangkat, token agent. Agent memakai token agent |
| Lease | Satu PC satu lease agent dan satu aksi berjalan. Lease 5 menit, diperpanjang tiap aksi |
| Tool | 16: `devices_list`, `session_acquire`, `session_release`, `system_info`, `desktop_screenshot`, `desktop_move`, `desktop_click`, `desktop_scroll`, `desktop_type`, `desktop_key`, `browser_open`, `system_exec`, `system_exec_root`, `files_read`, `files_write`, `files_list` |
| Screenshot | Dikirim sebagai blok `image` (`image/png`) plus `frame_id` yang berlaku 30 detik dan dipakai sekali oleh input berikutnya |
| Kontrol lokal | Operator di PC bisa Pause/Resume/Stop; root harus dinyalakan operator di PC |
| Lisensi | **Proprietary**. C-lite berlisensi MIT dan repo-nya publik |

### C-lite

| Bagian | Isi | Artinya untuk RelayDesk |
| --- | --- | --- |
| `clite-ext` MCP client | stdio dan HTTP, body `application/json` maupun SSE, tanpa GET terpisah | Sudah cocok dengan gateway RelayDesk |
| Tool MCP | Dinamai `mcp_<server>_<tool>`, `read_only` false untuk tool panggilan | Plan mode sudah menolaknya |
| `call_tool_for` di `clite-ext/src/mcp/client.rs` | Meneruskan panggilan langsung ke server, **tanpa lewat gerbang izin** | Di mode normal, `system_exec_root` akan jalan tanpa ditanya |
| Blok konten MCP | Selain `text` diganti `[image content omitted]` | Screenshot RelayDesk tidak pernah sampai ke model, padahal alurnya wajib screenshot sebelum tiap input |
| Gerbang izin `clite-tools/src/gate` | `check_command` (pembaca shell), `check_tool_action`, `check_input_action` (input layar: mode auto tidak menyerahkan ke reviewer) | Bisa dipakai ulang apa adanya |
| `clite-computer` | Layar mesin ini, di balik feature `computer`, butuh xcap/enigo dan library sistem | Bukan tempat RelayDesk. Satu untuk mesin ini, satu untuk PC lain |
| ARTEX | Dua jalur: daftarkan MCP server-nya, atau toolset Rust tipis `artex` | Pola yang sama diikuti di sini |

Dua temuan di baris `call_tool_for` dan blok konten adalah alasan utama kenapa cukup
mendaftarkan RelayDesk sebagai MCP server biasa (seperti ARTEX) **belum aman dan belum berguna**.

## Bentuk integrasi

### Pilihan yang ditimbang

| Pilihan | Kelebihan | Kekurangan |
| --- | --- | --- |
| A. Crate RelayDesk di workspace C-lite | Satu binary | RelayDesk Go, bukan Rust: berarti menulis ulang atau cgo. Membawa GTK, WinForms, portal Wayland, sudoers ke repo C-lite. Kode proprietary masuk repo MIT publik |
| B. Daftarkan saja di `mcp_servers` | Nol kode, sudah jalan hari ini | Tanpa gerbang izin, screenshot hilang, nama tool panjang, lease tidak dilepas saat giliran dibatalkan |
| C. Plugin C-lite (`clite-ext/plugins`) | Bisa dipasang terpisah | Plugin bekerja lewat bus hook, bukan sebagai tool dengan gerbang izin sendiri. Tetap butuh perbaikan di MCP client |
| **D. MCP + crate tipis `clite-relaydesk` di balik feature** | Kode dan lisensi tetap terpisah, inti tetap ramping, izin tetap di C-lite | Satu crate kecil untuk dirawat, dan perlu dua perbaikan umum di MCP client |

**Rekomendasi: D.** RelayDesk sudah menyelesaikan bagian sulitnya (capture, input, portal,
consent lokal, lease) di sisi PC tujuan. Yang belum ada di C-lite hanya lapisan kebijakan di atas
MCP. Lapisan itu murni Rust tanpa dependensi sistem, jadi cocok jadi crate kecil yang bisa
dimatikan.

### Kenapa crate sendiri, bukan masuk `clite-tools`

- Tabel izin RelayDesk berubah mengikuti rilis RelayDesk, bukan rilis inti C-lite. Di crate
  sendiri, perubahannya tidak menyentuh `clite-tools`.
- Build tanpa RelayDesk (`--no-default-features` atau tanpa feature `relaydesk`) benar-benar
  tidak memuat namanya.

### Letak di peta crate

```
clite-cli --(feature relaydesk)--> clite-relaydesk
                                       |
                    +------------------+------------------+
                    |                  |                  |
               clite-ext (MCP)   clite-tools (gerbang)   clite-core
```

`clite-relaydesk` tidak membawa dependensi baru: `reqwest`, `serde`, `tokio` sudah ada di
workspace. Feature `relaydesk` di `clite-cli` boleh **nyala secara bawaan** karena tidak
menambah library sistem apa pun; yang mematikan fiturnya untuk pengguna adalah toolset di config.
Ini berbeda dari `computer`, yang mati secara bawaan karena butuh library display.

## Batas platform

| Ada di RelayDesk (PC tujuan) | Ada di C-lite |
| --- | --- |
| Capture layar X11, portal GNOME Wayland + PipeWire, Windows | Tidak ada kode capture |
| Input mouse dan keyboard, takeover saat PC disentuh | Tidak ada kode input |
| Window GTK/WinForms, menu terminal, Pause/Resume/Stop | Tidak ada UI desktop |
| sudoers, `system_exec_root`, installer, EXE, DEB | Tidak ada |
| Consent lokal dan izin per agent di dashboard | Gerbang izin C-lite sebelum panggilan dikirim |

Akibatnya:

- C-lite tetap dibangun di Linux, Windows, macOS, dan Termux tanpa ubahan, dengan atau tanpa
  feature `relaydesk`. CI tidak butuh Go, GTK, atau display.
- Masalah Wayland atau Windows di RelayDesk diperbaiki dan dirilis di RelayDesk saja.
- Model melihat dua hal yang jelas berbeda: `computer` untuk mesin tempat C-lite berjalan,
  `relaydesk_*` untuk PC lain. Keduanya tidak digabung.

## Antarmuka

### Config

```yaml
toolsets: [clite-cli, relaydesk]

relaydesk:
  # Alamat gateway, lewat WireGuard atau Tailscale. http:// hanya diterima untuk alamat privat.
  gateway: http://10.20.0.10:8787
  transport: http            # http (ke /mcp) atau stdio (bridge)
  bridge_command: ""         # path binary relaydesk untuk transport stdio
  token_env: RELAYDESK_AGENT_TOKEN   # nama variabel di ~/.clite-rust/.env
  devices: []                # kosong: semua yang diizinkan gateway; atau daftar ID PC
  timeout: 60                # detik per aksi; system_exec boleh minta sampai 300
  release_on_idle: true      # lepas lease saat giliran selesai atau dibatalkan
  allow_remote: false        # sesi dari Telegram/Discord/... boleh mengambil alih PC?
```

Token tidak pernah ditulis di `config.yaml`, sama seperti ARTEX dan A2A. Nilainya diredaksi dari
apa yang dibaca model.

Jalur B (blok `mcp_servers.relaydesk` biasa) tetap bisa dipakai; dokumen panduan nanti
memperingatkan bahwa jalur itu tidak lewat gerbang izin sampai fase 1 selesai.

### Tool yang dilihat model

Nama dibuat bersih, tanpa prefiks `mcp_relaydesk_`: `relaydesk_devices_list`,
`relaydesk_session_acquire`, `relaydesk_desktop_screenshot`, dan seterusnya, satu untuk setiap
tool yang diumumkan gateway. Skemanya diambil dari `tools/list` gateway, bukan disalin ke C-lite,
sehingga perubahan skema di RelayDesk tidak perlu rilis C-lite. Petunjuk alur dari gateway
(`instructions` di `initialize`) ditambahkan ke deskripsi toolset.

Yang dikerjakan pembungkus di luar meneruskan panggilan:

- Screenshot diteruskan ke model sebagai gambar, lewat jalur gambar yang sama dengan tool
  `computer`. `frame_id` terakhir per PC disimpan dan diisikan ke input berikutnya bila model
  tidak menyertakannya.
- Hasil yang timeout atau putus diberi catatan untuk model: aksinya mungkin sudah terjadi, ambil
  screenshot dulu, jangan ulangi begitu saja (sesuai peringatan RelayDesk sendiri).
- Lease yang dibatalkan dari PC (Pause/Stop operator, revoke) dijelaskan ke model dengan kalimat
  yang jelas, bukan kode error mentah.

### Izin per tool

**Keputusan (Bos, 27 Des): tanya sekali di awal.** Pengguna ditanya satu kali saat C-lite
mengambil alih sebuah PC (`session_acquire`). Selama lease itu dipegang, klik, ketikan, scroll,
buka browser, dan tulis file baru jalan tanpa ditanya, sama seperti tool `computer`. Takeover
berikutnya (PC lain, atau PC yang sama setelah lease dilepas atau dibatalkan operator) ditanya
lagi, kecuali pengguna menjawab "sesi" pada pertanyaan pertama.

Persetujuan takeover tidak membuka semuanya. Yang tetap ditanya di dalam takeover yang sudah
disetujui:

- **Pengaturan dan kredensial C-lite sendiri: setiap kali**, juga di mode auto, tidak pernah
  diingat. Pendeteksi `self_access` di gerbang membaca teks `system_exec` dan path `files_write`
  ke PC tujuan seperti perintah lokal, karena PC tujuan bisa saja menjalankan C-lite juga
  (misalnya `~/.clite-rust/config.yaml`, `.env`, binary `clite-rust`). Klik dan ketikan di
  layar tidak bisa dibaca isinya, jadi batas ini hanya berlaku untuk perintah dan file.
- **Perintah yang merusak data, `system_exec_root`, dan menimpa file** (keputusan Bos, 27 Des:
  tetap ditanya). Persetujuan takeover tidak membebaskan ketiganya. Perintah destruktif memakai
  pola yang sama dengan tool `terminal` dan aturan `approvals.ask: destructive` yang sudah
  berlaku; `system_exec_root` ditanya setiap kali dan tidak pernah diingat.

Kunci izin baru mengikuti cara `computer_input` dan `artex` di `OPTIONAL_KEYS`.

| Tool | Gerbang | Kunci | Dengan `approvals.ask: destructive` |
| --- | --- | --- | --- |
| `devices_list`, `system_info`, `desktop_screenshot`, `files_list`, `files_read` | baca | - | jalan |
| `session_acquire` | `check_tool_action`; di mode auto tetap ke pengguna, bukan reviewer | `relaydesk_takeover` | **ditanya sekali per takeover**, boleh diingat untuk sesi |
| `session_release` | - | - | jalan |
| `desktop_move/click/scroll/type/key` | `check_input_action` | `relaydesk_input` | jalan setelah lease disetujui; mode auto tidak pernah menyerahkan ke reviewer |
| `browser_open` | `check_tool_action` | `relaydesk_browser` | jalan |
| `system_exec` | `check_command` pada teks perintah | kunci pola shell yang cocok | jalan, kecuali pola destruktif atau pengaturan C-lite (sama dengan tool `terminal`). Untuk PC Windows (PowerShell) yang tidak bisa dibaca pembaca shell: ditanya |
| `system_exec_root` | `check_tool_action`, strict | `relaydesk_root` | **selalu ditanya**, juga di mode auto, tidak pernah diingat |
| `files_write` | `check_tool_action` dan cek path `self_access` | `relaydesk_file_write`, atau `relaydesk_file_overwrite` bila menimpa | tulis baru jalan; menimpa ditanya; file pengaturan C-lite selalu ditanya |
| tool lain yang belum dikenal | `check_tool_action` | `relaydesk_unknown` | **ditanya** |

Aturan yang sudah ada tetap berlaku tanpa ubahan:

- Plan mode: hanya baris "baca" yang jalan.
- Giliran tanpa pengawas (`batch`, `cron`, `api`, `webhook`, tugas A2A masuk): selain baca,
  ditolak, karena tidak ada yang bisa ditanya.
- Sesi dari aplikasi chat tidak boleh mengambil alih PC kecuali `relaydesk.allow_remote: true`,
  sama seperti `computer.allow_remote`.
- `approvals.also_ask` bisa menambahkan `relaydesk_input`, `relaydesk_browser`, dan
  `relaydesk_file_write` untuk yang ingin semuanya ditanya.
- Bypass hanya lewat flag start `--dangerously-skip-approvals`, dan `relaydesk_root` tetap
  mengikuti kebijakan gateway dan saklar root di PC.

### Siklus hidup

1. **Sambung malas.** Belum ada koneksi sampai tool `relaydesk_*` pertama dipanggil. Lalu
   `initialize`, `tools/list`, dan cek versi protokol.
2. **Ambil lease.** Model memanggil `relaydesk_devices_list` lalu `relaydesk_session_acquire`.
   Di sinilah pengguna ditanya ("Ambil alih PC-kantor?").
3. **Kerja.** Screenshot, input, screenshot lagi. Setiap aksi memperpanjang lease di gateway.
4. **Lepas.** `clite-relaydesk` mencatat lease yang dipegang sesi ini dan memanggil
   `session_release` saat giliran selesai (bila `release_on_idle`), saat giliran dibatalkan,
   `/new`, dan saat C-lite keluar. Bila pelepasan gagal, lease tetap habis sendiri di gateway
   setelah 5 menit tanpa aksi.
5. **Operator menyela.** Pause/Stop di PC membatalkan lease. C-lite tidak mengambil ulang lease
   tanpa persetujuan baru.

### Perintah

- `clite-rust relaydesk doctor`: token ada di `.env`, gateway terjangkau, alamat `http://`
  memang privat, `initialize` berhasil, versi protokol, daftar tool dibandingkan dengan tabel
  izin (tool baru dan tool hilang disebut), PC yang online.
- `clite-rust relaydesk devices`: daftar PC dan kemampuannya, tanpa mengambil lease.

## Memasang RelayDesk ke host tujuan

Permintaan Bos (27 Des): saat disuruh "pasang RelayDesk", C-lite memasang RelayDesk dan computer
use di host tujuan, baik host yang menjalankan C-lite sendiri maupun host lain. Untuk host lain,
Bos memberi kredensial SSH atau kredensial Windows.

### Batas yang datang dari RelayDesk

Ini bukan pilihan C-lite, tapi cara RelayDesk bekerja hari ini (preview 3):

- **Platform:** connector hanya untuk Linux amd64 (DEB untuk Debian/Ubuntu, binary portable
  untuk distro lain) dan Windows x64. **macOS dan ARM belum didukung RelayDesk**, jadi C-lite
  menolaknya dengan pesan jelas, bukan mencoba.
- **Butuh sesi desktop.** Connector berjalan sebagai user desktop yang sedang login, bukan
  service. Host tanpa desktop (misalnya server Debian tanpa GUI) tidak bisa dikendalikan layarnya;
  untuk host seperti itu lihat [Host tanpa desktop](#host-tanpa-desktop).
- **Mulai dalam keadaan Pause.** Resume dilakukan dari window lokal atau menu terminal di PC itu.
  Di GNOME Wayland, dialog persetujuan portal juga harus diklik orang di depan PC. Jadi pemasangan
  dari jauh bisa sampai "terpasang, sudah pairing, autostart menyala", tapi **langkah terakhir
  selalu butuh orang di PC tujuan**. Ini batas keamanan RelayDesk dan dibiarkan apa adanya.
- **Pairing** memakai kode sekali pakai (10 menit) yang dibuat lewat admin API gateway, sehingga
  C-lite butuh admin token gateway untuk memasang tanpa membuka dashboard.

### Dua sasaran

| Sasaran | Computer use | RelayDesk |
| --- | --- | --- |
| Host C-lite sendiri | Tool `computer` bawaan C-lite (`tools.computer.enabled: true`, butuh build dengan feature `computer`). Bila binary yang terpasang tidak punya feature itu, C-lite mengatakannya, tidak membangun ulang diam-diam | Opsional. Berguna bila tool `computer` tidak mendukung layar itu (GNOME Wayland, yang hanya bisa lewat portal) atau bila agen lain juga perlu menjangkau host ini |
| Host lain | Connector RelayDesk itulah computer use di host itu. C-lite sendiri tidak dipasang di sana | Connector dipasang lewat SSH (Linux) atau lewat SSH/WinRM (Windows) |
| Host tanpa desktop | Tidak ada; tidak perlu | Tidak dipasang. Kendali lewat shell saja, lihat di bawah |

### Host tanpa desktop

Disetujui Bos (27 Des): host tanpa desktop (server, VM, VPS) dikendalikan lewat command line
saja, **tanpa RelayDesk dan tanpa kendali layar**.

- **Cara masuk:** SSH untuk Linux; OpenSSH Server atau WinRM untuk Windows (WinRM belum ada di
  C-lite, lihat pertanyaan terbuka 9).
- **Alat yang dipakai sudah ada di C-lite:** inventaris `hosts` (nama, alamat, user, path kunci,
  tanpa rahasia) dan argumen `host` di tool `terminal`, yang menjalankan perintah lewat satu
  koneksi SSH bersama. Baca dan tulis file di host itu lewat koneksi yang sama. Tool file bawaan
  belum punya argumen `host`; menambahkannya adalah perluasan kecil bila nanti terasa perlu.
- **Cakupannya** hampir semua kerja server: deploy, service (`systemctl`), config, log, paket,
  container.
- **Izin sama:** gerbang tool `terminal` tetap berlaku di host itu. Perintah yang merusak data,
  root (`sudo`), dan menimpa file selalu ditanya; pengaturan C-lite sendiri selalu ditanya, juga
  di mode auto. Tidak ada "takeover" di sini, jadi tidak ada persetujuan takeover.
- **Kredensial** mengikuti bagian [Kredensial](#kredensial) di bawah: kunci SSH lewat path,
  password hanya lewat kolom rahasia dan tidak disimpan sebagai teks biasa.
- **`relaydesk_install` ke host seperti ini** tidak memasang apa-apa. C-lite mendeteksi tidak ada
  sesi desktop, mengatakannya, dan menawarkan mendaftarkan host itu ke `hosts` saja.
- **Nanti, kalau benar butuh GUI di server:** jalur berat berupa layar virtual (Xvfb) dan VNC,
  lalu connector RelayDesk atau tool `computer` di layar virtual itu. Tidak dirancang sekarang.

### Alur `relaydesk_install`

Satu tool untuk model (`relaydesk_install`, argumen: nama host atau `local`) dan satu perintah
yang sama untuk Bos (`clite-rust relaydesk install <host|local>`).

1. **Rencana dulu.** C-lite mendeteksi OS dan arsitektur (`uname -sm` lewat SSH, atau PowerShell
   di Windows), mengecek gateway, lalu menampilkan rencana: host, OS, apa yang dipasang, perlu
   sudo atau tidak, preset izin token agent. Persetujuan `relaydesk_install` ditanya di sini,
   sekali per pemasangan.
2. **Gateway.** Bila `relaydesk.gateway` belum ada, C-lite menanyakan host mana yang menjalankan
   gateway (Docker Compose atau unit systemd, sesuai README RelayDesk). Admin token dibuat di
   host gateway dan disimpan di `.env` C-lite sebagai `RELAYDESK_ADMIN_TOKEN`.
3. **Unduh dan cek.** C-lite mengunduh aset rilis RelayDesk versi yang dipin di config, mencocokkan
   SHA-256 dengan `SHA256SUMS` rilis yang sama, lalu **mengirim file yang sudah dicek** ke host
   tujuan (scp/sftp). Tidak ada `curl | sh` di host tujuan. Checksum dari rilis yang sama hanya
   membuktikan unduhan utuh, bukan penerbitnya; ini dicatat di panduan.
4. **Pasang.**
   - Linux Debian/Ubuntu: `apt install ./relaydesk_<versi>_amd64.deb` (butuh sudo), atau binary
     portable di `~/.local/bin` tanpa sudo bila Bos memilihnya.
   - Linux lain: binary portable; dependensi GUI harus sudah ada, dan C-lite melaporkan yang kurang
     dari `relaydesk doctor --json` di host itu.
   - Windows: binary ke `%LocalAppData%\RelayDesk` tanpa hak admin, lalu `install-windows.ps1
     -Persistent` untuk shortcut startup.
5. **Pairing.** C-lite membuat kode lewat `admin --op pair --name <host>` dan menjalankan
   `relaydesk pair` di host tujuan dengan kode di environment `RELAYDESK_PAIR_CODE`, bukan di
   argumen (supaya tidak masuk riwayat shell atau daftar proses).
6. **Autostart dan start.** Linux: `autostart-linux.sh enable`, lalu connector dijalankan di sesi
   desktop user yang sedang login bila ada. Windows: connector jalan saat logon berikutnya (shortcut
   startup), atau lewat scheduled task interaktif bila user sedang login. Cara menyalakan connector
   di sesi desktop dari koneksi SSH belum diuji di kedua OS; lihat pertanyaan terbuka.
7. **Token agent dan daftar.** C-lite membuat token agent untuk dirinya (`admin --op agent`,
   dibatasi ke PC ini, preset dipilih Bos di langkah 1; `system_exec_root` tidak pernah ikut
   kecuali diminta), menyimpannya di `.env`, menulis blok `relaydesk` dan toolset ke
   `config.yaml`, lalu menjalankan `relaydesk doctor`.
8. **Lapor.** "Terpasang di pc-kantor, menunggu Resume di PC itu." Takeover pertama nanti tetap
   ditanya sekali, seperti di bagian izin.

### Izin selama pemasangan

| Langkah | Gerbang |
| --- | --- |
| Rencana pemasangan (langkah 1) | Kunci baru `relaydesk_install`, ditanya sekali per host, tidak diingat |
| `sudo apt install`, `--root`, aturan sudoers | Kelas root: **selalu ditanya** |
| Menimpa file atau config yang sudah ada di host tujuan | Kelas menimpa: **selalu ditanya** |
| Menulis `config.yaml` dan `.env` C-lite (langkah 2 dan 7) | Pengaturan C-lite sendiri: **selalu ditanya**, juga di mode auto |
| Perintah lain lewat SSH | Gerbang tool `terminal` yang sama, termasuk pola destruktif |

Aturan yang sudah diputuskan tetap berlaku di host lain setelah terpasang: takeover ditanya sekali
di awal; perintah merusak, root, dan menimpa file tetap ditanya.

### Kredensial

Kredensial di sini milik infrastruktur Bos sendiri: kunci atau password SSH, user dan password
Windows, password sudo, admin token gateway, token agent, kode pairing.

- **Tidak lewat chat.** Password tidak pernah diketik ke pesan untuk model, karena pesan masuk
  riwayat sesi dan dikirim ke penyedia model. C-lite memintanya lewat kolom rahasia di permukaan
  itu sendiri: input tersembunyi di TUI dan CLI, kolom password di dashboard dan aplikasi desktop.
  Gateway chat (Telegram, Discord, ...) tidak punya kolom seperti itu, jadi dari sana C-lite hanya
  bisa memakai kunci SSH yang sudah ada, atau meminta Bos melanjutkan dari TUI.
- **Kalau tetap terketik di chat:** nilainya langsung didaftarkan ke redaksi
  (`register_credential_value`), tidak diulang di jawaban, dan C-lite menyarankan untuk
  menggantinya.
- **Disimpan di mana.** Kunci SSH disebut lewat path (`key: ~/.ssh/id_ed25519`), seperti `hosts`
  sekarang; isinya tidak pernah dibaca ke config. Password hanya di memori proses selama satu
  pemasangan, lalu dihapus. Menyimpannya di keyring OS (Secret Service, Windows Credential
  Manager, Keychain) hanya bila Bos memilihnya. Token gateway dan agent di `.env` (mode 0600),
  seperti ARTEX dan A2A.
- **Tidak pernah masuk:** `config.yaml`, memori dan vault, database sesi, jurnal, log, pesan A2A,
  screenshot, repo. Redaksi yang sudah ada menutup nilainya di semua yang dibaca model.
- **SSH dengan password.** SSH C-lite hari ini memakai `BatchMode=yes` (kunci saja). Untuk
  password, C-lite memberi password lewat helper askpass dari proses C-lite sendiri untuk satu
  koneksi, bukan lewat `sshpass` atau argumen. Setelah itu C-lite bisa menawarkan memasang kunci
  publiknya di host itu supaya lain kali tanpa password; itu perubahan di host tujuan, jadi
  ditanya.
- **Windows.** Jalur utama OpenSSH Server bawaan Windows 10/11, supaya kodenya sama dengan Linux.
  WinRM hanya bila OpenSSH tidak tersedia; lihat pertanyaan terbuka.
- **Setelah terpasang,** connector memakai token perangkatnya sendiri ke gateway. Kredensial SSH
  atau Windows tidak dibutuhkan lagi untuk mengendalikan PC itu.

## Rilis dan versi

- **Tidak ada dependensi build di antara keduanya.** Tidak ada `Cargo.toml` yang menunjuk ke
  RelayDesk dan tidak ada `go.mod` yang menunjuk ke C-lite.
- **Kontrak = MCP.** Yang dijaga hanya nama tool, skema, dan versi protokol (`2025-03-26` hari
  ini). C-lite membaca `serverInfo.version` saat `initialize` dan hanya memberi peringatan bila
  di bawah versi minimum yang diuji, tidak menolak.
- **Gagal tertutup untuk yang baru.** Tool yang muncul di rilis RelayDesk berikutnya langsung bisa
  dipakai, tapi ditanyakan (`relaydesk_unknown`) sampai C-lite menambahkannya ke tabel izin.
  RelayDesk bisa rilis kapan saja tanpa menunggu C-lite.
- **Tabel kompatibilitas** di panduan C-lite: versi C-lite, versi RelayDesk terakhir yang diuji,
  tool yang dikenal.
- **Tes di CI C-lite** memakai MCP server tiruan yang meniru 16 tool RelayDesk (termasuk blok
  gambar, lease, dan pembatalan dari operator). Uji dengan gateway asli dari rilis RelayDesk
  dijalankan manual, bukan syarat CI.

## Jalur migrasi

| Fase | Isi | Kode |
| --- | --- | --- |
| 0 | Hari ini, tanpa kode: daftarkan gateway di `mcp_servers`, tapi beri C-lite token agent dengan preset **"Lihat layar dan info PC"** saja di dashboard RelayDesk, karena tool MCP belum lewat gerbang izin dan screenshot belum sampai ke model | Tidak ada |
| 1 | Dua perbaikan umum di MCP client `clite-ext`: blok gambar diteruskan ke model; kebijakan izin per server di `mcp_servers.<nama>` sehingga tool MCP bisa lewat gerbang. Berguna juga untuk server MCP lain | `clite-ext`, `clite-tools` |
| 2 | Crate `clite-relaydesk`, feature `relaydesk`, toolset `relaydesk`, config, tabel izin, siklus lease, `relaydesk doctor` dan `relaydesk devices` | Crate baru |
| 2b | `relaydesk_install` dan `clite-rust relaydesk install`: rencana, unduh dan cek, pairing, autostart, token agent, kolom rahasia di TUI/CLI/dashboard, askpass SSH | `clite-relaydesk`, permukaan |
| 3 | MCP server tiruan untuk tes, panduan `docs/panduan/relaydesk.md`, kunci baru di referensi konfigurasi | Tes dan dokumen |
| 4 | Uji manual: gateway asli + PC Ubuntu X11, lalu GNOME Wayland, lalu Windows | Tidak ada |
| 5 | Nanti: penanda lease di status bar TUI, tombol persetujuan takeover di Telegram (jalur operator sudah ada) | Kecil |

Setiap fase bisa berhenti di tempat tanpa merusak yang lain. Fase 1 sudah bernilai sendiri
walaupun RelayDesk tidak pernah disambung.

## Pertanyaan terbuka

1. **Lisensi dan merek.** RelayDesk proprietary, C-lite MIT dan publik. Rancangan ini tidak
   memasukkan kode RelayDesk, tapi panduan C-lite akan menyebut nama RelayDesk dan nama
   tool-nya. Boleh?
2. ~~**Kapan ditanya.**~~ Diputuskan 27 Des: tanya sekali di awal takeover. Lihat
   [Izin per tool](#izin-per-tool).
3. **Dari Telegram.** Apakah sesi dari aplikasi chat boleh mengambil alih PC? Usulan bawaan:
   tidak (`allow_remote: false`).
4. **Tool MCP lain.** Setelah fase 1, apakah tool MCP yang tidak diberi kebijakan tetap jalan
   tanpa ditanya seperti sekarang, atau mulai ditanya? Mengubahnya akan terasa di server MCP yang
   sudah terpasang, termasuk ARTEX.
5. **Cabang acuan RelayDesk.** Rancangan ini mengikuti `ccr-2e328d98-9pbxx2` (preview 3), bukan
   `main`. Ada juga `terminal-menu-takeover-wayland` (22 Des). Mana yang akan jadi `main`?
6. **Daftar PC di C-lite.** Gateway sudah membatasi PC per token agent. Perlu daftar kedua di
   config C-lite (`relaydesk.devices`), atau cukup di gateway?
7. **Daftar host.** Simpan daftar host (nama, alamat, user, OS, path kunci, tanpa rahasia) di
   `hosts` supaya bisa disambung lagi nanti, atau setel dari awal setiap kali?
8. **Menyalakan connector dari jauh.** Cukup "terpasang, jalan saat login berikutnya", atau C-lite
   perlu menyalakannya di sesi desktop yang sedang aktif (lebih rumit, belum diuji di Linux maupun
   Windows)?
9. **Windows: OpenSSH atau WinRM.** Boleh mewajibkan OpenSSH Server di PC Windows tujuan?
10. **Host C-lite sendiri.** Bila tool `computer` sudah bisa, apakah RelayDesk tetap dipasang di
    host itu juga?

## Yang tidak diperiksa

- RelayDesk hanya dibaca dari clone publik, tidak dijalankan. Gateway, connector, dan bridge
  belum dicoba bersama C-lite.
- Isi cabang `terminal-menu-takeover-wayland` tidak ditinjau rinci.
- Format config MCP di Hermes dan perilaku RelayDesk di Windows asli tidak diperiksa (RelayDesk
  sendiri mencatat keduanya belum diuji).
- Script `install.sh`, `install.ps1`, dan `install-windows.ps1` RelayDesk tidak dijalankan; alur
  pemasangan di atas disusun dari README-nya.
- Letak persis pendaftaran toolset `relaydesk` di kode C-lite ditentukan saat membangun fase 2.
