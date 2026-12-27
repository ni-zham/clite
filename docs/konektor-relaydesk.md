# Konektor RelayDesk

RelayDesk adalah program terpisah (Go, proprietary) untuk melihat dan mengendalikan PC lain:
gateway di satu mesin, connector di tiap PC tujuan. Gateway-nya adalah MCP server. Crate
`clite-relaydesk` adalah lapisan tipis di atas MCP client `clite-ext`: ia tidak memuat kode
RelayDesk, hanya tabel izin per tool, catatan lease, dan jalur gambar screenshot ke model.

Rancangan lengkap dan alasan keputusannya ada di `docs/rancangan/relaydesk.md` (branch
`rancangan-relaydesk`).

## Mati secara bawaan, dua kali

1. **Saat build.** Crate ini hanya ikut dengan cargo feature `relaydesk`:

   ```bash
   cargo build --release -p clite-cli --features relaydesk
   ```

   Tanpa feature itu, binary `clite-rust` sama persis dengan sebelumnya: tidak ada tool
   `relaydesk_*`, tidak ada perintah `clite-rust relaydesk`.

2. **Saat jalan.** Dengan feature menyala pun, model baru melihat tool-nya bila toolset
   `relaydesk` ada di `toolsets` dan `relaydesk.gateway` diisi.

## Config

```yaml
toolsets: [clite-cli, relaydesk]

relaydesk:
  gateway: http://10.20.0.10:8787   # http:// hanya untuk alamat privat (WireGuard, Tailscale, LAN, loopback)
  transport: http                   # http (POST ke <gateway>/mcp) atau stdio (bridge)
  bridge_command: ""                # path binary relaydesk, untuk transport: stdio
  token_env: RELAYDESK_AGENT_TOKEN  # nama variabel di ~/.clite-rust/.env
  devices: []                       # kosong: semua PC yang diizinkan gateway; atau daftar ID PC
  timeout: 60                       # detik per aksi; system_exec boleh minta sampai 300
  release_on_idle: true             # lepas lease saat giliran selesai atau dibatalkan
  allow_remote: false               # sesi dari Telegram/Discord/... boleh mengambil alih PC?
```

Token agent dibuat di dashboard RelayDesk dan ditaruh di `~/.clite-rust/.env`:

```
RELAYDESK_AGENT_TOKEN=...
```

Kunci `relaydesk.token` ditolak: token tidak pernah ditulis di `config.yaml`. Nilainya diredaksi
dari semua yang dibaca model. Alamat `http://` ke alamat publik ditolak, karena token ikut di
setiap permintaan; pakai `https://` atau rute WireGuard/Tailscale.

Transport `stdio` menjalankan `<bridge_command> mcp --gateway <gateway>` (ditambah
`--wireguard-http` untuk alamat `http://`) dengan token di environment `RELAYDESK_AGENT_TOKEN`.

## Tool

Satu tool untuk setiap tool gateway, bernama `relaydesk_<nama>`, plus `relaydesk_call` untuk tool
dari rilis RelayDesk yang lebih baru yang belum dikenal C-lite.

| Tool | Izin |
| --- | --- |
| `relaydesk_devices_list` | jalan, tanpa lease |
| `relaydesk_session_acquire` | **ditanya sekali per takeover**, juga di mode auto (bukan reviewer). Jawaban "sesi" berlaku untuk takeover berikutnya di sesi itu |
| `relaydesk_session_release` | jalan |
| `relaydesk_system_info`, `relaydesk_desktop_screenshot`, `relaydesk_files_list`, `relaydesk_files_read` | jalan, di bawah lease yang disetujui |
| `relaydesk_desktop_click/move/scroll/type/key`, `relaydesk_browser_open` | jalan setelah takeover disetujui, seperti tool `computer` (kunci `relaydesk_input`, `relaydesk_browser`) |
| `relaydesk_system_exec` | jalan, kecuali perintahnya merusak data atau menyentuh pengaturan dan kredensial C-lite: **ditanya setiap kali, juga di mode auto, tidak pernah diingat** |
| `relaydesk_system_exec` di PC Windows | ditanya (`relaydesk_exec_windows`), karena pembaca shell tidak bisa membaca PowerShell |
| `relaydesk_system_exec_root` | **ditanya setiap kali**, juga di mode auto, tidak pernah diingat |
| `relaydesk_files_write` | file baru jalan (`relaydesk_file_write`); `overwrite: true` atau file pengaturan C-lite: **ditanya setiap kali** |
| `relaydesk_call` | **ditanya** (`relaydesk_unknown_<tool>`), juga di mode auto |

Aturan yang lain tetap:

- Plan mode dan giliran tanpa pengawas (`batch`, `cron`, `api`, `webhook`): hanya tool yang
  membaca. Takeover ditolak.
- Sesi dari aplikasi chat tidak boleh mengambil alih PC kecuali `relaydesk.allow_remote: true`.
- `approvals.also_ask: [relaydesk_input, relaydesk_browser, relaydesk_file_write]` membuat
  semuanya ditanya.
- Bypass (`--dangerously-skip-approvals`) melewati semua pertanyaan; izin di gateway (preset token
  agent, saklar root di PC) tetap berlaku sebagai lapisan kedua.
- Takeover satu sesi tidak berlaku untuk sesi lain, walaupun token agent-nya sama.

### Screenshot dan frame

`relaydesk_desktop_screenshot` mengirim gambar layar ke model lewat jalur gambar MCP (sama
dengan tool `computer`). `frame_id` screenshot terakhir disimpan per PC dan dipakai sekali oleh
input berikutnya yang tidak menyebut `frame_id` sendiri.

### Lease

- Koneksi ke gateway baru dibuka saat tool `relaydesk_*` pertama dipanggil.
- Lease dilepas saat giliran selesai, gagal, atau dibatalkan (kecuali `release_on_idle: false`),
  dan saat `clite-rust` keluar. Bila pelepasan gagal, lease habis sendiri di gateway setelah
  5 menit tanpa aksi.
- Pause/Stop dari operator di PC, lease yang habis, atau PC yang dicabut dijelaskan ke model
  dengan kalimat jelas, dan lease dilupakan: takeover berikutnya ditanya lagi.
- Aksi yang timeout atau putus diberi catatan: aksinya mungkin sudah terjadi, ambil screenshot
  dulu, jangan diulang begitu saja.

## Perintah

```bash
clite-rust relaydesk doctor    # config, token, gateway, daftar tool vs tabel izin, PC (tidak mengubah apa pun)
clite-rust relaydesk devices   # daftar PC, tanpa mengambil lease
clite-rust relaydesk install local        # pasang di mesin ini
clite-rust relaydesk install pc-kantor    # pasang di mesin dari hosts:
clite-rust relaydesk install vps-1 --address 10.20.0.30 --user deploy --key ~/.ssh/id_ed25519
```

## Memasang RelayDesk ke PC

Tool `relaydesk_install` (untuk model) dan `clite-rust relaydesk install` (untuk Bos) memasang
connector RelayDesk ke sebuah PC, memasangkannya (pairing) ke gateway, dan memberi C-lite token
untuk PC itu. Sasarannya mesin ini (`local`) atau mesin dari `hosts:` (lihat
[host-jarak-jauh.md](host-jarak-jauh.md)): SSH untuk Linux, WinRM atau OpenSSH untuk Windows.
Tool `relaydesk_install` ikut toolset `relaydesk`, jadi untuk PC pertama (sebelum toolset itu
menyala) pakai perintah `clite-rust relaydesk install`.

Yang dibutuhkan dulu:

- `relaydesk.gateway` sudah diisi, dan gateway-nya sudah berjalan. Memasang gateway sendiri
  belum diotomatiskan.
- Admin token gateway di `.env` C-lite sebagai `RELAYDESK_ADMIN_TOKEN=...` (nilai yang dipakai
  saat gateway dijalankan). Dipakai hanya untuk membuat kode pairing dan token agent, dan
  diredaksi dari semua yang dibaca model.
- Alamat gateway yang bisa dijangkau PC tujuan. Alamat loopback (`127.0.0.1`) ditolak untuk PC
  lain.

### Langkahnya

1. **Melihat** PC itu tanpa mengubah apa pun: OS, arsitektur, sesi desktop, sudo, RelayDesk yang
   sudah ada, dan pairing yang sudah ada.
2. **Rencana** ditanya sekali per pemasangan (`relaydesk_install`), juga di mode auto, tidak
   pernah diingat.
3. **Unduh dan cek.** File rilis yang dipin diunduh di mesin ini dan dicocokkan dengan
   `SHA256SUMS` rilis yang sama. File yang tidak cocok tidak dikirim. Setelah dikirim, file
   dicek lagi di PC tujuan sebelum dijalankan; bila berbeda, file itu dihapus di sana.
   `SHA256SUMS` dari rilis yang sama membuktikan file utuh, bukan siapa penerbitnya.
4. **Pasang.**
   - Linux dengan apt dan sudo tanpa password: paket DEB lewat `sudo -n apt-get install`
     (root: **selalu ditanya**). C-lite tidak mengetik password sudo.
   - Linux lain, atau `--method portable`: binary di `~/.local/bin/relaydesk`, tanpa root.
   - Windows x64: `relaydesk.exe` di `%LOCALAPPDATA%\RelayDesk`, tanpa hak administrator.
   - Menimpa RelayDesk yang sudah terpasang, entri autostart, atau shortcut Startup **selalu
     ditanya**. Binary yang sama persis dibiarkan.
5. **Pairing.** Kode sekali pakai dibuat lewat admin API gateway dan diberikan ke `relaydesk pair`
   lewat stdin, tidak pernah di argumen perintah. PC yang sudah dipasangkan tetap memakai
   pairing-nya.
6. **Autostart dan start.** Linux: `~/.config/autostart/relaydesk.desktop`. Windows: shortcut di
   folder Startup. Bila user sedang login di desktop PC itu, connector juga dijalankan sekarang
   (Linux lewat `systemd-run --user`, Windows lewat scheduled task interaktif sekali jalan).
   Bila tidak bisa, connector jalan saat login berikutnya.
7. **Daftar ke C-lite.** Token agent dibuat untuk PC itu (tanpa `system_exec_root` kecuali
   `relaydesk.install.tools` menyebutnya), disimpan di `.env`, dan `relaydesk` ditambahkan ke
   `toolsets`. Ini pengaturan C-lite sendiri: **selalu ditanya**, juga di mode auto. Bila C-lite
   sudah punya token, token baru dibuat untuk PC lama dan PC baru, lalu token lama dicabut.

Setelah itu tetap ada yang hanya bisa dilakukan orang di PC tujuan: connector mulai dalam
keadaan Pause (tekan Resume di window RelayDesk), dan di GNOME Wayland dialog berbagi layar harus
disetujui di PC itu. Takeover pertama tetap ditanya sekali seperti biasa.

### Yang ditolak dengan alasan jelas

- macOS, ARM, dan 32-bit: RelayDesk belum punya connector-nya. Tidak ada yang dipasang.
- Host tanpa desktop (server, VM tanpa GUI, Windows Server Core): tidak ada yang dipasang. C-lite
  menawarkan mendaftarkannya ke `hosts:` untuk kendali lewat shell (`register_host` /
  `--register-host`, ditanya karena mengubah `config.yaml`).
- Plan mode, giliran tanpa pengawas, dan sesi dari aplikasi chat (kecuali
  `relaydesk.allow_remote: true`).

### Kredensial

- Tidak ada password yang lewat chat. Tool menolak argumen `password`, `token`, dan sejenisnya.
- SSH memakai kunci (`key:` berisi path). SSH dengan password belum didukung.
- Windows lewat WinRM: password dari environment, keyring OS (`clite-rust hosts login <nama>`),
  atau, di `clite-rust relaydesk install`, diketik tanpa echo dan hanya ditahan di memori proses
  itu. Tidak pernah ditulis ke `config.yaml`, `.env`, log, memori, atau repo.
- Admin token, kode pairing, dan token agent diredaksi dari semua yang dibaca model.

## Batas platform (dari RelayDesk, bukan dari C-lite)

- Connector RelayDesk hanya untuk **Linux amd64** dan **Windows x64**. macOS dan ARM belum ada.
- Host tanpa sesi desktop (server, VM tanpa GUI) tidak bisa dikendalikan layarnya. Pakai tool
  `terminal` dengan argumen `host` lewat SSH untuk host seperti itu.
- Di **GNOME Wayland**, dialog persetujuan portal harus diklik orang di depan PC tujuan.
- Connector mulai dalam keadaan Pause; Resume dilakukan di PC itu.

## Yang belum diuji

Semua tes berjalan terhadap gateway tiruan yang meniru `/mcp` dan admin API RelayDesk
`v0.1.0-preview.3` (protokol `2025-03-26`, token bearer, lease, blok gambar, teks error gateway,
`/admin/pair`, `/admin/agent`, `/admin/list`, `/admin/revoke`), dan PC tiruan yang menjawab
setiap skrip pemasangan. Gateway, connector, dan bridge RelayDesk yang asli belum dicoba bersama
C-lite. Skrip pemasangan belum dijalankan di Ubuntu, GNOME Wayland, atau Windows asli; yang
paling belum pasti adalah menyalakan connector di sesi desktop dari jauh (`systemd-run --user`,
scheduled task interaktif) dan kecepatan kirim file besar lewat WinRM.
