# Konektor ARTEX

ARTEX adalah platform eksekutor terpisah yang punya MCP server sendiri (`artex-mcp-server`,
transport stdio). clite-rust sudah punya MCP client penuh, jadi menyambungkan ARTEX tidak perlu
kode inti baru: cukup daftarkan `artex-mcp-server` sebagai MCP server di config. Semua tool ARTEX
datang dari servernya; clite-rust hanya meneruskan panggilan.

## Prasyarat

- ARTEX berjalan (lihat dokumentasi ARTEX sendiri).
- Binary `artex-mcp-server` tersedia di `PATH` mesin yang menjalankan clite-rust.
- Alamat ARTEX (`ARTEX_URL`) dan token, dijangkau lewat tailnet/VPN.

## Daftarkan

Lewat CLI:

```bash
clite-rust mcp add artex \
  --command artex-mcp-server \
  --env ARTEX_URL=https://artex.<tailnet-anda>.ts.net \
  --env 'ARTEX_TOKEN=${ARTEX_TOKEN}'
```

Atau tulis langsung di `~/.clite-rust/config.yaml`:

```yaml
mcp_servers:
  artex:
    command: artex-mcp-server
    env:
      ARTEX_URL: https://artex.<tailnet-anda>.ts.net
      ARTEX_TOKEN: ${ARTEX_TOKEN}
    timeout: 60
```

Simpan tokennya di `~/.clite-rust/.env`:

```
ARTEX_TOKEN=token-asli-anda
```

`${ARTEX_TOKEN}` dibaca dari `.env` saat server dijalankan, jadi token tidak pernah ditulis di
`config.yaml` maupun di argumen shell (yang bisa tersimpan di history). Nilai yang terbaca
diredaksi dari apa yang dibaca model. Variabel `.env` yang tidak ada menjadi error yang menyebut
nama variabelnya, bukan sambungan yang diam-diam gagal.

## Jaringan dan token

- Jangan taruh ARTEX di internet telanjang. Lewatkan `ARTEX_URL` dan token lewat tailnet atau VPN
  (misalnya alamat `.ts.net`).
- Token di `.env` (mode 0600), bukan di `config.yaml` dan bukan di argumen perintah.
- `artex-mcp-server` dijalankan lokal per clite; satu ARTEX bisa melayani beberapa clite.

## Tool yang muncul

Tool sebuah MCP server dinamai `mcp_<nama-server>_<tool>`. Dengan nama server `artex`, tool yang
diumumkan `artex-mcp-server` muncul sebagai, misalnya:

- `mcp_artex_artex_health`
- `mcp_artex_artex_list_tasks`
- `mcp_artex_artex_get_task`
- `mcp_artex_artex_create_task`
- `mcp_artex_retest`

Daftar persisnya mengikuti apa yang diumumkan `artex-mcp-server`; jalankan `mcp test` (di bawah)
untuk melihat yang sebenarnya.

## Verifikasi

- `clite-rust mcp test artex` — connect sekali dan cetak tool yang ditemukan.
- `clite-rust mcp list` — status server yang terkonfigurasi.
- Dalam sesi, minta agent memanggil `mcp_artex_artex_health` untuk memastikan sambungan ke ARTEX
  hidup.

Kalau token salah atau belum ada, server tidak akan start dan pesannya menyebut variabel `.env`
yang kurang.

## Alternatif: tool Rust tipis `artex_*`

Kalau ingin nama tool rapi tanpa prefiks `mcp_artex_` (dan tanpa menjalankan `artex-mcp-server`),
nyalakan toolset `artex`. Ini pembungkus HTTP tipis langsung ke HTTP API ARTEX — satu tool per
operasi, dipanggil dengan nama bersih:

- `artex_health`
- `artex_list_tasks`
- `artex_get_task`
- `artex_create_task`
- `artex_retest`

Konfigurasi di `~/.clite-rust/config.yaml`:

```yaml
toolsets: [clite-cli, artex]        # toolset mati sampai dinyalakan di sini
artex:
  base_url: https://artex.<tailnet-anda>.ts.net   # atau variabel env ARTEX_URL
  token_env: ARTEX_TOKEN            # token dibaca dari sini, tidak pernah dari config
  token_header: Authorization        # header tempat token (default Authorization)
  token_scheme: Bearer               # prefiks sebelum token ("" untuk token telanjang)
  timeout: 30                        # detik per request
  max_output_chars: 50000            # batas satu hasil tool
  paths:                             # ASUMSI: sesuaikan dengan HTTP API ARTEX yang asli
    health: /health
    list_tasks: /api/tasks
    get_task: /api/tasks/{id}
    create_task: /api/tasks
    retest: /api/tasks/{id}/retest
```

Token tetap di `~/.clite-rust/.env` (`ARTEX_TOKEN=token-asli-anda`), bukan di `config.yaml`.

### Asumsi yang harus Anda cek

HTTP API ARTEX belum dipastikan, jadi path, metode, dan bentuk request di bawah ini **tebakan
wajar** — semuanya bisa Anda ubah tanpa menyentuh kode:

- **Path** diambil dari `artex.paths.*`. `{id}` diganti id tugas (di-URL-encode). Ganti path mana
  pun agar cocok dengan API Anda.
- **Autentikasi** default `Authorization: Bearer <token>`. Kalau ARTEX pakai header atau skema
  lain (misalnya `X-API-Key` tanpa prefiks), set `token_header` dan `token_scheme` (`""` untuk
  mengirim token mentah).
- **`artex_health`** (GET) tidak wajib pakai token — berguna untuk cek sambungan sebelum token
  diisi. Endpoint lain mengirim header token bila `ARTEX_TOKEN` ada.
- **`artex_list_tasks`** (GET): argumen `query` (objek) jadi query string, misalnya
  `{"status": "running"}`.
- **`artex_get_task`** (GET): argumen `id` wajib.
- **`artex_create_task`** (POST): argumen `body` (objek) dikirim apa adanya sebagai JSON body;
  field-nya tergantung API ARTEX Anda.
- **`artex_retest`** (POST): argumen `id` wajib.

Respons ARTEX diteruskan apa adanya di `result`. Token tidak pernah masuk hasil, error, atau log
(diredaksi).

### Approval

`artex_create_task` dan `artex_retest` mengubah keadaan, jadi lewat gate approval seperti perubahan
lain: ditanya di mode normal, ditolak di mode plan, dan di jalannya tanpa pengawasan (cron/batch)
ditolak dengan "no one to ask". Operasi baca (`artex_health`, `artex_list_tasks`, `artex_get_task`)
jalan tanpa bertanya.

### Verifikasi

- Nyalakan toolset `artex`, lalu dalam sesi minta agent memanggil `artex_health`.
- Kalau `base_url` belum diisi, tool memberi error yang menyebut `artex.base_url`/`ARTEX_URL`.

### Pilih yang mana

- **MCP server** (`artex-mcp-server`): nol kode inti, nama tool berprefiks `mcp_artex_`, semua tool
  datang dari server ARTEX sendiri.
- **Tool tipis `artex_*`**: nama bersih, HTTP langsung, tanpa binary MCP; Anda yang menyetel path
  dan bentuk request agar cocok dengan API ARTEX. Keduanya murni plumbing dan tidak memutuskan
  kebijakan apa pun.

## Catatan

- Lewat MCP server, nama tool berawalan `mcp_artex_` (skema standar MCP client). Untuk nama rapi
  tanpa prefiks, pakai tool Rust tipis `artex_*` di atas (toolset `artex`).
- Kebijakan ARTEX (scope/deny, budget, approval, governor) ada di ARTEX sendiri, bukan di konektor
  ini. Konektor hanya meneruskan panggilan MCP; ia tidak memutuskan apa pun.
- Gunakan hanya untuk sistem yang Anda miliki atau yang Anda punya izin sah untuk mengujinya.
