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
```

## Batas platform (dari RelayDesk, bukan dari C-lite)

- Connector RelayDesk hanya untuk **Linux amd64** dan **Windows x64**. macOS dan ARM belum ada.
- Host tanpa sesi desktop (server, VM tanpa GUI) tidak bisa dikendalikan layarnya. Pakai tool
  `terminal` dengan argumen `host` lewat SSH untuk host seperti itu.
- Di **GNOME Wayland**, dialog persetujuan portal harus diklik orang di depan PC tujuan.
- Connector mulai dalam keadaan Pause; Resume dilakukan di PC itu.

## Yang belum diuji

Semua tes berjalan terhadap gateway tiruan yang meniru `/mcp` RelayDesk `v0.1.0-preview.3`
(protokol `2025-03-26`, token bearer, lease, blok gambar, dan teks error gateway). Gateway,
connector, dan bridge RelayDesk yang asli belum dicoba bersama C-lite. Pemasangan RelayDesk ke
host tujuan (`relaydesk_install`) dikerjakan terpisah.
